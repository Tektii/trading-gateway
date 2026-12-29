//! What a strategy is told of an OANDA order that filled while the stream was down.

mod helpers;

use std::sync::Arc;
use std::time::Duration;

use helpers::{oanda_order_json, oanda_position_json, test_adapter};
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::config::ReconnectionConfig;
use tektii_gateway_core::correlation::CorrelationStore;
use tektii_gateway_core::models::{Order, OrderStatus, Side};
use tektii_gateway_core::subscription::filter::SubscriptionFilter;
use tektii_gateway_core::websocket::connection::WsConnectionManager;
use tektii_gateway_core::websocket::messages::{OrderEventType, WsErrorCode, WsMessage};
use tektii_gateway_core::websocket::registry::ProviderRegistry;
use tektii_gateway_test_support::mock_provider::MockWebSocketProvider;
use tektii_gateway_test_support::models::test_order;
use tektii_gateway_test_support::wiremock_helpers::{mount_json, start_mock_server};
use tokio_util::sync::CancellationToken;

const ACCOUNT: &str = "/v3/accounts/test-account-123";

/// The messages for one tracked order that OANDA now reports as `order`, filled by
/// transaction 456, which is answered with `fill`.
async fn missed(order: Value, fill: (u16, Value)) -> Vec<WsMessage> {
    let (server, url) = start_mock_server().await;
    let id = order["id"].as_str().unwrap().to_string();
    for (path, status, body) in [
        (format!("orders/{id}"), 200, json!({"order": order})),
        ("transactions/456".to_string(), fill.0, fill.1),
        ("orders".to_string(), 200, json!({"orders": []})),
        ("openPositions".to_string(), 200, json!({"positions": []})),
        ("openTrades".to_string(), 200, json!({"trades": []})),
    ] {
        mount_json(&server, "GET", &format!("{ACCOUNT}/{path}"), status, body).await;
    }
    let adapter = Arc::new(test_adapter(&url));
    let router = adapter.event_router();
    let as_trait = Arc::clone(&adapter) as Arc<dyn TradingAdapter>;
    assert!(router.set_adapter(as_trait).is_ok());
    let open = Order {
        id,
        status: OrderStatus::Open,
        ..test_order()
    };
    router
        .handle_order_event(OrderEventType::OrderCreated, &open, None)
        .await;
    let mut messages = router.broadcaster().subscribe();

    router.reconcile_after_reconnect().await;

    let mut received = Vec::new();
    while let Ok(message) = messages.try_recv() {
        if !matches!(message, WsMessage::Connection { .. }) {
            received.push(message);
        }
    }
    received
}

fn fill(overrides: Value) -> (u16, Value) {
    let mut transaction = json!({
        "id": "456",
        "type": "ORDER_FILL",
        "orderID": "123",
        "instrument": "EUR_USD",
        "units": "10000",
        "price": "1.09990",
        "tradeOpened": {"tradeID": "801"},
    });
    for (key, value) in overrides.as_object().unwrap() {
        transaction[key] = value.clone();
    }
    (200, json!({"transaction": transaction}))
}

fn the_fill(messages: Vec<WsMessage>) -> Order {
    match <[WsMessage; 1]>::try_from(messages) {
        Ok(
            [
                WsMessage::Order {
                    event: OrderEventType::OrderFilled,
                    order,
                    ..
                },
            ],
        ) => order,
        other => panic!("expected one fill, got {other:?}"),
    }
}

#[tokio::test]
async fn a_missed_fill_carries_what_oanda_filled() {
    let order = oanda_order_json(&json!({"state": "FILLED", "fillingTransactionID": "456"}));

    let order = the_fill(missed(order, fill(json!({}))).await);

    assert_eq!(order.symbol, "EUR_USD");
    assert_eq!(order.side, Side::Buy);
    assert_eq!(order.filled_quantity, dec!(10000));
    assert_eq!(order.remaining_quantity, dec!(0));
    assert_eq!(order.average_fill_price, Some(dec!(1.09990)));
    assert_eq!(order.position_id.as_deref(), Some("801"));
    assert_eq!(order.limit_price, Some(dec!(1.10000)));
}

