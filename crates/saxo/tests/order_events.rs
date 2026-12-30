//! Order events, as Saxo streams them.
//!
//! The payloads were recorded on Saxo's simulation environment, with the keys and
//! the fields the gateway does not read removed.

mod helpers;

use std::sync::Arc;
use std::time::Duration;

use helpers::{frame, test_adapter, test_credentials};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tektii_gateway_core::models::{Order, OrderStatus, OrderType, TradingPlatform};
use tektii_gateway_core::websocket::messages::{OrderEventType, WsErrorCode, WsMessage};
use tektii_gateway_core::websocket::provider::{EventStream, ProviderConfig, WebSocketProvider};
use tektii_gateway_saxo::{SaxoCredentials, SaxoWebSocketProvider};
use tektii_gateway_test_support::websocket::MockWsServer;
use tektii_gateway_test_support::wiremock_helpers::{merge_json, mount_json};
use tokio::sync::mpsc::UnboundedSender;
use wiremock::MockServer;

const ACTIVITIES: &str = "/ens/v1/activities/subscriptions";

/// A connected stream to a strategy, and the way to send Saxo's side of it.
struct Stream {
    events: EventStream,
    saxo: UnboundedSender<Vec<u8>>,
    reference_id: String,
    _servers: (MockServer, MockWsServer),
}

impl Stream {
    async fn connect() -> Self {
        let server = MockServer::start().await;
        let adapter = test_adapter(&server, &server.uri()).await;
        mount_json(
            &server,
            "POST",
            ACTIVITIES,
            201,
            json!({"Snapshot": {"Data": []}}),
        )
        .await;

        let (stream, saxo, _received) = MockWsServer::start_sending::<Vec<u8>>().await;
        let credentials = SaxoCredentials {
            ws_url: Some(stream.url()),
            ..test_credentials(&server.uri(), false)
        };
        let config = ProviderConfig {
            platform: TradingPlatform::SaxoSim,
            symbols: Vec::new(),
            event_types: Vec::new(),
            credentials: None,
            tektii_params: None,
        };
        let events = SaxoWebSocketProvider::new(&credentials, TradingPlatform::SaxoSim)
            .unwrap()
            .with_adapter(Arc::new(adapter))
            .connect(config)
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        let asked: Value = requests
            .iter()
            .find(|r| r.url.path() == ACTIVITIES)
            .expect("the gateway did not ask Saxo for order activities")
            .body_json()
            .unwrap();
        assert_eq!(
            asked["Arguments"],
            json!({"AccountKey": "test-account-key", "Activities": ["Orders"]})
        );

        Self {
            events,
            saxo,
            reference_id: asked["ReferenceId"].as_str().unwrap().to_string(),
            _servers: (server, stream),
        }
    }

    fn send(&self, activities: &Value) {
        self.saxo
            .send(frame(&self.reference_id, activities))
            .unwrap();
    }

    async fn next(&mut self) -> WsMessage {
        tokio::time::timeout(Duration::from_secs(2), self.events.recv())
            .await
            .expect("the strategy was told nothing")
            .expect("the stream ended")
            .msg
    }

    async fn next_order(&mut self) -> (OrderEventType, Order) {
        match self.next().await {
            WsMessage::Order { event, order, .. } => (event, order),
            other => panic!("expected an order event, got {other:?}"),
        }
    }
}

fn activity(overrides: &Value) -> Value {
    let mut base = json!({
        "ActivityTime": "2026-12-29T22:40:27.051763Z",
        "ActivityType": "Orders",
        "Amount": 1000.0,
        "AssetType": "FxSpot",
        "BuySell": "Sell",
        "Duration": {"DurationType": "GoodTillCancel"},
        "OrderId": "5042830737",
        "OrderRelation": "StandAlone",
        "OrderType": "Limit",
        "Price": 1.0622,
        "SequenceId": "288815834",
        "Status": "Placed",
        "SubStatus": "Confirmed",
        "Symbol": "EURUSD",
        "Uic": 21
    });
    merge_json(&mut base, overrides);
    base
}

