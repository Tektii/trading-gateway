//! Closing a Saxo position at a limit price.

mod helpers;

use std::sync::Arc;
use std::time::Duration;

use helpers::{
    saxo_order_json, saxo_order_response_json, saxo_position_json, test_adapter, test_credentials,
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::error::GatewayError;
use tektii_gateway_core::limit_close::{
    cancel_orphans_after_placing, cancel_orphans_in_background, is_marker, new_client_order_id,
};
use tektii_gateway_core::models::TradingPlatform;
use tektii_gateway_core::models::{
    ClosePositionRequest, OrderHandle, OrderQueryParams, OrderStatus, OrderType,
};
use tektii_gateway_core::websocket::provider::{ProviderConfig, WebSocketProvider};
use tektii_gateway_saxo::{SaxoAdapter, SaxoCredentials, SaxoWebSocketProvider};
use tektii_gateway_test_support::websocket::MockWsServer;
use tektii_gateway_test_support::wiremock_helpers::{mount_empty, mount_json, start_mock_server};
use wiremock::MockServer;

const PLACE: &str = "/trade/v2/orders";
const OPEN_ORDERS: &str = "/port/v1/orders/me";
const POSITIONS: &str = "/port/v1/netpositions/me";

fn at_limit(limit_price: Decimal, quantity: Option<Decimal>) -> ClosePositionRequest {
    ClosePositionRequest {
        order_type: Some(OrderType::Limit),
        limit_price: Some(limit_price),
        quantity,
    }
}

fn holding(amount: f64) -> Value {
    let mut position = saxo_position_json(&json!({}));
    position["NetPositionBase"]["Amount"] = json!(amount);
    json!({"Data": [position]})
}

/// A broker holding `amount` of EURUSD that answers an order with `status` and `body`.
async fn broker(amount: f64, status: u16, body: Value) -> (MockServer, SaxoAdapter) {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;
    mount_json(&server, "GET", POSITIONS, 200, holding(amount)).await;
    mount_json(&server, "POST", PLACE, status, body).await;
    (server, adapter)
}

/// As [`broker`], accepting the order and leaving it waiting.
async fn broker_holding(amount: f64) -> (MockServer, SaxoAdapter) {
    broker(amount, 200, saxo_order_response_json("CLOSE-1")).await
}

/// The orders sent, having checked that none was cancelled.
async fn orders_sent(server: &MockServer) -> Vec<Value> {
    let requests = server.received_requests().await.unwrap();
    assert!(
        requests.iter().all(|r| r.method.as_str() != "DELETE"),
        "an order was cancelled"
    );
    requests
        .iter()
        .filter(|r| r.method.as_str() == "POST")
        .map(|r| r.body_json().unwrap())
        .collect()
}

#[tokio::test]
async fn closing_a_long_at_a_limit_sends_a_sell_limit_order() {
    let (server, adapter) = broker_holding(100_000.0).await;

    let handle = adapter
        .close_position("POS-1", &at_limit(dec!(1.2), None))
        .await
        .unwrap();

    assert_eq!(handle.id, "CLOSE-1");
    assert_eq!(handle.status, OrderStatus::Open);
    let orders = orders_sent(&server).await;
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0]["OrderType"], "Limit");
    assert_eq!(orders[0]["Uic"], 21);
    assert_eq!(orders[0]["BuySell"], "Sell");
    assert_eq!(orders[0]["Amount"], 100_000.0);
    assert_eq!(orders[0]["OrderPrice"], 1.2);
    assert_eq!(orders[0]["OrderDuration"]["DurationType"], "GoodTillCancel");
    let reference = orders[0]["ExternalReference"].as_str().unwrap();
    assert!(is_marker(reference), "sent: {reference}");
}

#[tokio::test]
async fn closing_part_of_a_short_at_a_limit_sends_a_buy_limit_order() {
    let (server, adapter) = broker_holding(-100_000.0).await;

    adapter
        .close_position("POS-1", &at_limit(dec!(1.05), Some(dec!(40000))))
        .await
        .unwrap();

    let orders = orders_sent(&server).await;
    assert_eq!(orders[0]["BuySell"], "Buy");
    assert_eq!(orders[0]["Amount"], 40_000.0);
}

