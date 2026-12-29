//! Closing an Oanda position at a limit price.

mod helpers;

use std::sync::Arc;
use std::time::Duration;

use chrono::{TimeDelta, Utc};
use helpers::{
    oanda_order_json, oanda_pending_order_json, oanda_position_json, oanda_trade_json_with_id,
    test_adapter,
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::error::GatewayError;
use tektii_gateway_core::limit_close::{
    cancel_orphans_in_background, is_marker, new_client_order_id,
};
use tektii_gateway_core::models::{
    ClosePositionRequest, ModifyOrderRequest, OrderQueryParams, OrderStatus, OrderType,
};
use tektii_gateway_oanda::OandaAdapter;
use tektii_gateway_test_support::wiremock_helpers::{mount_json, start_mock_server};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ACCOUNT: &str = "/v3/accounts/test-account-123";

fn at_limit(limit_price: Decimal, quantity: Option<Decimal>) -> ClosePositionRequest {
    ClosePositionRequest {
        order_type: Some(OrderType::Limit),
        limit_price: Some(limit_price),
        quantity,
    }
}

/// A broker holding `EUR_USD` that answers an order with `status` and `body`.
async fn broker(long: &str, short: &str, status: u16, body: Value) -> (MockServer, OandaAdapter) {
    let (server, base_url) = start_mock_server().await;
    let position = json!({"position": oanda_position_json("EUR_USD", long, short)});
    let url = format!("{ACCOUNT}/positions/EUR_USD");
    mount_json(&server, "GET", &url, 200, position).await;
    mount_json(&server, "POST", &format!("{ACCOUNT}/orders"), status, body).await;
    let adapter = test_adapter(&base_url);
    (server, adapter)
}

/// As [`broker`], accepting the order and leaving it waiting.
async fn broker_holding(long: &str, short: &str) -> (MockServer, OandaAdapter) {
    broker(long, short, 201, oanda_pending_order_json(&json!({}))).await
}

async fn holds_trade(server: &MockServer, id: &str, units: &str) {
    let trade = json!({"trade": oanda_trade_json_with_id(id, "EUR_USD", units)});
    mount_json(server, "GET", &format!("{ACCOUNT}/trades/{id}"), 200, trade).await;
}

/// The orders sent, having checked that nothing was closed at market and no
/// exit was cancelled: Oanda does both with a PUT.
async fn orders_sent(server: &MockServer) -> Vec<Value> {
    let requests = server.received_requests().await.unwrap();
    assert!(
        requests.iter().all(|r| r.method.as_str() != "PUT"),
        "a market close or a cancel was sent"
    );
    requests
        .iter()
        .filter(|r| r.method.as_str() == "POST")
        .map(|r| r.body_json::<Value>().unwrap()["order"].clone())
        .collect()
}

#[tokio::test]
async fn closing_a_long_at_a_limit_sends_a_reduce_only_sell_limit_order() {
    let (server, adapter) = broker_holding("10000", "0").await;

    let handle = adapter
        .close_position("EUR_USD_LONG", &at_limit(dec!(1.2), None))
        .await
        .unwrap();

    assert_eq!(handle.id, "789");
    assert_eq!(handle.status, OrderStatus::Open);
    let orders = orders_sent(&server).await;
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0]["type"], "LIMIT");
    assert_eq!(orders[0]["instrument"], "EUR_USD");
    assert_eq!(orders[0]["units"], "-10000");
    assert_eq!(orders[0]["price"], "1.2");
    assert_eq!(orders[0]["timeInForce"], "GTC");
    assert_eq!(orders[0]["positionFill"], "REDUCE_ONLY");
    assert!(is_marker(
        orders[0]["clientExtensions"]["id"].as_str().unwrap()
    ));
}

#[tokio::test]
async fn closing_part_of_a_short_at_a_limit_sends_a_buy_limit_order() {
    let (server, adapter) = broker_holding("0", "10000").await;

    adapter
        .close_position("EUR_USD_SHORT", &at_limit(dec!(1.05), Some(dec!(4000))))
        .await
        .unwrap();

    let orders = orders_sent(&server).await;
    assert_eq!(orders[0]["units"], "4000");
}

