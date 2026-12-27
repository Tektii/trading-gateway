mod helpers;

use helpers::{alpaca_order_json, alpaca_position_json, test_adapter};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tektii_gateway_alpaca::AlpacaAdapter;
use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::error::GatewayError;
use tektii_gateway_core::limit_close::is_limit_close;
use tektii_gateway_core::models::{
    ClosePositionRequest, ModifyOrderRequest, Order, OrderStatus, OrderType, PositionSide,
};
use tektii_gateway_test_support::models::test_order;
use tektii_gateway_test_support::wiremock_helpers::{mount_json, start_mock_server};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn get_positions_all() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/v2/positions",
        200,
        json!([alpaca_position_json("AAPL"), alpaca_position_json("MSFT"),]),
    )
    .await;

    let positions = adapter.get_positions(None).await.unwrap();
    assert_eq!(positions.len(), 2);
    assert_eq!(positions[0].symbol, "AAPL");
    assert_eq!(positions[1].symbol, "MSFT");
}

#[tokio::test]
async fn get_positions_empty() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(&server, "GET", "/v2/positions", 200, json!([])).await;

    let positions = adapter.get_positions(None).await.unwrap();
    assert!(positions.is_empty());
}

#[tokio::test]
async fn get_position_success() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/v2/positions/AAPL",
        200,
        alpaca_position_json("AAPL"),
    )
    .await;

    let position = adapter.get_position("AAPL").await.unwrap();

    assert_eq!(position.id, "AAPL_position");
    assert_eq!(position.symbol, "AAPL");
    assert_eq!(position.side, PositionSide::Long);
    assert_eq!(position.quantity, dec!(10));
    assert_eq!(position.average_entry_price, dec!(150));
    assert_eq!(position.current_price, dec!(155));
    assert_eq!(position.unrealized_pnl, dec!(50));
}

#[tokio::test]
async fn get_position_short() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/v2/positions/TSLA",
        200,
        json!({
            "symbol": "TSLA",
            "qty": "-5",
            "avg_entry_price": "200.00",
            "current_price": "190.00",
            "market_value": "-950.00",
            "unrealized_pl": "50.00",
            "unrealized_plpc": "0.05"
        }),
    )
    .await;

    let position = adapter.get_position("TSLA").await.unwrap();

    assert_eq!(position.side, PositionSide::Short);
    assert_eq!(position.quantity, dec!(5)); // abs value
}

#[tokio::test]
async fn get_position_not_found() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/v2/positions/NOPE",
        404,
        json!({"message": "Position not found"}),
    )
    .await;

    let err = adapter.get_position("NOPE").await.unwrap_err();
    assert!(
        matches!(err, GatewayError::PositionNotFound { .. }),
        "Expected PositionNotFound, got: {err:?}"
    );
}

#[tokio::test]
async fn close_position_full() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    Mock::given(method("DELETE"))
        .and(path("/v2/positions/AAPL"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(alpaca_order_json(&json!({
                "id": "close-order-1",
                "symbol": "AAPL",
                "side": "sell"
            }))),
        )
        .mount(&server)
        .await;

    let request = ClosePositionRequest {
        quantity: None,
        order_type: None,
        limit_price: None,
    };

    let handle = adapter.close_position("AAPL", &request).await.unwrap();
    assert_eq!(handle.id, "close-order-1");
}

#[tokio::test]
async fn close_position_partial() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    // Partial close: DELETE /v2/positions/AAPL?qty=5
    // Wiremock path matcher doesn't include query params, so this works
    Mock::given(method("DELETE"))
        .and(path("/v2/positions/AAPL"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(alpaca_order_json(&json!({
                "id": "partial-close-1",
                "symbol": "AAPL",
                "side": "sell",
                "qty": "5"
            }))),
        )
        .mount(&server)
        .await;

    let request = ClosePositionRequest {
        quantity: Some(dec!(5)),
        order_type: None,
        limit_price: None,
    };

    let handle = adapter.close_position("AAPL", &request).await.unwrap();
    assert_eq!(handle.id, "partial-close-1");
}