#[tokio::test]
async fn a_limit_close_that_cannot_be_honoured_is_refused_and_sends_nothing() {
    let (server, adapter) = broker_holding(100_000.0).await;

    let too_large = at_limit(dec!(1.2), Some(dec!(100001)));
    let err = adapter.close_position("POS-1", &too_large).await;
    assert!(
        matches!(err, Err(GatewayError::InvalidValue { .. })),
        "got: {err:?}"
    );

    let no_price = ClosePositionRequest {
        limit_price: None,
        ..at_limit(dec!(1.2), None)
    };
    let err = adapter.close_position("POS-1", &no_price).await;
    assert!(
        matches!(err, Err(GatewayError::InvalidRequest { .. })),
        "got: {err:?}"
    );

    let stop = ClosePositionRequest {
        order_type: Some(OrderType::Stop),
        ..ClosePositionRequest::default()
    };
    let err = adapter.close_position("POS-1", &stop).await;
    assert!(
        matches!(err, Err(GatewayError::UnsupportedOperation { .. })),
        "got: {err:?}"
    );

    assert!(orders_sent(&server).await.is_empty());
}

#[tokio::test]
async fn a_limit_close_the_broker_refuses_returns_the_refusal() {
    let refusal = json!({"ErrorInfo": {
        "ErrorCode": "TooFarFromMarket",
        "Message": "Order price is too far from the market",
    }});
    let (server, adapter) = broker(100_000.0, 400, refusal).await;

    let err = adapter
        .close_position("POS-1", &at_limit(dec!(1.2), None))
        .await
        .unwrap_err();

    assert!(
        matches!(err, GatewayError::InvalidRequest { ref message, .. } if message.contains("TooFarFromMarket")),
        "got: {err:?}"
    );
    assert_eq!(orders_sent(&server).await.len(), 1);
}

// ---------------------------------------------------------------------------
// Cancelling a waiting limit close
// ---------------------------------------------------------------------------

fn waiting_close(id: &str, amount: f64, placed: &str) -> Value {
    saxo_order_json(&json!({
        "OrderId": id,
        "BuySell": "Sell",
        "Amount": amount,
        "Price": 1.2,
        "OrderTime": placed,
        "ExternalReference": new_client_order_id(),
    }))
}

/// A stop-loss or take-profit, naming the other in the form Saxo documents.
fn exit(id: &str, order_type: &str, other: &str, other_type: &str) -> Value {
    saxo_order_json(&json!({
        "OrderId": id,
        "OrderType": order_type,
        "BuySell": "Sell",
        "OrderRelation": "Oco",
        "RelatedOpenOrders": [
            {"OrderId": other, "OpenOrderType": other_type, "OrderPrice": 1.3, "Amount": 100_000.0}
        ],
    }))
}

/// Replace what the broker holds and lists. Every cancel is accepted.
async fn broker_now_has(server: &MockServer, positions: Value, orders: Value) {
    server.reset().await;
    mount_json(server, "GET", POSITIONS, 200, positions).await;
    mount_json(server, "GET", OPEN_ORDERS, 200, json!({"Data": orders})).await;
    for id in ["CLOSE-1", "CLOSE-2", "SL-1", "TP-1"] {
        mount_empty(server, "DELETE", &format!("{PLACE}/{id}"), 200).await;
    }
}