#[tokio::test]
async fn a_close_whose_price_or_type_cannot_be_honoured_is_refused() {
    let (server, adapter) = broker_holding("10000", "0").await;

    let no_price = ClosePositionRequest {
        limit_price: None,
        ..at_limit(dec!(1.2), None)
    };
    let err = adapter.close_position("EUR_USD_LONG", &no_price).await;
    assert!(
        matches!(err, Err(GatewayError::InvalidRequest { .. })),
        "got: {err:?}"
    );

    let stop = ClosePositionRequest {
        order_type: Some(OrderType::Stop),
        ..ClosePositionRequest::default()
    };
    let err = adapter.close_position("EUR_USD_LONG", &stop).await;
    assert!(
        matches!(err, Err(GatewayError::UnsupportedOperation { .. })),
        "got: {err:?}"
    );

    assert!(orders_sent(&server).await.is_empty());
}

#[tokio::test]
async fn a_limit_close_the_broker_refuses_returns_the_refusal() {
    let refusal = json!({"errorMessage": "The units specified are invalid"});
    let (server, adapter) = broker("10000", "0", 400, refusal).await;

    let err = adapter
        .close_position("EUR_USD_LONG", &at_limit(dec!(1.2), None))
        .await
        .unwrap_err();

    assert!(
        matches!(err, GatewayError::InvalidRequest { ref message, .. } if message.contains("units")),
        "got: {err:?}"
    );
    assert_eq!(orders_sent(&server).await.len(), 1);
}

// ---------------------------------------------------------------------------
// A position id that names one trade
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_only_trade_on_its_side_can_be_closed_at_a_limit() {
    let (server, adapter) = broker_holding("10000", "0").await;
    holds_trade(&server, "222", "10000").await;

    adapter
        .close_position("222", &at_limit(dec!(1.2), None))
        .await
        .unwrap();

    let orders = orders_sent(&server).await;
    assert_eq!(orders[0]["units"], "-10000");
    assert_eq!(orders[0]["clientExtensions"]["tag"], "222");
}

/// An Oanda limit order names an instrument, not a trade, so with several trades
/// open it could close one the caller did not mean.
#[tokio::test]
async fn one_trade_among_several_cannot_be_closed_at_a_limit() {
    let (server, adapter) = broker_holding("15000", "0").await;
    holds_trade(&server, "222", "10000").await;

    let err = adapter
        .close_position("222", &at_limit(dec!(1.2), None))
        .await
        .unwrap_err();

    assert!(
        matches!(err, GatewayError::UnsupportedOperation { .. }),
        "got: {err:?}"
    );
    assert!(err.to_string().contains("EUR_USD_LONG"), "got: {err}");
    assert!(orders_sent(&server).await.is_empty());
}

// ---------------------------------------------------------------------------
// Finding a waiting limit close again
// ---------------------------------------------------------------------------

fn waiting_close(id: &str, marker: &str) -> Value {
    oanda_order_json(&json!({
        "id": id,
        "units": "-10000",
        "positionFill": "REDUCE_ONLY",
        "clientExtensions": {"id": marker, "tag": "222"}
    }))
}

/// Oanda lists 50 orders unless asked for more, and a limit close it leaves out
/// would not be cancelled when its position closes.
#[tokio::test]
async fn listing_orders_asks_for_as_many_as_the_caller_wants() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    let listing = json!({"orders": [
        waiting_close("1", &new_client_order_id()),
        oanda_order_json(&json!({"id": "2", "clientExtensions": {"id": "own", "tag": "222"}})),
    ]});
    Mock::given(method("GET"))
        .and(path(format!("{ACCOUNT}/orders")))
        .and(query_param("count", "500"))
        .and(query_param("instrument", "EUR_USD"))
        .respond_with(ResponseTemplate::new(200).set_body_json(listing))
        .mount(&server)
        .await;

    let orders = adapter
        .get_orders(&OrderQueryParams {
            symbol: Some("EUR_USD".to_string()),
            limit: Some(1000),
            ..OrderQueryParams::default()
        })
        .await
        .unwrap();

    assert_eq!(orders[0].position_id.as_deref(), Some("222"));
    assert_eq!(
        orders[1].position_id, None,
        "a caller's own tag is not ours"
    );
}

