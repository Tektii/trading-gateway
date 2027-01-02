mod helpers;

use helpers::{alpaca_order_json, alpaca_position_json, test_adapter};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tektii_gateway_alpaca::AlpacaAdapter;
use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::error::GatewayError;
use tektii_gateway_core::limit_close::{is_marker, new_client_order_id};
use tektii_gateway_core::models::{
    ClosePositionRequest, ModifyOrderRequest, OrderQueryParams, OrderStatus, OrderType,
    PositionSide,
};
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
    assert_eq!(position.average_entry_price, Some(dec!(150)));
    assert_eq!(position.current_price, Some(dec!(155)));
    assert_eq!(position.unrealized_pnl, Some(dec!(50)));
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

/// Alpaca's result for one position of a close-all, when it took the order.
fn close_accepted(symbol: &str, order_id: &str) -> Value {
    let order = alpaca_order_json(&json!({"id": order_id, "symbol": symbol, "side": "sell"}));
    json!({"symbol": symbol, "status": 200, "body": order})
}

#[tokio::test]
async fn close_all_positions() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let results = json!([
        close_accepted("AAPL", "close-1"),
        close_accepted("MSFT", "close-2"),
    ]);
    mount_json(&server, "DELETE", "/v2/positions", 207, results).await;

    let handles = adapter.close_all_positions(None).await.unwrap();
    assert_eq!(handles.len(), 2);
    assert_eq!(handles[0].id, "close-1");
    assert_eq!(handles[1].id, "close-2");
}

/// The caller must learn which closes are under way, and must not be told to
/// retry: a client that resends the request would send those closes again.
#[tokio::test]
async fn close_all_positions_names_what_was_accepted_and_what_was_refused() {
    let (server, base_url) = start_mock_server().await;
    let results = json!([
        close_accepted("AAPL", "close-1"),
        {"symbol": "NVDA", "status": 403, "body": {
            "code": 40_310_000,
            "message": "insufficient qty available for order (requested: 10, available: 2)",
        }},
        {"symbol": "TSLA", "status": 500},
        close_accepted("MSFT", "close-2"),
        {"symbol": "AMZN", "status": 200, "body": {"note": "no order"}},
    ]);
    mount_json(&server, "DELETE", "/v2/positions", 207, results).await;

    let adapter = test_adapter(&base_url);
    let err = adapter.close_all_positions(None).await.unwrap_err();

    assert!(!err.is_retryable(), "got: {err:?}");
    let GatewayError::OrderRejected { reason, .. } = err else {
        panic!("Expected OrderRejected, got: {err:?}");
    };
    assert_eq!(
        reason,
        "Alpaca did not confirm every close. Accepted orders: AAPL close-1, MSFT close-2. \
         Not confirmed: NVDA (403: insufficient qty available for order (requested: 10, \
         available: 2)), TSLA (500: null), AMZN (200: {\"note\":\"no order\"})"
    );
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
    const CLOSE_ID: &str = "33333333-3333-3333-3333-333333333333";
    const OWN_ID: &str = "44444444-4444-4444-4444-444444444444";
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    let marker = new_client_order_id();
    let close = alpaca_order_json(&json!({"id": CLOSE_ID, "client_order_id": marker}));
    let own = alpaca_order_json(&json!({"id": OWN_ID, "client_order_id": "limit-close-1"}));
    mount_json(&server, "GET", "/v2/orders", 200, json!([close, own])).await;
    for (id, order) in [(CLOSE_ID, &close), (OWN_ID, &own)] {
        mount_json(
            &server,
            "PATCH",
            &format!("/v2/orders/{id}"),
            200,
            order.clone(),
        )
        .await;
    }
    adapter
        .get_orders(&OrderQueryParams::default())
        .await
        .unwrap();

    let request = ModifyOrderRequest {
        limit_price: Some(dec!(158)),
        ..ModifyOrderRequest::default()
    };
    adapter.modify_order(CLOSE_ID, &request).await.unwrap();
    adapter.modify_order(OWN_ID, &request).await.unwrap();

    let requests = server.received_requests().await.unwrap();
    let bodies: Vec<Value> = requests[1..]
        .iter()
        .map(|r| r.body_json().unwrap())
        .collect();
    assert_eq!(bodies.len(), 2, "a modify makes no request of its own");
    let replacement = bodies[0]["client_order_id"].as_str().unwrap();
    assert!(is_marker(replacement), "sent: {replacement}");
    assert_ne!(replacement, marker, "Alpaca refuses a used id");
    assert!(!is_marker(bodies[1]["client_order_id"].as_str().unwrap()));
}

/// A broker that holds 10 AAPL, whose orders and lookups all fail with a 503.
async fn broker_not_answering() -> (MockServer, AlpacaAdapter) {
    let (server, base_url) = start_mock_server().await;
    let position = alpaca_position_json("AAPL");
    mount_json(&server, "GET", "/v2/positions/AAPL", 200, position).await;
    let down = json!({"message": "unavailable"});
    Mock::given(path("/v2/orders:by_client_order_id"))
        .respond_with(ResponseTemplate::new(503).set_body_json(&down))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503).set_body_json(&down))
        .mount(&server)
        .await;
    let adapter = test_adapter(&base_url);
    (server, adapter)
}

/// Close 4 of 10 while the broker is not answering, and return the id the error
/// names. The broker then answers a lookup of that order with `status`.
async fn close_with_unknown_outcome(
    server: &MockServer,
    adapter: &AlpacaAdapter,
    status: &str,
) -> String {
    let err = adapter
        .close_position("AAPL", &limit_close(Some(dec!(160)), Some(dec!(4))))
        .await
        .unwrap_err()
        .to_string();
    let sent = orders_sent(server).await;
    let id = sent[0]["client_order_id"].as_str().unwrap().to_string();
    assert!(
        err.contains(&id),
        "the error does not name the order: {err}"
    );

    let order = json!({"id": "first-try", "client_order_id": id, "status": status});
    let path = "/v2/orders:by_client_order_id";
    mount_json(server, "GET", path, 200, alpaca_order_json(&order)).await;
    id
}

/// The caller cannot repeat the client order id, so the gateway must notice that
/// this is the same close. Otherwise 8 of the 10 are on sale, not 4.
#[tokio::test]
async fn retrying_a_limit_close_with_an_unknown_outcome_does_not_place_a_second() {
    let (server, adapter) = broker_not_answering().await;
    close_with_unknown_outcome(&server, &adapter, "new").await;
    let sent = orders_sent(&server).await.len();

    let handle = adapter
        .close_position("AAPL", &limit_close(Some(dec!(160)), Some(dec!(4))))
        .await
        .unwrap();

    assert_eq!(handle.id, "first-try");
    assert_eq!(orders_sent(&server).await.len(), sent);
}

/// An earlier try that was cancelled closed nothing, so the retry is a new order.
#[tokio::test]
async fn retrying_a_limit_close_that_was_cancelled_places_a_new_one() {
    let (server, adapter) = broker_not_answering().await;
    let first = close_with_unknown_outcome(&server, &adapter, "canceled").await;
    let sent = orders_sent(&server).await.len();

    let _ = adapter
        .close_position("AAPL", &limit_close(Some(dec!(160)), Some(dec!(4))))
        .await;

    let orders = orders_sent(&server).await;
    assert!(orders.len() > sent, "nothing was sent");
    assert_ne!(orders[sent]["client_order_id"], first.as_str());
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