/// OANDA names neither the instrument nor the units on an exit leg, only on its fill.
#[tokio::test]
async fn a_missed_stop_loss_names_what_it_closed() {
    let leg = json!({
        "id": "6211",
        "type": "STOP_LOSS",
        "tradeID": "801",
        "price": "1.14",
        "timeInForce": "GTC",
        "state": "FILLED",
        "fillingTransactionID": "456",
        "createTime": "2024-01-15T10:30:00.000000000Z",
    });
    let closing = fill(json!({
        "orderID": "6211",
        "units": "-10000",
        "tradeOpened": null,
        "tradesClosed": [{"tradeID": "801"}],
    }));

    let order = the_fill(missed(leg, closing).await);

    assert_eq!(order.symbol, "EUR_USD");
    assert_eq!(order.side, Side::Sell);
    assert_eq!(order.quantity, dec!(10000));
    assert_eq!(order.filled_quantity, dec!(10000));
    assert_eq!(order.position_id.as_deref(), Some("801"));
}

#[tokio::test]
async fn a_fill_whose_size_oanda_does_not_give_is_not_reported_as_empty() {
    let named = oanda_order_json(&json!({"state": "FILLED", "fillingTransactionID": "456"}));
    let unnamed = oanda_order_json(&json!({"state": "FILLED"}));
    for order in [named, unnamed] {
        let received = missed(order, (503, json!({"errorMessage": "unavailable"}))).await;

        assert!(
            matches!(
                received.as_slice(),
                [WsMessage::Error {
                    code: WsErrorCode::InternalError,
                    ..
                }]
            ),
            "{received:?}"
        );
    }
}

/// A modify at OANDA replaces the order, and the replacement is still working.
#[tokio::test]
async fn a_replaced_order_is_not_reported_as_cancelled() {
    let order = oanda_order_json(&json!({"state": "CANCELLED", "replacedByOrderID": "124"}));

    let received = missed(order, fill(json!({}))).await;

    assert!(received.is_empty(), "{received:?}");
}

/// An order of a type the gateway does not know must not keep it from learning what the
/// account holds. OANDA reconnects its own streams, so nothing would load it later.
#[tokio::test]
async fn the_first_connection_loads_positions_despite_an_order_of_an_unknown_type() {
    let (server, url) = start_mock_server().await;
    let unknown = oanda_order_json(&json!({"type": "FIXED_PRICE"}));
    let long = oanda_position_json("EUR_USD", "1000", "0");
    for (path, body) in [
        ("orders", json!({"orders": [unknown]})),
        ("openPositions", json!({"positions": [long]})),
        ("openTrades", json!({"trades": []})),
    ] {
        mount_json(&server, "GET", &format!("{ACCOUNT}/{path}"), 200, body).await;
    }
    let adapter = Arc::new(test_adapter(&url));
    let router = adapter.event_router();
    let platform = adapter.platform();
    let registry = ProviderRegistry::new(
        Arc::new(WsConnectionManager::new()),
        SubscriptionFilter::new(&[]),
        CancellationToken::new(),
        ReconnectionConfig::default(),
        Arc::new(CorrelationStore::new()),
    );
    registry
        .register_event_router(platform, Arc::clone(&router), adapter)
        .await
        .unwrap();
    let (_events, stream) = MockWebSocketProvider::make_event_stream();
    let provider = Box::new(MockWebSocketProvider::new(true));
    registry
        .register_provider(platform, provider, stream, vec![], vec![])
        .await
        .unwrap();

    let held = || router.state_manager().get_position_by_symbol("EUR_USD");
    let loaded = tokio::time::timeout(Duration::from_secs(5), async {
        while held().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    assert!(loaded.await.is_ok(), "the position was not loaded");
    assert_eq!(held().unwrap().quantity, dec!(1000));
}