/// Oanda answers a modify with a new order, which must still be recognisable as
/// a limit close or nothing would cancel it when its position closes.
#[tokio::test]
async fn repricing_a_limit_close_keeps_it_marked_as_one() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    let marker = new_client_order_id();
    for (id, client_id) in [("1", marker.as_str()), ("2", "limit-close-1")] {
        let url = format!("{ACCOUNT}/orders/{id}");
        let order = json!({"order": waiting_close(id, client_id)});
        mount_json(&server, "GET", &url, 200, order).await;
        let replaced = json!({"orderCreateTransaction": {"id": id}});
        mount_json(&server, "PUT", &url, 201, replaced).await;
    }

    let request = ModifyOrderRequest {
        limit_price: Some(dec!(1.3)),
        ..ModifyOrderRequest::default()
    };
    adapter.modify_order("1", &request).await.unwrap();
    adapter.modify_order("2", &request).await.unwrap();

    let requests = server.received_requests().await.unwrap();
    let sent: Vec<Value> = requests
        .iter()
        .filter(|r| r.method.as_str() == "PUT")
        .map(|r| r.body_json::<Value>().unwrap()["order"]["clientExtensions"].clone())
        .collect();
    let replacement = sent[0]["id"].as_str().unwrap();
    assert!(is_marker(replacement), "sent: {replacement}");
    assert_ne!(replacement, marker, "Oanda refuses the id of a live order");
    assert_eq!(sent[0]["tag"], "222");
    assert!(sent[1].is_null(), "sent: {}", sent[1]);
}

/// The trade the close names has gone. Another on the same side is still open, and
/// the waiting order must not close that one instead.
#[tokio::test]
async fn a_waiting_limit_close_is_cancelled_once_the_trade_it_names_closes() {
    let (server, base_url) = start_mock_server().await;
    let waiting = waiting_close("1", &new_client_order_id());
    let mut closed_trade = oanda_trade_json_with_id("222", "EUR_USD", "0");
    closed_trade["state"] = json!("CLOSED");
    let other_trade = oanda_position_json("EUR_USD", "10000", "0");
    for (verb, url, body) in [
        // An order the gateway cannot read must not keep it from finding this one.
        ("GET", "orders", json!({"orders": [{"id": "9"}, waiting]})),
        ("GET", "orders/1", json!({"order": waiting})),
        ("GET", "openPositions", json!({"positions": [other_trade]})),
        ("GET", "trades/222", json!({"trade": closed_trade})),
        ("PUT", "orders/1/cancel", json!({})),
    ] {
        mount_json(&server, verb, &format!("{ACCOUNT}/{url}"), 200, body).await;
    }

    let adapter: Arc<dyn TradingAdapter> = Arc::new(test_adapter(&base_url));
    cancel_orphans_in_background(&adapter);

    for _ in 0..100 {
        let requests = server.received_requests().await.unwrap();
        if requests.iter().any(|r| r.method.as_str() == "PUT") {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the limit close was not cancelled");
}

// ---------------------------------------------------------------------------
// A submit with an unknown outcome
// ---------------------------------------------------------------------------

/// Close 4000 of 10000 while Oanda answers orders with a 503. It then lists the
/// order it was sent in the given state, placed so many minutes ago, or no order
/// at all.
async fn close_with_unknown_outcome(listed: Option<(&str, i64)>) -> (MockServer, OandaAdapter) {
    let down = json!({"errorMessage": "unavailable"});
    let (server, adapter) = broker("10000", "0", 503, down).await;
    let err = close_4000(&adapter).await.unwrap_err().to_string();

    let sent = orders_sent(&server).await;
    let id = client_id(&sent[0]);
    assert!(err.contains(id), "the error does not name the order: {err}");

    let listed: Vec<Value> = listed
        .map(|(state, minutes_ago)| {
            oanda_order_json(&json!({
                "id": "first-try",
                "state": state,
                "createTime": (Utc::now() - TimeDelta::minutes(minutes_ago)).to_rfc3339(),
                "clientExtensions": {"id": id}
            }))
        })
        .into_iter()
        // Order types the gateway cannot read must not hide the one it wants.
        .chain([
            oanda_order_json(&json!({"id": "2", "type": "FIXED_PRICE", "state": "FILLED"})),
            json!({"id": "3"}),
        ])
        .collect();
    lists_every_order(&server, json!(listed), None).await;
    (server, adapter)
}

/// Answer a listing of orders in every state, only `times` times if given.
async fn lists_every_order(server: &MockServer, orders: Value, times: Option<u64>) {
    let mock = Mock::given(method("GET"))
        .and(path(format!("{ACCOUNT}/orders")))
        .and(query_param("state", "ALL"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"orders": orders})));
    match times {
        Some(times) => mock.up_to_n_times(times).mount(server).await,
        None => mock.mount(server).await,
    }
}