/// The first order cancelled. Allows for the pause between two checks.
async fn first_cancelled(server: &MockServer) -> String {
    for _ in 0..500 {
        let requests = server.received_requests().await.unwrap();
        if let Some(cancel) = requests.iter().find(|r| r.method.as_str() == "DELETE") {
            return cancel.url.path().rsplit('/').next().unwrap().to_string();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("nothing was cancelled");
}

/// Exits stay live while a limit close waits, so the listing holds both.
#[tokio::test]
async fn a_limit_close_whose_position_is_gone_is_cancelled_and_exits_are_not() {
    let (server, adapter) = broker_holding(100_000.0).await;
    let orders = json!([
        exit("SL-1", "StopIfTraded", "TP-1", "Limit"),
        exit("TP-1", "Limit", "SL-1", "StopIfTraded"),
        waiting_close("CLOSE-1", 100_000.0, "2026-12-28T09:00:00Z"),
    ]);
    broker_now_has(&server, json!({"Data": []}), orders).await;

    let adapter: Arc<dyn TradingAdapter> = Arc::new(adapter);
    cancel_orphans_in_background(&adapter);

    assert_eq!(first_cancelled(&server).await, "CLOSE-1");
}

/// Each exit names the other because one cancels the other. Neither is the entry.
#[tokio::test]
async fn exits_that_name_each_other_are_not_each_others_entry() {
    let (server, adapter) = broker_holding(100_000.0).await;
    let orders = json!([
        exit("SL-1", "StopIfTraded", "TP-1", "Limit"),
        exit("TP-1", "Limit", "SL-1", "StopIfTraded"),
    ]);
    broker_now_has(&server, holding(100_000.0), orders).await;

    let all = OrderQueryParams::default();
    for order in adapter.get_orders(&all).await.unwrap() {
        assert_eq!(order.parent_order_id, None, "{}", order.id);
        assert_eq!(order.stop_loss, None, "{}", order.id);
        assert_eq!(order.take_profit, None, "{}", order.id);
    }
}

/// Every order Saxo lists is still open. One left out for its status could not
/// be found again, and so would never be cancelled.
#[tokio::test]
async fn a_leftover_limit_close_is_cancelled_whatever_state_saxo_lists_it_in() {
    for status in [
        "NotWorking",
        "WorkingLockedChangePending",
        "WorkingLockedCancelPending",
        "NotWorkingLockedChangePending",
        "NotWorkingLockedCancelPending",
        "Parked",
        "Unknown",
    ] {
        let (server, adapter) = broker_holding(100_000.0).await;
        let mut waiting = waiting_close("CLOSE-1", 100_000.0, "2026-12-28T09:00:00Z");
        waiting["Status"] = json!(status);
        broker_now_has(&server, json!({"Data": []}), json!([waiting])).await;

        let adapter: Arc<dyn TradingAdapter> = Arc::new(adapter);
        cancel_orphans_in_background(&adapter);

        assert_eq!(first_cancelled(&server).await, "CLOSE-1", "{status}");
    }
}

/// A limit close that fills in part at once shrinks the position too. Saxo may
/// report that on the position a moment before it does on the order.
#[tokio::test]
async fn a_limit_close_that_fills_in_part_at_once_is_not_taken_for_a_leftover() {
    let (server, adapter) = broker_holding(100_000.0).await;
    let mut order = waiting_close("CLOSE-1", 100_000.0, "2026-12-28T09:00:00Z");
    broker_now_has(&server, holding(60_000.0), json!([order])).await;

    let adapter: Arc<dyn TradingAdapter> = Arc::new(adapter);
    cancel_orphans_after_placing(&adapter);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let requests = server.received_requests().await.unwrap();
    order["FilledAmount"] = json!(40_000.0);
    broker_now_has(&server, holding(60_000.0), json!([order])).await;
    tokio::time::sleep(Duration::from_millis(2200)).await;

    let later = server.received_requests().await.unwrap();
    assert!(!later.is_empty(), "nothing was checked");
    assert!(
        requests
            .iter()
            .chain(&later)
            .all(|r| r.method.as_str() != "DELETE"),
        "a valid limit close was cancelled"
    );
}

/// The oldest has first call on the position, whatever order Saxo lists them in.
#[tokio::test]
async fn of_two_limit_closes_for_too_much_the_newer_is_cancelled() {
    let (server, adapter) = broker_holding(100_000.0).await;
    let orders = json!([
        waiting_close("CLOSE-2", 60_000.0, "2026-12-28T09:05:00Z"),
        waiting_close("CLOSE-1", 60_000.0, "2026-12-28T09:00:00Z"),
    ]);
    broker_now_has(&server, holding(100_000.0), orders).await;

    let adapter: Arc<dyn TradingAdapter> = Arc::new(adapter);
    cancel_orphans_in_background(&adapter);

    assert_eq!(first_cancelled(&server).await, "CLOSE-2");
}

/// A streaming message for one subscription, in Saxo's binary envelope.
fn frame(reference_id: &str, payload: &Value) -> Vec<u8> {
    let payload = payload.to_string();
    let mut frame = vec![0; 10]; // message id, reserved
    frame.push(u8::try_from(reference_id.len()).unwrap());
    frame.extend(reference_id.bytes());
    frame.push(0); // JSON
    frame.extend(u32::try_from(payload.len()).unwrap().to_le_bytes());
    frame.extend(payload.bytes());
    frame
}

/// Nothing else tells the gateway of a position closed at market, or in Saxo's
/// own app: only the position itself changes.
#[tokio::test]
async fn a_waiting_limit_close_is_cancelled_when_saxo_streams_that_the_position_changed() {
    let (server, adapter) = broker_holding(100_000.0).await;
    let subscribe = "/port/v1/netpositions/subscriptions";
    mount_json(&server, "POST", subscribe, 201, json!({})).await;
    mount_json(&server, "GET", OPEN_ORDERS, 200, json!({"Data": []})).await;
    let (stream, updates, _received) = MockWsServer::start_sending::<Vec<u8>>().await;
    let credentials = SaxoCredentials {
        ws_url: Some(stream.url()),
        ..test_credentials(&server.uri(), false)
    };
    let provider = SaxoWebSocketProvider::new(&credentials, TradingPlatform::SaxoSim)
        .unwrap()
        .with_adapter(Arc::new(adapter));
    let config = ProviderConfig {
        platform: TradingPlatform::SaxoSim,
        symbols: Vec::new(),
        event_types: Vec::new(),
        credentials: None,
        tektii_params: None,
    };
    let _events = provider.connect(config).await.unwrap();
    // Let the check made on connecting finish: it finds no limit close.
    tokio::time::sleep(Duration::from_millis(1500)).await;

    let requests = server.received_requests().await.unwrap();
    let looks = requests.iter().filter(|r| r.url.path() == OPEN_ORDERS);
    assert_eq!(looks.count(), 1);
    let asked = requests.iter().find(|r| r.url.path() == subscribe).unwrap();
    let asked: Value = asked.body_json().unwrap();
    assert_eq!(asked["Arguments"]["ClientKey"], "test-client-key");
    assert_eq!(
        asked["Arguments"]["FieldGroups"],
        json!(["NetPositionBase"]),
        "prices would make every tick look like a change"
    );

    let waiting = waiting_close("CLOSE-1", 100_000.0, "2026-12-28T09:00:00Z");
    broker_now_has(&server, json!({"Data": []}), json!([waiting])).await;
    let closed = json!([{"NetPositionId": "POS-1", "__meta_deleted": true}]);
    let reference_id = asked["ReferenceId"].as_str().unwrap();
    updates.send(frame(reference_id, &closed)).unwrap();

    assert_eq!(first_cancelled(&server).await, "CLOSE-1");
}

// ---------------------------------------------------------------------------
// A submit with an unknown outcome
// ---------------------------------------------------------------------------

async fn close_40000(adapter: &SaxoAdapter) -> Result<OrderHandle, GatewayError> {
    adapter
        .close_position("POS-1", &at_limit(dec!(1.2), Some(dec!(40000))))
        .await
}

/// Close part of a position while Saxo answers orders with a 503. Returns the
/// reference of the order it was sent.
async fn close_with_unknown_outcome() -> (MockServer, SaxoAdapter, String) {
    let (server, adapter) = broker(100_000.0, 503, json!({"Message": "unavailable"})).await;
    let err = close_40000(&adapter).await.unwrap_err().to_string();
    let sent = orders_sent(&server).await;
    let reference = sent[0]["ExternalReference"].as_str().unwrap().to_string();
    assert!(
        err.contains(&reference),
        "the error does not name the order: {err}"
    );
    (server, adapter, reference)
}

/// The caller cannot repeat the reference, so the gateway must notice that this
/// is the same close. Otherwise 80000 of the 100000 are on sale, not 40000.
#[tokio::test]
async fn retrying_a_limit_close_with_an_unknown_outcome_does_not_place_a_second() {
    let (server, adapter, reference) = close_with_unknown_outcome().await;
    let first = saxo_order_json(&json!({"OrderId": "FIRST", "ExternalReference": reference}));
    mount_json(&server, "GET", OPEN_ORDERS, 200, json!({"Data": [first]})).await;

    let handle = close_40000(&adapter).await.unwrap();

    assert_eq!(handle.id, "FIRST");
    assert_eq!(handle.status, OrderStatus::Open);
    assert_eq!(orders_sent(&server).await.len(), 1);
}

/// An order missing from the listing may still be on its way. Saxo refuses an
/// identical order for 15 seconds, and the reference is part of what it compares.
#[tokio::test]
async fn a_retry_whose_earlier_try_is_not_listed_sends_an_identical_order() {
    let (server, adapter, _) = close_with_unknown_outcome().await;
    mount_json(&server, "GET", OPEN_ORDERS, 200, json!({"Data": []})).await;

    for _ in 0..2 {
        let _ = close_40000(&adapter).await;
    }

    let sent = orders_sent(&server).await;
    assert_eq!(sent.len(), 3);
    assert!(sent.iter().all(|order| *order == sent[0]), "sent: {sent:?}");
}

/// Saxo refuses the identical order while it still remembers the first. That is
/// an answer, not an outage, and must not stop all other trading.
#[tokio::test]
async fn a_refused_retry_does_not_open_the_circuit_breaker() {
    let (server, adapter, _) = close_with_unknown_outcome().await;
    server.reset().await;
    mount_json(&server, "GET", POSITIONS, 200, holding(100_000.0)).await;
    mount_json(&server, "GET", OPEN_ORDERS, 200, json!({"Data": []})).await;
    let duplicate = json!({"Message": "Duplicate request"});
    mount_json(&server, "POST", PLACE, 409, duplicate).await;

    for _ in 0..3 {
        close_40000(&adapter).await.unwrap_err();
    }

    adapter.get_positions(None).await.unwrap();
}