#[tokio::test]
async fn a_fill_reaches_the_strategy() {
    let mut stream = Stream::connect().await;

    stream.send(&json!([activity(
        &json!({"ExternalReference": "my-order"})
    )]));
    stream.send(&json!([activity(&json!({
        "ExternalReference": "my-order",
        "Status": "FinalFill",
        "FillAmount": 1000.0,
        "FilledAmount": 1000.0,
        "ExecutionPrice": 1.06264,
        "AveragePrice": 1.06264,
        "PositionId": "5028686132"
    }))]));

    let (event, order) = stream.next_order().await;
    assert_eq!(event, OrderEventType::OrderCreated);
    assert_eq!(order.id, "5042830737");
    assert_eq!(order.client_order_id.as_deref(), Some("my-order"));
    assert_eq!(order.symbol, "EURUSD:FxSpot");
    assert_eq!(order.status, OrderStatus::Open);
    assert_eq!(order.limit_price, Some(dec!(1.0622)));

    let (event, order) = stream.next_order().await;
    assert_eq!(event, OrderEventType::OrderFilled);
    assert_eq!(order.id, "5042830737");
    assert_eq!(order.status, OrderStatus::Filled);
    assert_eq!(order.filled_quantity, dec!(1000));
    assert_eq!(order.remaining_quantity, Decimal::ZERO);
    assert_eq!(order.average_fill_price, Some(dec!(1.06264)));
}

#[tokio::test]
async fn every_way_an_order_can_change_or_end_reaches_the_strategy() {
    let mut stream = Stream::connect().await;

    for (status, sub_status, filled, event, order_status) in [
        (
            "Changed",
            "Confirmed",
            0.0,
            OrderEventType::OrderModified,
            OrderStatus::Open,
        ),
        (
            "Fill",
            "Confirmed",
            400.0,
            OrderEventType::OrderPartiallyFilled,
            OrderStatus::PartiallyFilled,
        ),
        (
            "Cancelled",
            "Confirmed",
            0.0,
            OrderEventType::OrderCancelled,
            OrderStatus::Cancelled,
        ),
        (
            "Expired",
            "Confirmed",
            0.0,
            OrderEventType::OrderExpired,
            OrderStatus::Expired,
        ),
        (
            "Placed",
            "Rejected",
            0.0,
            OrderEventType::OrderRejected,
            OrderStatus::Rejected,
        ),
    ] {
        stream.send(&json!([activity(&json!({
            "Status": status, "SubStatus": sub_status, "FilledAmount": filled
        }))]));

        let (got, order) = stream.next_order().await;
        assert_eq!((got, order.status), (event, order_status), "{status}");
    }
}

/// The gateway sends orders for all of these, not only spot FX.
#[tokio::test]
async fn cfd_order_events_reach_the_strategy() {
    let mut stream = Stream::connect().await;

    for (uic, asset_type, symbol) in [
        (101, "CfdOnIndex", "US500:CfdOnIndex"),
        (201, "CfdOnStock", "AAPL:CfdOnStock"),
        (301, "CfdOnFutures", "OIL:CfdOnFutures"),
    ] {
        let cfd = |overrides: Value| {
            let mut order = activity(&json!({
                "Amount": 0.01, "AssetType": asset_type, "Price": 26368.0, "Uic": uic
            }));
            merge_json(&mut order, &overrides);
            order
        };
        stream.send(&json!([
            cfd(json!({})),
            cfd(json!({"Status": "FinalFill", "FilledAmount": 0.01, "AveragePrice": 26633.47})),
            cfd(json!({"Status": "Cancelled"})),
        ]));

        let (event, order) = stream.next_order().await;
        assert_eq!(event, OrderEventType::OrderCreated);
        assert_eq!(order.symbol, symbol);
        let (event, order) = stream.next_order().await;
        assert_eq!(event, OrderEventType::OrderFilled);
        assert_eq!(order.symbol, symbol);
        assert_eq!(order.filled_quantity, dec!(0.01));
        assert_eq!(order.average_fill_price, Some(dec!(26633.47)));
        assert_eq!(stream.next_order().await.0, OrderEventType::OrderCancelled);
    }
}