fn client_id(order: &Value) -> &str {
    order["clientExtensions"]["id"].as_str().unwrap()
}

async fn close_4000(
    adapter: &OandaAdapter,
) -> Result<tektii_gateway_core::models::OrderHandle, GatewayError> {
    adapter
        .close_position("EUR_USD_LONG", &at_limit(dec!(1.2), Some(dec!(4000))))
        .await
}

/// The caller cannot repeat the client order id, so the gateway must notice that
/// this is the same close. Otherwise 8000 of the 10000 are on sale, not 4000.
#[tokio::test]
async fn retrying_a_limit_close_with_an_unknown_outcome_does_not_place_a_second() {
    for (listed, status) in [
        (("PENDING", 60), OrderStatus::Open),
        (("FILLED", 1), OrderStatus::Filled),
    ] {
        let (server, adapter) = close_with_unknown_outcome(Some(listed)).await;

        let handle = close_4000(&adapter).await.unwrap();

        assert_eq!(handle.id, "first-try");
        assert_eq!(handle.status, status);
        assert_eq!(orders_sent(&server).await.len(), 1);
    }
}

/// The earlier try is there, in a state the gateway does not know. Sending another
/// could sell the same 4000 twice.
#[tokio::test]
async fn a_limit_close_whose_earlier_try_cannot_be_read_is_not_sent_again() {
    let (server, adapter) = close_with_unknown_outcome(Some(("NEW_STATE", 1))).await;

    close_4000(&adapter).await.unwrap_err();

    assert_eq!(orders_sent(&server).await.len(), 1);
}

/// One that filled an hour ago is a different close at the same price. Answering
/// with it would report the position closed while it is still open.
#[tokio::test]
async fn a_limit_close_whose_earlier_try_is_over_is_sent() {
    for listed in [("CANCELLED", 1), ("FILLED", 60)] {
        let (server, adapter) = close_with_unknown_outcome(Some(listed)).await;

        let _ = close_4000(&adapter).await;

        let sent = orders_sent(&server).await;
        assert_eq!(sent.len(), 2, "listed: {listed:?}");
        assert_ne!(client_id(&sent[0]), client_id(&sent[1]));
    }
}

/// An order missing from the listing may still be on its way. Oanda refuses the
/// client id of a pending order, so reusing it cannot leave two waiting.
#[tokio::test]
async fn a_retry_whose_earlier_try_is_not_listed_reuses_its_client_order_id() {
    let (server, adapter) = close_with_unknown_outcome(None).await;

    for _ in 0..2 {
        let _ = close_4000(&adapter).await;
    }

    let sent = orders_sent(&server).await;
    assert_eq!(sent.len(), 3);
    assert!(sent.iter().all(|o| client_id(o) == client_id(&sent[0])));
}

/// The first try turned up between the listing and the retry.
#[tokio::test]
async fn a_retry_refused_because_the_first_try_is_live_returns_the_first_try() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    let position = json!({"position": oanda_position_json("EUR_USD", "10000", "0")});
    let url = format!("{ACCOUNT}/positions/EUR_USD");
    mount_json(&server, "GET", &url, 200, position).await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503).set_body_json(json!({})))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    let duplicate = json!({
        "errorMessage": "The client Order ID is already in use",
        "orderRejectTransaction": {"rejectReason": "CLIENT_ORDER_ID_ALREADY_EXISTS"}
    });
    mount_json(
        &server,
        "POST",
        &format!("{ACCOUNT}/orders"),
        400,
        duplicate,
    )
    .await;
    close_4000(&adapter).await.unwrap_err();
    let sent = orders_sent(&server).await;
    lists_every_order(&server, json!([]), Some(1)).await;
    let first = waiting_close("first-try", client_id(&sent[0]));
    lists_every_order(&server, json!([first]), None).await;

    let handle = close_4000(&adapter).await.unwrap();

    assert_eq!(handle.id, "first-try");
    assert_eq!(handle.status, OrderStatus::Open);
}
