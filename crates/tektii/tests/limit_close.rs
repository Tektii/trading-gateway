//! Closing a position at a limit price on the Tektii engine.

mod helpers;

use std::sync::Arc;
use std::time::Duration;

use helpers::{engine_order_handle_json, engine_order_json, engine_position_json, test_adapter};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::error::GatewayError;
use tektii_gateway_core::limit_close::{
    cancel_orphans_of_ended_order, is_marker, new_client_order_id,
};
use tektii_gateway_core::models::{
    ClosePositionRequest, ModifyOrderRequest, Order, OrderQueryParams, OrderStatus, OrderType, Side,
};
use tektii_gateway_core::websocket::messages::OrderEventType;
use tektii_gateway_tektii::TektiiAdapter;
use tektii_gateway_test_support::models::test_order;
use tektii_gateway_test_support::wiremock_helpers::{mount_empty, mount_json, start_mock_server};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ORDERS: &str = "/api/v1/orders";

fn at_limit(limit_price: Decimal, quantity: Option<Decimal>) -> ClosePositionRequest {
    ClosePositionRequest {
        order_type: Some(OrderType::Limit),
        limit_price: Some(limit_price),
        quantity,
    }
}

/// An engine holding 10 AAPL on `side` that answers an order with `status` and `body`.
async fn engine(side: &str, status: u16, body: Value) -> (MockServer, TektiiAdapter) {
    let (server, base_url) = start_mock_server().await;
    let positions = json!({"positions": [engine_position_json(&json!({"side": side}))]});
    mount_json(&server, "GET", "/api/v1/positions", 200, positions).await;
    mount_json(&server, "POST", ORDERS, status, body).await;
    let adapter = test_adapter(&base_url);
    (server, adapter)
}

/// As [`engine`], accepting the order and leaving it waiting.
async fn engine_holding(side: &str) -> (MockServer, TektiiAdapter) {
    engine(side, 201, engine_order_handle_json(&json!({}))).await
}

async fn sent(server: &MockServer, http_method: &str) -> Vec<Value> {
    let requests = server.received_requests().await.unwrap();
    requests
        .iter()
        .filter(|r| r.method.as_str() == http_method)
        .map(|r| r.body_json().unwrap_or_default())
        .collect()
}

#[tokio::test]
async fn closing_a_long_at_a_limit_sends_a_reduce_only_sell_limit_order() {
    let (server, adapter) = engine_holding("long").await;

    let handle = adapter
        .close_position("pos-001", &at_limit(dec!(160), None))
        .await
        .unwrap();

    assert_eq!(handle.status, OrderStatus::Open);
    let orders = sent(&server, "POST").await;
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0]["order_type"], "limit");
    assert_eq!(orders[0]["symbol"], "AAPL");
    assert_eq!(orders[0]["side"], "sell");
    assert_eq!(orders[0]["quantity"], "10");
    assert_eq!(orders[0]["limit_price"], "160");
    assert_eq!(orders[0]["time_in_force"], "gtc");
    assert_eq!(orders[0]["position_id"], "pos-001");
    assert_eq!(orders[0]["reduce_only"], true);
    assert!(is_marker(orders[0]["client_order_id"].as_str().unwrap()));
}

#[tokio::test]
async fn closing_part_of_a_short_at_a_limit_sends_a_buy_limit_order() {
    let (server, adapter) = engine_holding("short").await;

    adapter
        .close_position("pos-001", &at_limit(dec!(140), Some(dec!(4))))
        .await
        .unwrap();

    let orders = sent(&server, "POST").await;
    assert_eq!(orders[0]["side"], "buy");
    assert_eq!(orders[0]["quantity"], "4");
    assert_eq!(orders[0]["limit_price"], "140");
}

#[tokio::test]
async fn a_limit_close_that_cannot_be_honoured_is_refused_and_sends_nothing() {
    let (server, adapter) = engine_holding("long").await;

    let too_large = at_limit(dec!(160), Some(dec!(11)));
    let err = adapter.close_position("pos-001", &too_large).await;
    assert!(
        matches!(err, Err(GatewayError::InvalidValue { .. })),
        "got: {err:?}"
    );

    let no_price = ClosePositionRequest {
        limit_price: None,
        ..at_limit(dec!(160), None)
    };
    let err = adapter.close_position("pos-001", &no_price).await;
    assert!(
        matches!(err, Err(GatewayError::InvalidRequest { .. })),
        "got: {err:?}"
    );

    let stop = ClosePositionRequest {
        order_type: Some(OrderType::Stop),
        ..ClosePositionRequest::default()
    };
    let err = adapter.close_position("pos-001", &stop).await;
    assert!(
        matches!(err, Err(GatewayError::UnsupportedOperation { .. })),
        "got: {err:?}"
    );

    assert!(sent(&server, "POST").await.is_empty());
}

#[tokio::test]
async fn a_limit_close_refused_because_a_stop_is_live_leaves_the_stop() {
    let refusal = json!({"error": {
        "code": "validation_error",
        "message": "reduce_only=true but no position exists for this symbol",
    }});
    let (server, adapter) = engine("long", 422, refusal).await;

    let err = adapter
        .close_position("pos-001", &at_limit(dec!(160), None))
        .await
        .unwrap_err();

    assert!(
        matches!(err, GatewayError::OrderRejected { .. }),
        "got: {err:?}"
    );
    assert_eq!(sent(&server, "POST").await.len(), 1);
    assert!(sent(&server, "DELETE").await.is_empty());
}