/// Saxo refusing a cancellation leaves the order live. Told that it was cancelled,
/// the strategy would no longer watch it.
#[tokio::test]
async fn a_refused_cancellation_is_not_reported_as_a_cancellation() {
    let mut stream = Stream::connect().await;

    stream.send(&json!([
        activity(&json!({"Status": "Cancelled", "SubStatus": "Requested"})),
        activity(&json!({"Status": "Cancelled", "SubStatus": "Rejected"})),
        activity(&json!({"Status": "FinalFill", "FilledAmount": 1000.0})),
    ]));

    assert_eq!(stream.next_order().await.0, OrderEventType::OrderFilled);
}

/// Saxo has market orders of its own making, each under its own type.
#[tokio::test]
async fn a_fill_of_an_order_saxo_placed_itself_reaches_the_strategy() {
    let mut stream = Stream::connect().await;

    for order_type in ["MarketDefault", "MarketExpiry"] {
        stream.send(&json!([activity(&json!({
            "OrderType": order_type, "Status": "FinalFill", "FilledAmount": 1000.0
        }))]));

        let (event, order) = stream.next_order().await;
        assert_eq!(event, OrderEventType::OrderFilled, "{order_type}");
        assert_eq!(order.order_type, OrderType::Market, "{order_type}");
    }
}

/// The second is for an instrument the stream did not load: the strategy must hear
/// that it was liquidated all the same.
#[tokio::test]
async fn a_filled_stop_out_is_reported_as_a_liquidation() {
    let mut stream = Stream::connect().await;
    let stop_out = |overrides: Value| {
        let mut order = activity(&json!({"OrderType": "MarketStopOut"}));
        merge_json(&mut order, &overrides);
        order
    };

    stream.send(&json!([
        stop_out(json!({})),
        stop_out(json!({"Status": "FinalFill", "FilledAmount": 1000.0})),
        stop_out(json!({"Status": "FinalFill", "OrderId": "5042830738", "Uic": 4911})),
    ]));

    assert_eq!(stream.next_order().await.0, OrderEventType::OrderCreated);
    for order_id in ["5042830737", "5042830738"] {
        let WsMessage::Error { code, details, .. } = stream.next().await else {
            panic!("no liquidation alert for {order_id}");
        };
        assert_eq!(code, WsErrorCode::Liquidation);
        assert_eq!(details.unwrap()["order_id"], order_id);
        if order_id == "5042830737" {
            assert_eq!(stream.next_order().await.0, OrderEventType::OrderFilled);
        }
    }
}

/// A market close carries no client reference, and is not a liquidation.
#[tokio::test]
async fn a_market_fill_without_a_reference_is_not_reported_as_a_liquidation() {
    let mut stream = Stream::connect().await;

    stream.send(&json!([activity(&json!({
        "OrderType": "Market", "Status": "FinalFill", "FilledAmount": 1000.0
    }))]));

    assert_eq!(stream.next_order().await.0, OrderEventType::OrderFilled);
}

#[tokio::test]
async fn a_stop_limit_order_has_both_its_prices() {
    let mut stream = Stream::connect().await;

    stream.send(&json!([activity(&json!({
        "BuySell": "Buy", "OrderType": "StopLimit", "Price": 1.11, "StopLimitPrice": 1.112
    }))]));

    let (_, order) = stream.next_order().await;
    assert_eq!(order.stop_price, Some(dec!(1.11)));
    assert_eq!(order.limit_price, Some(dec!(1.112)));
}

/// It has not been sent to the market yet.
#[tokio::test]
async fn an_order_waiting_for_its_condition_is_pending() {
    let mut stream = Stream::connect().await;

    stream.send(&json!([activity(&json!({"SubStatus": "WaitCondition"}))]));

    let (event, order) = stream.next_order().await;
    assert_eq!(event, OrderEventType::OrderCreated);
    assert_eq!(order.status, OrderStatus::Pending);
}