#[tokio::test]
async fn close_position_not_found() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    Mock::given(method("DELETE"))
        .and(path("/v2/positions/NOPE"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({"message": "not found"})))
        .mount(&server)
        .await;

    let request = ClosePositionRequest {
        quantity: None,
        order_type: None,
        limit_price: None,
    };

    let err = adapter.close_position("NOPE", &request).await.unwrap_err();
    assert!(
        matches!(err, GatewayError::PositionNotFound { .. }),
        "Expected PositionNotFound, got: {err:?}"
    );
}

#[tokio::test]
async fn close_all_positions() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    Mock::given(method("DELETE"))
        .and(path("/v2/positions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            alpaca_order_json(&json!({"id": "close-1", "side": "sell"})),
            alpaca_order_json(&json!({"id": "close-2", "side": "sell"})),
        ])))
        .mount(&server)
        .await;

    let handles = adapter.close_all_positions(None).await.unwrap();
    assert_eq!(handles.len(), 2);
    assert_eq!(handles[0].id, "close-1");
    assert_eq!(handles[1].id, "close-2");
}

// ---------------------------------------------------------------------------
// Closing at a limit price
// ---------------------------------------------------------------------------

fn limit_close(limit_price: Option<Decimal>, quantity: Option<Decimal>) -> ClosePositionRequest {
    ClosePositionRequest {
        order_type: Some(OrderType::Limit),
        limit_price,
        quantity,
    }
}

/// A broker holding `position`, that accepts both a market close and an order.
async fn broker_holding(position: Value) -> (MockServer, AlpacaAdapter) {
    let (server, base_url) = start_mock_server().await;
    mount_json(&server, "GET", "/v2/positions/AAPL", 200, position).await;
    let market_close = alpaca_order_json(&json!({"id": "market-close"}));
    mount_json(&server, "DELETE", "/v2/positions/AAPL", 200, market_close).await;
    let resting = alpaca_order_json(&json!({"id": "limit-close", "type": "limit"}));
    mount_json(&server, "POST", "/v2/orders", 200, resting).await;
    let adapter = test_adapter(&base_url);
    (server, adapter)
}

/// Bodies of the orders sent, having checked nothing was closed at market.
async fn orders_sent(server: &MockServer) -> Vec<Value> {
    let requests = server.received_requests().await.unwrap();
    assert!(
        requests.iter().all(|r| r.method.as_str() != "DELETE"),
        "a market close was sent"
    );
    requests
        .iter()
        .filter(|r| r.method.as_str() == "POST")
        .map(|r| r.body_json().unwrap())
        .collect()
}

#[tokio::test]
async fn closing_a_long_at_a_limit_sends_a_sell_limit_order() {
    let (server, adapter) = broker_holding(alpaca_position_json("AAPL")).await;

    let handle = adapter
        .close_position("AAPL_position", &limit_close(Some(dec!(160.5)), None))
        .await
        .unwrap();

    assert_eq!(handle.id, "limit-close");
    assert_eq!(handle.status, OrderStatus::Open);
    let orders = orders_sent(&server).await;
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0]["symbol"], "AAPL");
    assert_eq!(orders[0]["side"], "sell");
    assert_eq!(orders[0]["type"], "limit");
    assert_eq!(orders[0]["limit_price"], "160.5");
    assert_eq!(orders[0]["qty"], "10");
    assert_eq!(orders[0]["time_in_force"], "gtc");
}

#[tokio::test]
async fn closing_part_of_a_short_at_a_limit_sends_a_buy_limit_order() {
    let mut position = alpaca_position_json("AAPL");
    position["qty"] = json!("-10");
    let (server, adapter) = broker_holding(position).await;

    adapter
        .close_position("AAPL", &limit_close(Some(dec!(140)), Some(dec!(4))))
        .await
        .unwrap();

    let orders = orders_sent(&server).await;
    assert_eq!(orders[0]["side"], "buy");
    assert_eq!(orders[0]["qty"], "4");
}