/// The engine does not report `reduce_only` on an order, so the replacement
/// cannot copy it. Without it the engine checks margin as for a new position.
#[tokio::test]
async fn repricing_a_limit_close_keeps_it_marked_and_reduce_only() {
    let (server, adapter) = engine_holding("long").await;
    let marker = new_client_order_id();
    let order = engine_order_json(&json!({
        "client_order_id": marker,
        "side": "sell",
        "order_type": "limit",
        "price": "160",
    }));
    let url = format!("{ORDERS}/order-abc-123");
    mount_json(&server, "GET", &url, 200, order).await;
    mount_empty(&server, "DELETE", &url, 204).await;

    let reprice = ModifyOrderRequest {
        limit_price: Some(dec!(158)),
        ..ModifyOrderRequest::default()
    };
    adapter
        .modify_order("order-abc-123", &reprice)
        .await
        .unwrap();

    let orders = sent(&server, "POST").await;
    assert_eq!(orders[0]["limit_price"], "158");
    assert_eq!(orders[0]["client_order_id"], marker);
    assert_eq!(orders[0]["reduce_only"], true);
}

/// Looking for orphans costs a request at startup and after every fill, which a
/// backtest that never closes at a limit should not pay.
#[tokio::test]
async fn orphans_are_looked_for_only_once_a_limit_close_was_placed() {
    let (_server, adapter) = engine_holding("long").await;

    let at_market = ClosePositionRequest::default();
    adapter.close_position("pos-001", &at_market).await.unwrap();
    assert!(!adapter.supports_limit_close());

    adapter
        .close_position("pos-001", &at_limit(dec!(160), None))
        .await
        .unwrap();
    assert!(adapter.supports_limit_close());
}

/// The engine moves on once the strategy acknowledges the stop's fill, so the
/// cancel has to be done by the time the router is.
#[tokio::test]
async fn a_waiting_limit_close_is_cancelled_when_a_stop_closes_the_position() {
    let (server, adapter) = engine_holding("long").await;
    adapter
        .close_position("pos-001", &at_limit(dec!(160), None))
        .await
        .unwrap();
    let placed = sent(&server, "POST").await;

    // The stop has filled: the position is gone and the limit close is not.
    server.reset().await;
    let waiting = engine_order_json(&json!({
        "client_order_id": placed[0]["client_order_id"],
        "side": "sell",
        "order_type": "limit",
        "price": "160",
    }));
    let url = format!("{ORDERS}/order-abc-123");
    mount_json(&server, "GET", ORDERS, 200, json!({"orders": [waiting]})).await;
    mount_json(&server, "GET", &url, 200, waiting).await;
    let none = json!({"positions": []});
    mount_json(&server, "GET", "/api/v1/positions", 200, none).await;
    mount_empty(&server, "DELETE", &url, 204).await;

    let router = adapter.event_router();
    assert!(router.set_adapter(Arc::new(adapter)).is_ok());
    let stop = Order {
        id: "stop-1".to_string(),
        side: Side::Sell,
        status: OrderStatus::Filled,
        filled_quantity: dec!(10),
        ..test_order()
    };
    router
        .handle_order_event(OrderEventType::OrderFilled, &stop, None)
        .await;

    assert_eq!(sent(&server, "DELETE").await.len(), 1);
}

/// Two looks can find the same orphan. The one whose cancel comes second is
/// refused, which is not a failure: the order is gone.
#[tokio::test]
async fn a_cancel_refused_because_the_order_already_ended_is_not_tried_again() {
    let (server, adapter) = engine_holding("long").await;
    adapter
        .close_position("pos-001", &at_limit(dec!(160), None))
        .await
        .unwrap();
    let marker = sent(&server, "POST").await[0]["client_order_id"].clone();

    server.reset().await;
    let order = |status: &str| {
        engine_order_json(&json!({
            "client_order_id": marker,
            "side": "sell",
            "order_type": "limit",
            "price": "160",
            "status": status,
        }))
    };
    let url = format!("{ORDERS}/order-abc-123");
    let listed = json!({"orders": [order("open")]});
    mount_json(&server, "GET", ORDERS, 200, listed).await;
    let none = json!({"positions": []});
    mount_json(&server, "GET", "/api/v1/positions", 200, none).await;
    // Open when the look and the cancel read it, and ended by the time of the DELETE.
    Mock::given(method("GET"))
        .and(path(url.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(order("open")))
        .up_to_n_times(2)
        .with_priority(1)
        .mount(&server)
        .await;
    mount_json(&server, "GET", &url, 200, order("cancelled")).await;
    let refusal = json!({"error": {"code": "bad_request", "message": "already cancelled"}});
    mount_json(&server, "DELETE", &url, 400, refusal).await;

    let adapter: Arc<dyn TradingAdapter> = Arc::new(adapter);
    cancel_orphans_of_ended_order(&adapter).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let requests = server.received_requests().await.unwrap();
    let looks = requests.iter().filter(|r| r.url.path() == ORDERS).count();
    assert_eq!(looks, 1, "a retry was started");
}

/// The engine lists 100 orders unless told otherwise, in no set order, so a
/// waiting limit close could be left out of the look for orphans.
#[tokio::test]
async fn listing_orders_passes_the_limit_on() {
    let (server, base_url) = start_mock_server().await;
    mount_json(&server, "GET", ORDERS, 200, json!({"orders": []})).await;

    let params = OrderQueryParams {
        limit: Some(500),
        ..OrderQueryParams::default()
    };
    test_adapter(&base_url).get_orders(&params).await.unwrap();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests[0].url.query(), Some("limit=500"));
}