/// A close for more than is held would open a position the other way.
#[tokio::test]
async fn a_limit_close_larger_than_the_position_is_refused() {
    let (server, adapter) = broker_holding(alpaca_position_json("AAPL")).await;

    let err = adapter
        .close_position("AAPL", &limit_close(Some(dec!(160)), Some(dec!(11))))
        .await
        .unwrap_err();

    assert!(
        matches!(err, GatewayError::InvalidValue { ref field, .. } if field == "quantity"),
        "got: {err:?}"
    );
    assert!(orders_sent(&server).await.is_empty());
}

#[tokio::test]
async fn a_close_whose_price_or_type_cannot_be_honoured_is_refused() {
    let (server, adapter) = broker_holding(alpaca_position_json("AAPL")).await;

    let no_price = limit_close(None, None);
    let err = adapter.close_position("AAPL", &no_price).await.unwrap_err();
    assert!(
        matches!(err, GatewayError::InvalidRequest { .. }),
        "got: {err:?}"
    );

    let price_without_type = ClosePositionRequest {
        limit_price: Some(dec!(160)),
        ..ClosePositionRequest::default()
    };
    let err = adapter
        .close_position("AAPL", &price_without_type)
        .await
        .unwrap_err();
    assert!(
        matches!(err, GatewayError::InvalidValue { .. }),
        "got: {err:?}"
    );

    let stop = ClosePositionRequest {
        order_type: Some(OrderType::Stop),
        ..ClosePositionRequest::default()
    };
    let err = adapter.close_position("AAPL", &stop).await.unwrap_err();
    assert!(
        matches!(err, GatewayError::UnsupportedOperation { .. }),
        "got: {err:?}"
    );

    assert!(orders_sent(&server).await.is_empty());
}

/// Alpaca answers a modify with a new order, which must still be recognisable as
/// a limit close or nothing would cancel it when its position closes.
#[tokio::test]
async fn repricing_a_limit_close_keeps_it_marked_as_one() {
    const ORDER_ID: &str = "33333333-3333-3333-3333-333333333333";
    let (server, adapter) = broker_holding(alpaca_position_json("AAPL")).await;
    adapter
        .close_position("AAPL", &limit_close(Some(dec!(160)), None))
        .await
        .unwrap();
    let marker = orders_sent(&server).await[0]["client_order_id"].clone();

    let path = format!("/v2/orders/{ORDER_ID}");
    let placed = alpaca_order_json(&json!({"id": ORDER_ID, "client_order_id": marker}));
    mount_json(&server, "GET", &path, 200, placed.clone()).await;
    mount_json(&server, "PATCH", &path, 200, placed).await;
    let request = ModifyOrderRequest {
        limit_price: Some(dec!(158)),
        ..ModifyOrderRequest::default()
    };
    adapter.modify_order(ORDER_ID, &request).await.unwrap();

    let requests = server.received_requests().await.unwrap();
    let patch: Value = requests.last().unwrap().body_json().unwrap();
    let replacement = Order {
        client_order_id: patch["client_order_id"].as_str().map(String::from),
        ..test_order()
    };
    assert!(is_limit_close(&replacement), "sent: {patch}");
    assert_ne!(patch["client_order_id"], marker, "Alpaca refuses a used id");
}

/// A live stop reserves the shares, so Alpaca refuses the close. The refusal is
/// the answer: the stop must not be cancelled to make room.
#[tokio::test]
async fn a_limit_close_refused_because_a_stop_is_live_leaves_the_stop() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    let position = alpaca_position_json("AAPL");
    mount_json(&server, "GET", "/v2/positions/AAPL", 200, position).await;
    let refusal = json!({"code": 40_310_000, "message": "insufficient qty available for order"});
    mount_json(&server, "POST", "/v2/orders", 403, refusal).await;

    let err = adapter
        .close_position("AAPL", &limit_close(Some(dec!(160)), None))
        .await
        .unwrap_err();

    assert!(
        matches!(err, GatewayError::OrderRejected { ref reason, .. } if reason.contains("insufficient qty")),
        "got: {err:?}"
    );
    assert_eq!(orders_sent(&server).await.len(), 1);
}
