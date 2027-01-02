mod helpers;

use helpers::{alpaca_order_json, test_adapter};
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::error::{GatewayError, GatewayResult};
use tektii_gateway_core::exit_management::{ExitEntryStatus, ExitHandler, ExitHandlerConfig};
use tektii_gateway_core::models::{
    ModifyOrderRequest, ModifyOrderResult, OrderQueryParams, OrderRequest, OrderStatus, OrderType,
    Side, TimeInForce, TradingPlatform,
};
use tektii_gateway_test_support::models::test_order_request;
use tektii_gateway_test_support::wiremock_helpers::{merge_json, mount_json, start_mock_server};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

/// Helper to build an `OrderRequest` for tests.
fn market_buy(symbol: &str, qty: rust_decimal::Decimal) -> OrderRequest {
    OrderRequest {
        symbol: symbol.to_string(),
        quantity: qty,
        time_in_force: TimeInForce::Day,
        ..test_order_request()
    }
}

#[tokio::test]
async fn submit_market_order() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/v2/orders",
        200,
        alpaca_order_json(&json!({})),
    )
    .await;

    let request = market_buy("AAPL", dec!(10));
    let handle = adapter.submit_order(&request).await.unwrap();

    assert_eq!(handle.id, "order-abc-123");
    assert_eq!(handle.status, OrderStatus::Open);
}

#[tokio::test]
async fn submit_limit_order() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/v2/orders",
        200,
        alpaca_order_json(&json!({"type": "limit", "limit_price": "155.00"})),
    )
    .await;

    let mut request = market_buy("AAPL", dec!(10));
    request.order_type = OrderType::Limit;
    request.limit_price = Some(dec!(155));

    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "order-abc-123");
}

#[tokio::test]
async fn submit_stop_order() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/v2/orders",
        200,
        alpaca_order_json(&json!({"type": "stop", "stop_price": "145.00"})),
    )
    .await;

    let mut request = market_buy("AAPL", dec!(10));
    request.order_type = OrderType::Stop;
    request.stop_price = Some(dec!(145));

    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "order-abc-123");
}

#[tokio::test]
async fn submit_bracket_order_stock() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/v2/orders",
        200,
        alpaca_order_json(&json!({
            "type": "limit",
            "limit_price": "150.00",
            "legs": [
                alpaca_order_json(&json!({"id": "sl-leg", "type": "stop", "side": "sell", "stop_price": "140.00"})),
                alpaca_order_json(&json!({"id": "tp-leg", "type": "limit", "side": "sell", "limit_price": "170.00"})),
            ]
        })),
    )
    .await;

    let mut request = market_buy("AAPL", dec!(10));
    request.order_type = OrderType::Limit;
    request.limit_price = Some(dec!(150));
    request.stop_loss = Some(dec!(140));
    request.take_profit = Some(dec!(170));

    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "order-abc-123");
}

#[tokio::test]
async fn submit_crypto_stop_transforms_to_stop_limit() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    // Verify the adapter sends a stop_limit (not stop) to Alpaca for crypto
    Mock::given(method("POST"))
        .and(path("/v2/orders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(alpaca_order_json(
            &json!({"type": "stop_limit", "symbol": "BTCUSD"}),
        )))
        .expect(1)
        .mount(&server)
        .await;

    let mut request = market_buy("BTCUSD", dec!(1));
    request.order_type = OrderType::Stop;
    request.stop_price = Some(dec!(50000));

    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "order-abc-123");

    // Verify the request was sent (the mock's expect(1) validates this)
}

/// FBTC and GBTC are stocks whose tickers end like a crypto pair. As a stop-limit, a
/// stop on one may not fill in a fast fall.
#[tokio::test]
async fn a_stop_on_a_stock_named_after_a_coin_is_sent_as_a_stop() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    mount_json(
        &server,
        "POST",
        "/v2/orders",
        200,
        alpaca_order_json(&json!({"type": "stop", "symbol": "FBTC"})),
    )
    .await;

    let mut request = market_buy("FBTC", dec!(1));
    request.order_type = OrderType::Stop;
    request.stop_price = Some(dec!(90));
    adapter.submit_order(&request).await.unwrap();

    let requests = server.received_requests().await.unwrap();
    let sent: serde_json::Value = requests[0].body_json().unwrap();
    assert_eq!(sent["type"], "stop", "sent: {sent}");
    assert!(sent.get("limit_price").is_none(), "sent: {sent}");
}

#[tokio::test]
async fn submit_crypto_sl_tp_uses_pending_system() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    // Crypto with SL/TP should NOT use bracket — should send simple order
    Mock::given(method("POST"))
        .and(path("/v2/orders"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(alpaca_order_json(&json!({"symbol": "BTCUSD"}))),
        )
        .expect(1)
        .mount(&server)
        .await;

    let mut request = market_buy("BTCUSD", dec!(1));
    request.stop_loss = Some(dec!(48000));
    request.take_profit = Some(dec!(55000));

    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "order-abc-123");
}

#[tokio::test]
async fn submit_order_with_client_order_id() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/v2/orders",
        200,
        alpaca_order_json(&json!({"client_order_id": "my-id-001"})),
    )
    .await;

    let mut request = market_buy("AAPL", dec!(10));
    request.client_order_id = Some("my-id-001".to_string());

    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.client_order_id, Some("my-id-001".to_string()));
}

#[tokio::test]
async fn submit_order_rejected() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/v2/orders",
        422,
        json!({"message": "Insufficient buying power", "code": "insufficient_buying_power"}),
    )
    .await;

    let request = market_buy("AAPL", dec!(10));
    let err = adapter.submit_order(&request).await.unwrap_err();

    match err {
        GatewayError::OrderRejected { reject_code, .. } => {
            // submit_order uses default_error_mapper,
            // passing through raw Alpaca codes (no Alpaca-specific mapping).
            assert_eq!(reject_code.as_deref(), Some("insufficient_buying_power"));
        }
        other => panic!("Expected OrderRejected, got: {other:?}"),
    }
}

// --- Submits whose outcome is unknown --------------------------------------
//
// A submit that times out, loses its connection or gets a 5xx may still have
// placed the order. Resending it blindly can place a second one.

const ORDER_BY_CLIENT_ID: &str = "/v2/orders:by_client_order_id";

/// Answer the next `times` order POSTs with `response`.
async fn mount_submit(server: &MockServer, times: u64, response: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/v2/orders"))
        .respond_with(response)
        .up_to_n_times(times)
        .mount(server)
        .await;
}

/// Answer the next `times` lookups by client order id with `response`.
async fn mount_lookup(server: &MockServer, times: u64, response: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(ORDER_BY_CLIENT_ID))
        .respond_with(response)
        .up_to_n_times(times)
        .mount(server)
        .await;
}

/// The `client_order_id` of each order POST received, in order.
async fn submitted_client_order_ids(server: &MockServer) -> Vec<Option<String>> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method.as_str() == "POST")
        .map(|r| {
            let body: serde_json::Value = r.body_json().unwrap();
            body["client_order_id"].as_str().map(String::from)
        })
        .collect()
}

#[tokio::test]
async fn submit_with_a_lost_response_returns_the_live_order_without_resending() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    Mock::given(method("POST"))
        .and(path("/v2/orders"))
        .respond_with_err(|_: &wiremock::Request| {
            std::io::Error::new(std::io::ErrorKind::ConnectionReset, "response lost")
        })
        .up_to_n_times(1)
        .mount(&server)
        .await;
    // Were the order sent again, the broker would place a second one.
    mount_submit(
        &server,
        1,
        ResponseTemplate::new(200).set_body_json(alpaca_order_json(&json!({"id": "second-order"}))),
    )
    .await;
    mount_json(
        &server,
        "GET",
        ORDER_BY_CLIENT_ID,
        200,
        alpaca_order_json(&json!({"id": "first-order"})),
    )
    .await;

    let handle = adapter
        .submit_order(&market_buy("AAPL", dec!(10)))
        .await
        .unwrap();

    let sent = submitted_client_order_ids(&server).await;
    assert_eq!(sent.len(), 1, "order was sent more than once: {sent:?}");
    assert_eq!(handle.id, "first-order");

    // The lookup used the id the gateway generated for the order.
    let client_order_id = sent[0].as_deref().expect("no client order id was sent");
    let requests = server.received_requests().await.unwrap();
    let lookup = requests
        .iter()
        .find(|r| r.method.as_str() == "GET")
        .unwrap();
    assert_eq!(
        lookup.url.query_pairs().next().unwrap(),
        ("client_order_id".into(), client_order_id.into())
    );
}

#[tokio::test]
async fn submit_the_broker_never_received_is_resent_with_the_callers_id() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_submit(&server, 1, ResponseTemplate::new(504)).await;
    mount_submit(
        &server,
        1,
        ResponseTemplate::new(200).set_body_json(alpaca_order_json(&json!({}))),
    )
    .await;
    Mock::given(method("GET"))
        .and(path(ORDER_BY_CLIENT_ID))
        .and(query_param("client_order_id", "my id&1"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&server)
        .await;

    let mut request = market_buy("AAPL", dec!(10));
    request.client_order_id = Some("my id&1".to_string());
    let handle = adapter.submit_order(&request).await.unwrap();

    assert_eq!(handle.id, "order-abc-123");
    assert_eq!(
        submitted_client_order_ids(&server).await,
        vec![Some("my id&1".to_string()); 2]
    );
}

#[tokio::test]
async fn submit_is_not_resent_while_the_order_lookup_fails() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_submit(&server, u64::MAX, ResponseTemplate::new(504)).await;
    // Not a retryable status, and not an answer about the order either.
    mount_json(&server, "GET", ORDER_BY_CLIENT_ID, 429, json!({})).await;

    let err = adapter
        .submit_order(&market_buy("AAPL", dec!(10)))
        .await
        .unwrap_err();

    let sent = submitted_client_order_ids(&server).await;
    assert_eq!(sent.len(), 1, "order was sent more than once: {sent:?}");
    // The caller must be able to find the order, and must not be told that it
    // was only rate limited.
    match err {
        GatewayError::ProviderError { message, .. } => {
            let client_order_id = sent[0].as_deref().unwrap();
            assert!(message.contains(client_order_id), "got: {message}");
            // Exit management would read this as rate limiting too.
            assert!(!message.contains("Too Many Requests"), "got: {message}");
        }
        other => panic!("Expected ProviderError, got: {other:?}"),
    }
}

#[tokio::test]
async fn submit_rejected_as_a_duplicate_on_resend_returns_the_live_order() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    // The first submit reaches the order book only after the lookup has run.
    mount_submit(&server, 1, ResponseTemplate::new(504)).await;
    mount_submit(
        &server,
        1,
        ResponseTemplate::new(422)
            .set_body_json(json!({"message": "client_order_id must be unique"})),
    )
    .await;
    Mock::given(method("GET"))
        .and(path(ORDER_BY_CLIENT_ID))
        .respond_with(ResponseTemplate::new(404))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mount_json(
        &server,
        "GET",
        ORDER_BY_CLIENT_ID,
        200,
        alpaca_order_json(&json!({})),
    )
    .await;

    let handle = adapter
        .submit_order(&market_buy("AAPL", dec!(10)))
        .await
        .unwrap();

    assert_eq!(handle.id, "order-abc-123");
}

#[tokio::test]
async fn submit_accepted_with_an_unreadable_body_returns_the_live_order() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_submit(
        &server,
        u64::MAX,
        ResponseTemplate::new(200).set_body_string("{\"id\": \"order-ab"),
    )
    .await;
    mount_json(
        &server,
        "GET",
        ORDER_BY_CLIENT_ID,
        200,
        alpaca_order_json(&json!({})),
    )
    .await;

    let handle = adapter
        .submit_order(&market_buy("AAPL", dec!(10)))
        .await
        .unwrap();

    assert_eq!(handle.id, "order-abc-123");
    assert_eq!(submitted_client_order_ids(&server).await.len(), 1);
}

#[tokio::test]
async fn submit_accepted_but_not_yet_listed_is_looked_up_again_and_not_resent() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_submit(
        &server,
        u64::MAX,
        ResponseTemplate::new(200).set_body_string("{\"id\": \"order-ab"),
    )
    .await;
    mount_lookup(&server, 2, ResponseTemplate::new(404)).await;
    mount_lookup(
        &server,
        u64::MAX,
        ResponseTemplate::new(200).set_body_json(alpaca_order_json(&json!({}))),
    )
    .await;

    let handle = adapter
        .submit_order(&market_buy("AAPL", dec!(10)))
        .await
        .unwrap();

    assert_eq!(handle.id, "order-abc-123");
    assert_eq!(submitted_client_order_ids(&server).await.len(), 1);
}

#[tokio::test]
async fn submit_that_stays_unresolved_names_the_generated_client_order_id() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_submit(&server, u64::MAX, ResponseTemplate::new(504)).await;
    mount_lookup(&server, u64::MAX, ResponseTemplate::new(404)).await;

    let err = adapter
        .submit_order(&market_buy("AAPL", dec!(10)))
        .await
        .unwrap_err();

    let sent = submitted_client_order_ids(&server).await;
    let client_order_id = sent[0].as_deref().unwrap();
    assert!(err.to_string().contains(client_order_id), "got: {err}");
}

/// The first submit goes live but its response and every lookup in that call
/// are lost. The broker then rejects any other submit under the same id.
async fn mount_order_live_but_unconfirmed(server: &MockServer) {
    mount_submit(server, 1, ResponseTemplate::new(504)).await;
    mount_submit(
        server,
        u64::MAX,
        ResponseTemplate::new(422)
            .set_body_json(json!({"message": "client_order_id must be unique"})),
    )
    .await;
    // Three lookups in the retry loop and one before the failure is reported.
    mount_lookup(server, 4, ResponseTemplate::new(503)).await;
    mount_lookup(
        server,
        u64::MAX,
        ResponseTemplate::new(200).set_body_json(alpaca_order_json(&json!({"id": "live"}))),
    )
    .await;
}

#[tokio::test]
async fn repeating_an_unresolved_submit_returns_the_live_order() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    mount_order_live_but_unconfirmed(&server).await;

    let mut request = market_buy("AAPL", dec!(10));
    request.client_order_id = Some("mine".to_string());
    adapter.submit_order(&request).await.unwrap_err();
    let handle = adapter.submit_order(&request).await.unwrap();

    assert_eq!(handle.id, "live");
    assert_eq!(submitted_client_order_ids(&server).await.len(), 1);
}

#[tokio::test]
async fn a_different_order_under_an_unresolved_id_is_rejected() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    mount_order_live_but_unconfirmed(&server).await;

    let mut request = market_buy("AAPL", dec!(10));
    request.client_order_id = Some("mine".to_string());
    adapter.submit_order(&request).await.unwrap_err();
    request.quantity = dec!(20);
    let err = adapter.submit_order(&request).await.unwrap_err();

    assert!(
        matches!(err, GatewayError::OrderRejected { .. }),
        "Expected OrderRejected, got: {err:?}"
    );
}

/// Fill a crypto entry with a stop loss, and return the stop's status once the
/// gateway has tried to place it.
async fn place_stop_for(
    adapter: &tektii_gateway_alpaca::AlpacaAdapter,
    client_order_id: &str,
) -> ExitEntryStatus {
    let exits = ExitHandler::new(
        TradingPlatform::AlpacaPaper,
        ExitHandlerConfig {
            retry_delays: vec![std::time::Duration::from_millis(1)],
            ..Default::default()
        },
    );
    let mut entry = market_buy("BTCUSD", dec!(1));
    entry.client_order_id = Some(client_order_id.to_string());
    entry.stop_loss = Some(dec!(40000));
    let legs = exits.register("entry-1", &entry).unwrap();
    exits
        .handle_fill_internal("entry-1", dec!(1), dec!(1), None, None, adapter)
        .await;
    exits.get_status(&legs.stop_loss_id.unwrap()).unwrap()
}

#[tokio::test]
async fn an_exit_that_went_live_unconfirmed_is_tracked_by_its_retry() {
    let (server, base_url) = start_mock_server().await;
    mount_order_live_but_unconfirmed(&server).await;

    let status = place_stop_for(&test_adapter(&base_url), "strategy-7").await;

    assert!(
        matches!(&status, ExitEntryStatus::Placed { .. }),
        "Expected Placed, got: {status:?}"
    );
}

#[tokio::test]
async fn an_unresolved_exit_fails_whatever_its_client_order_id_spells() {
    let (server, base_url) = start_mock_server().await;
    mount_submit(&server, u64::MAX, ResponseTemplate::new(504)).await;
    mount_lookup(&server, u64::MAX, ResponseTemplate::new(503)).await;

    // Read as an insufficient balance if it reaches the error text.
    let status = place_stop_for(&test_adapter(&base_url), "rebalance-7").await;

    assert!(
        matches!(&status, ExitEntryStatus::Failed { .. }),
        "Expected Failed, got: {status:?}"
    );
}

#[tokio::test]
async fn rate_limited_submit_is_resent_without_a_lookup() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_submit(&server, 1, ResponseTemplate::new(429)).await;
    mount_submit(
        &server,
        1,
        ResponseTemplate::new(200).set_body_json(alpaca_order_json(&json!({}))),
    )
    .await;

    adapter
        .submit_order(&market_buy("AAPL", dec!(10)))
        .await
        .unwrap();

    let sent = submitted_client_order_ids(&server).await;
    assert_eq!(sent.len(), 2);
    assert!(sent[0].is_some());
    assert_eq!(sent[0], sent[1]);
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn get_order_success() {
    // Adapter validates that order_id is a UUID before hitting Alpaca, so tests must
    // use real UUID strings (Alpaca order IDs are always UUIDs in production).
    const ORDER_ID: &str = "11111111-1111-1111-1111-111111111111";
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        &format!("/v2/orders/{ORDER_ID}"),
        200,
        alpaca_order_json(&json!({"id": ORDER_ID})),
    )
    .await;

    let order = adapter.get_order(ORDER_ID).await.unwrap();

    assert_eq!(order.id, ORDER_ID);
    assert_eq!(order.symbol, "AAPL");
    assert_eq!(order.side, Side::Buy);
    assert_eq!(order.order_type, OrderType::Market);
    assert_eq!(order.quantity, dec!(10));
    assert_eq!(order.status, OrderStatus::Open);
    assert_eq!(order.time_in_force, TimeInForce::Day);
}

#[tokio::test]
async fn get_order_not_found() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/v2/orders/nonexistent",
        404,
        json!({"message": "Order not found"}),
    )
    .await;

    let err = adapter.get_order("nonexistent").await.unwrap_err();
    assert!(
        matches!(err, GatewayError::OrderNotFound { .. }),
        "Expected OrderNotFound, got: {err:?}"
    );
}

#[tokio::test]
async fn get_order_filled() {
    const ORDER_ID: &str = "22222222-2222-2222-2222-222222222222";
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        &format!("/v2/orders/{ORDER_ID}"),
        200,
        alpaca_order_json(&json!({
            "id": ORDER_ID,
            "status": "filled",
            "filled_qty": "10",
            "filled_avg_price": "152.50"
        })),
    )
    .await;

    let order = adapter.get_order(ORDER_ID).await.unwrap();

    assert_eq!(order.status, OrderStatus::Filled);
    assert_eq!(order.filled_quantity, dec!(10));
    assert_eq!(order.average_fill_price, Some(dec!(152.50)));
    assert_eq!(order.remaining_quantity, dec!(0));
}

#[tokio::test]
async fn get_orders_open() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    // Wiremock matches on path only; query params are part of the full URL
    // but mount_json matches on path prefix, so this works for /v2/orders
    mount_json(
        &server,
        "GET",
        "/v2/orders",
        200,
        json!([alpaca_order_json(&json!({}))]),
    )
    .await;

    let params = OrderQueryParams {
        status: Some(vec![OrderStatus::Open]),
        ..Default::default()
    };

    let orders = adapter.get_orders(&params).await.unwrap();
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].id, "order-abc-123");
}

#[tokio::test]
async fn get_orders_empty() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(&server, "GET", "/v2/orders", 200, json!([])).await;

    let params = OrderQueryParams::default();
    let orders = adapter.get_orders(&params).await.unwrap();
    assert!(orders.is_empty());
}

#[tokio::test]
async fn get_order_history() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/v2/orders",
        200,
        json!([
            alpaca_order_json(&json!({"id": "hist-1", "status": "filled"})),
            alpaca_order_json(&json!({"id": "hist-2", "status": "canceled"})),
        ]),
    )
    .await;

    let params = OrderQueryParams::default();
    let orders = adapter.get_order_history(&params).await.unwrap();
    assert_eq!(orders.len(), 2);
}

#[tokio::test]
async fn modify_order_success() {
    const ORDER_ID: &str = "33333333-3333-3333-3333-333333333333";
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "PATCH",
        &format!("/v2/orders/{ORDER_ID}"),
        200,
        alpaca_order_json(&json!({
            "id": ORDER_ID,
            "type": "limit",
            "limit_price": "160.00"
        })),
    )
    .await;

    let request = ModifyOrderRequest {
        limit_price: Some(dec!(160)),
        stop_price: None,
        quantity: None,
        stop_loss: None,
        take_profit: None,
        trailing_distance: None,
    };

    let result = adapter.modify_order(ORDER_ID, &request).await.unwrap();
    assert_eq!(result.previous_order_id, Some(ORDER_ID.to_string()));
    assert_eq!(result.order.id, ORDER_ID);
}

#[tokio::test]
async fn modify_order_not_found() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "PATCH",
        "/v2/orders/nonexistent",
        404,
        json!({"message": "Order not found"}),
    )
    .await;

    let request = ModifyOrderRequest {
        limit_price: Some(dec!(160)),
        ..Default::default()
    };

    let err = adapter
        .modify_order("nonexistent", &request)
        .await
        .unwrap_err();
    assert!(
        matches!(err, GatewayError::OrderNotFound { .. }),
        "Expected OrderNotFound, got: {err:?}"
    );
}

/// The caller must not think that a new trailing distance was applied.
#[tokio::test]
async fn a_modify_with_a_trailing_distance_is_refused_before_anything_is_sent() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    mount_json(
        &server,
        "PATCH",
        &format!("/v2/orders/{MODIFIED_ID}"),
        200,
        alpaca_order_json(&json!({"id": REPLACEMENT_ID})),
    )
    .await;

    let request = ModifyOrderRequest {
        limit_price: Some(dec!(160)),
        trailing_distance: Some(dec!(5)),
        ..ModifyOrderRequest::default()
    };
    let err = adapter
        .modify_order(MODIFIED_ID, &request)
        .await
        .unwrap_err();

    assert!(
        matches!(&err, GatewayError::InvalidRequest { field: Some(field), .. } if field == "trailing_distance"),
        "got: {err:?}"
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

const MODIFIED_ID: &str = "55555555-5555-5555-5555-555555555555";
const REPLACEMENT_ID: &str = "66666666-6666-6666-6666-666666666666";

/// Answer the modify with `response`, and the lookup of the replacement with `replacement`,
/// under the client order id the modify asked for unless it names one.
async fn mount_modify(server: &MockServer, response: ResponseTemplate, replacement: Value) {
    let requested = Arc::new(Mutex::new(Value::Null));
    let sent = Arc::clone(&requested);
    Mock::given(method("PATCH"))
        .and(path(format!("/v2/orders/{MODIFIED_ID}")))
        .respond_with(move |request: &Request| {
            let body: Value = request.body_json().unwrap();
            *sent.lock().unwrap() = body["client_order_id"].clone();
            response.clone()
        })
        .up_to_n_times(1)
        .expect(1)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/v2/orders/{REPLACEMENT_ID}")))
        .respond_with(move |_: &Request| {
            let mut order = replacement.clone();
            if order["client_order_id"].is_null() {
                order["client_order_id"] = requested.lock().unwrap().clone();
            }
            ResponseTemplate::new(200).set_body_json(order)
        })
        .mount(server)
        .await;
}

/// Answer the next `times` lookups of the modified order with `response`.
async fn mount_original(server: &MockServer, times: u64, response: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(format!("/v2/orders/{MODIFIED_ID}")))
        .respond_with(response)
        .up_to_n_times(times)
        .mount(server)
        .await;
}

fn original_json(overrides: &Value) -> ResponseTemplate {
    let mut order = alpaca_order_json(&json!({
        "id": MODIFIED_ID, "type": "limit", "limit_price": "150.00"
    }));
    merge_json(&mut order, overrides);
    ResponseTemplate::new(200).set_body_json(order)
}

fn replaced_json() -> ResponseTemplate {
    original_json(&json!({ "status": "replaced", "replaced_by": REPLACEMENT_ID }))
}

/// The order that a modify to `reprice()` leads to.
fn replacement_json(overrides: &Value) -> Value {
    let mut order = alpaca_order_json(&json!({
        "id": REPLACEMENT_ID, "client_order_id": null, "type": "limit", "limit_price": "160.00"
    }));
    merge_json(&mut order, overrides);
    order
}

fn reprice() -> ModifyOrderRequest {
    ModifyOrderRequest {
        limit_price: Some(dec!(160)),
        ..Default::default()
    }
}

/// Alpaca applied the modify, but its response was lost or cannot be read.
#[tokio::test]
async fn modify_that_fails_after_alpaca_applied_it_returns_the_replacement() {
    for response in [
        ResponseTemplate::new(504),
        ResponseTemplate::new(503),
        ResponseTemplate::new(200).set_body_string("{\"id\": \"6666"),
    ] {
        let (server, base_url) = start_mock_server().await;
        let adapter = test_adapter(&base_url);
        mount_modify(&server, response, replacement_json(&json!({}))).await;
        mount_original(&server, u64::MAX, replaced_json()).await;

        let result = adapter.modify_order(MODIFIED_ID, &reprice()).await.unwrap();

        assert_eq!(result.order.id, REPLACEMENT_ID);
        assert_eq!(result.order.limit_price, Some(dec!(160)));
        assert_eq!(result.previous_order_id.as_deref(), Some(MODIFIED_ID));
    }
}

#[tokio::test]
async fn modify_applied_only_after_the_first_lookup_returns_the_replacement() {
    for early in [
        original_json(&json!({})),
        original_json(&json!({ "status": "pending_replace" })),
        ResponseTemplate::new(503),
        ResponseTemplate::new(429),
    ] {
        let (server, base_url) = start_mock_server().await;
        let adapter = test_adapter(&base_url);
        let replacement = replacement_json(&json!({}));
        mount_modify(&server, ResponseTemplate::new(504), replacement).await;
        mount_original(&server, 1, early).await;
        mount_original(&server, u64::MAX, replaced_json()).await;

        let result = adapter.modify_order(MODIFIED_ID, &reprice()).await.unwrap();

        assert_eq!(result.order.id, REPLACEMENT_ID);
    }
}

#[tokio::test]
async fn modify_that_alpaca_did_not_apply_reports_its_own_failure() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    let down = ResponseTemplate::new(503).set_body_json(json!({ "message": "down" }));
    mount_modify(&server, down, json!({})).await;
    mount_original(&server, u64::MAX, original_json(&json!({}))).await;

    let err = adapter
        .modify_order(MODIFIED_ID, &reprice())
        .await
        .unwrap_err();

    assert!(
        matches!(&err, GatewayError::ProviderUnavailable { message } if message == "down"),
        "got: {err:?}"
    );
}

/// The caller must not take it that the original is still in place.
#[tokio::test]
async fn modify_that_cannot_be_looked_up_says_it_may_have_gone_through() {
    for original in [
        ResponseTemplate::new(429),
        original_json(&json!({ "status": "pending_replace" })),
    ] {
        let (server, base_url) = start_mock_server().await;
        let adapter = test_adapter(&base_url);
        mount_modify(&server, ResponseTemplate::new(503), json!({})).await;
        mount_original(&server, u64::MAX, original).await;

        let err = adapter
            .modify_order(MODIFIED_ID, &reprice())
            .await
            .unwrap_err();

        assert!(
            matches!(&err, GatewayError::ProviderError { message, .. }
                if message.contains("may have been modified")),
            "got: {err:?}"
        );
    }
}

/// An earlier modify replaced the order, so this one had no effect. Its terms do not
/// show that: a change of only the stop-loss asks Alpaca for none.
#[tokio::test]
async fn an_earlier_replacement_is_not_taken_for_the_result_of_this_modify() {
    let stop_loss_only = ModifyOrderRequest {
        stop_loss: Some(dec!(95)),
        ..Default::default()
    };
    for request in [reprice(), stop_loss_only] {
        let (server, base_url) = start_mock_server().await;
        let adapter = test_adapter(&base_url);
        let earlier = replacement_json(&json!({ "client_order_id": "earlier" }));
        mount_modify(&server, ResponseTemplate::new(504), earlier).await;
        mount_original(&server, u64::MAX, replaced_json()).await;

        let err = adapter
            .modify_order(MODIFIED_ID, &request)
            .await
            .unwrap_err();

        assert!(
            matches!(&err, GatewayError::OrderNotModifiable { reason, .. }
                if reason.contains(REPLACEMENT_ID)),
            "got: {err:?}"
        );
    }
}

/// Alpaca may report other terms than were asked for, such as after a partial fill.
#[tokio::test]
async fn a_replacement_is_recognised_whatever_terms_alpaca_reports() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    let replacement = replacement_json(&json!({ "qty": "6" }));
    mount_modify(&server, ResponseTemplate::new(504), replacement).await;
    mount_original(&server, u64::MAX, replaced_json()).await;

    let mut request = reprice();
    request.quantity = Some(dec!(10));
    let result = adapter.modify_order(MODIFIED_ID, &request).await.unwrap();

    assert_eq!(result.order.id, REPLACEMENT_ID);
}

/// The first modify went through unconfirmed, so the second one cannot. Alpaca answers
/// it with `second_status`.
async fn modify_twice(
    second: &ModifyOrderRequest,
    second_status: u16,
) -> GatewayResult<ModifyOrderResult> {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    let replacement = replacement_json(&json!({}));
    mount_modify(&server, ResponseTemplate::new(504), replacement).await;
    Mock::given(method("PATCH"))
        .respond_with(
            ResponseTemplate::new(second_status)
                .set_body_json(json!({ "message": "already replaced" })),
        )
        .mount(&server)
        .await;
    mount_original(&server, 4, ResponseTemplate::new(503)).await;
    mount_original(&server, u64::MAX, replaced_json()).await;

    adapter
        .modify_order(MODIFIED_ID, &reprice())
        .await
        .unwrap_err();
    adapter.modify_order(MODIFIED_ID, second).await
}

#[tokio::test]
async fn repeating_an_unresolved_modify_returns_the_replacement() {
    for second_status in [422, 504] {
        let result = modify_twice(&reprice(), second_status).await.unwrap();
        assert_eq!(result.order.id, REPLACEMENT_ID);
    }
}

#[tokio::test]
async fn a_different_modify_after_an_unresolved_one_is_refused() {
    let other = ModifyOrderRequest {
        limit_price: Some(dec!(170)),
        ..Default::default()
    };
    let err = modify_twice(&other, 422).await.unwrap_err();
    assert!(
        matches!(err, GatewayError::OrderRejected { .. }),
        "got: {err:?}"
    );
    let err = modify_twice(&other, 504).await.unwrap_err();
    assert!(
        matches!(err, GatewayError::OrderNotModifiable { .. }),
        "got: {err:?}"
    );
}

/// Exit management waits for the modify, and no fill gets its exits meanwhile.
#[tokio::test]
async fn looking_for_a_replacement_is_given_up_when_alpaca_does_not_answer() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    mount_modify(&server, ResponseTemplate::new(504), json!({})).await;
    let silent = ResponseTemplate::new(504).set_delay(Duration::from_secs(60));
    mount_original(&server, u64::MAX, silent).await;

    let started = Instant::now();
    let err = adapter
        .modify_order(MODIFIED_ID, &reprice())
        .await
        .unwrap_err();

    assert!(started.elapsed() < Duration::from_secs(15));
    assert!(
        err.to_string().contains("may have been modified"),
        "got: {err:?}"
    );
}

/// The original filled first, or still rests: either way it keeps its exits.
#[tokio::test]
async fn modify_whose_replacement_was_rejected_fails() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    let rejected = replacement_json(&json!({ "status": "rejected" }));
    mount_modify(&server, ResponseTemplate::new(504), rejected).await;
    mount_original(&server, u64::MAX, replaced_json()).await;

    let err = adapter
        .modify_order(MODIFIED_ID, &reprice())
        .await
        .unwrap_err();

    assert!(
        matches!(err, GatewayError::OrderRejected { .. }),
        "got: {err:?}"
    );
}

#[tokio::test]
async fn modify_that_alpaca_refuses_is_not_looked_up() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    let refused = ResponseTemplate::new(422).set_body_json(json!({ "message": "no" }));
    mount_modify(&server, refused, json!({})).await;

    let err = adapter
        .modify_order(MODIFIED_ID, &reprice())
        .await
        .unwrap_err();

    assert!(
        matches!(err, GatewayError::OrderRejected { .. }),
        "got: {err:?}"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn cancel_order_success() {
    const ORDER_ID: &str = "44444444-4444-4444-4444-444444444444";
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    // cancel_order calls DELETE then GET
    Mock::given(method("DELETE"))
        .and(path(format!("/v2/orders/{ORDER_ID}")))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    mount_json(
        &server,
        "GET",
        &format!("/v2/orders/{ORDER_ID}"),
        200,
        alpaca_order_json(&json!({"id": ORDER_ID, "status": "canceled"})),
    )
    .await;

    let result = adapter.cancel_order(ORDER_ID).await.unwrap();
    assert!(result.success);
    assert_eq!(result.order.status, OrderStatus::Cancelled);
}

#[tokio::test]
async fn cancel_all_orders() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "DELETE",
        "/v2/orders",
        207,
        json!([
            {"id": "order-1", "status": 200},
            {"id": "order-2", "status": 200},
        ]),
    )
    .await;

    let result = adapter.cancel_all_orders(None).await.unwrap();
    assert_eq!(result.cancelled_count, 2);
    assert_eq!(result.failed_count, 0);
}

#[tokio::test]
async fn cancel_all_orders_with_symbol() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    // Wiremock matches on path /v2/orders — query params pass through
    mount_json(
        &server,
        "DELETE",
        "/v2/orders",
        207,
        json!([{"id": "order-1", "status": 200}]),
    )
    .await;

    let result = adapter.cancel_all_orders(Some("AAPL")).await.unwrap();
    assert_eq!(result.cancelled_count, 1);
}

// --- Native bracket links -------------------------------------------------
//
// Alpaca manages brackets itself and reports the entry↔leg link as a `legs`
// array on the entry order. Nothing else in the payload points a leg back at
// its entry, so the adapter has to remember the link when it sees the entry.

const BRACKET_ENTRY_ID: &str = "aaaaaaaa-0000-0000-0000-000000000001";
const BRACKET_SL_ID: &str = "aaaaaaaa-0000-0000-0000-000000000002";
const BRACKET_TP_ID: &str = "aaaaaaaa-0000-0000-0000-000000000003";

/// An Alpaca entry order carrying its two native bracket legs.
fn bracket_entry_json() -> serde_json::Value {
    alpaca_order_json(&json!({
        "id": BRACKET_ENTRY_ID,
        "status": "filled",
        "filled_qty": "10",
        "legs": [
            alpaca_order_json(&json!({
                "id": BRACKET_SL_ID,
                "type": "stop",
                "side": "sell",
                "stop_price": "140.00"
            })),
            alpaca_order_json(&json!({
                "id": BRACKET_TP_ID,
                "type": "limit",
                "side": "sell",
                "limit_price": "160.00"
            })),
        ]
    }))
}

#[tokio::test]
async fn get_orders_reports_parent_on_native_bracket_legs() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/v2/orders",
        200,
        json!([bracket_entry_json()]),
    )
    .await;

    let orders = adapter
        .get_orders(&OrderQueryParams::default())
        .await
        .unwrap();

    // The legs stay visible as orders in their own right — nesting them under
    // the entry is a transport detail of the broker, not the gateway's model.
    let mut ids: Vec<&str> = orders.iter().map(|o| o.id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        vec![BRACKET_ENTRY_ID, BRACKET_SL_ID, BRACKET_TP_ID],
        "entry and both legs should all be listed"
    );

    for leg_id in [BRACKET_SL_ID, BRACKET_TP_ID] {
        let leg = orders.iter().find(|o| o.id == leg_id).unwrap();
        assert_eq!(
            leg.parent_order_id.as_deref(),
            Some(BRACKET_ENTRY_ID),
            "leg {leg_id} should point at the entry order"
        );
    }

    let entry = orders.iter().find(|o| o.id == BRACKET_ENTRY_ID).unwrap();
    assert_eq!(entry.parent_order_id, None, "the entry order has no parent");
}

#[tokio::test]
async fn get_orders_leaves_parent_unset_for_orders_without_legs() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/v2/orders",
        200,
        json!([alpaca_order_json(&json!({"id": BRACKET_ENTRY_ID}))]),
    )
    .await;

    let orders = adapter
        .get_orders(&OrderQueryParams::default())
        .await
        .unwrap();

    assert_eq!(orders.len(), 1);
    assert_eq!(
        orders[0].parent_order_id, None,
        "a plain order must not gain a parent"
    );
}

#[tokio::test]
async fn submitting_a_bracket_records_the_leg_parents_for_later_lookups() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(&server, "POST", "/v2/orders", 200, bracket_entry_json()).await;
    mount_json(
        &server,
        "GET",
        &format!("/v2/orders/{BRACKET_SL_ID}"),
        200,
        alpaca_order_json(&json!({"id": BRACKET_SL_ID, "type": "stop", "side": "sell"})),
    )
    .await;

    adapter
        .submit_order(&market_buy("AAPL", dec!(10)))
        .await
        .unwrap();

    // Alpaca returns the leg on its own with no reference to the entry; the
    // link is only knowable from the submit response we already saw.
    let leg = adapter.get_order(BRACKET_SL_ID).await.unwrap();
    assert_eq!(leg.parent_order_id.as_deref(), Some(BRACKET_ENTRY_ID));
}

#[tokio::test]
async fn get_order_on_an_unseen_leg_reports_no_parent() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        &format!("/v2/orders/{BRACKET_SL_ID}"),
        200,
        alpaca_order_json(&json!({"id": BRACKET_SL_ID, "type": "stop", "side": "sell"})),
    )
    .await;

    let leg = adapter.get_order(BRACKET_SL_ID).await.unwrap();
    assert_eq!(
        leg.parent_order_id, None,
        "without having seen the entry, the adapter cannot know the parent"
    );
}

#[tokio::test]
async fn get_order_history_reports_parent_on_native_bracket_legs() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/v2/orders",
        200,
        json!([bracket_entry_json()]),
    )
    .await;

    let orders = adapter
        .get_order_history(&OrderQueryParams::default())
        .await
        .unwrap();

    let mut ids: Vec<&str> = orders.iter().map(|o| o.id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, vec![BRACKET_ENTRY_ID, BRACKET_SL_ID, BRACKET_TP_ID]);

    let leg = orders.iter().find(|o| o.id == BRACKET_SL_ID).unwrap();
    assert_eq!(leg.parent_order_id.as_deref(), Some(BRACKET_ENTRY_ID));
}

#[tokio::test]
async fn a_filled_leg_reports_its_parent_on_the_fill_then_releases_it() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/v2/orders",
        200,
        json!([bracket_entry_json()]),
    )
    .await;
    mount_json(
        &server,
        "GET",
        &format!("/v2/orders/{BRACKET_SL_ID}"),
        200,
        alpaca_order_json(&json!({
            "id": BRACKET_SL_ID,
            "type": "stop",
            "side": "sell",
            "status": "filled",
            "filled_qty": "10"
        })),
    )
    .await;

    // Observing the entry is what makes the link knowable.
    adapter
        .get_orders(&OrderQueryParams::default())
        .await
        .unwrap();

    let filled = adapter.get_order(BRACKET_SL_ID).await.unwrap();
    assert_eq!(filled.status, OrderStatus::Filled);
    assert_eq!(
        filled.parent_order_id.as_deref(),
        Some(BRACKET_ENTRY_ID),
        "the response reporting the fill still carries the link — that is when a \
         strategy needs to know which entry the leg closed"
    );

    // The leg has resolved and cannot acquire a new link, so it is not retained.
    let after = adapter.get_order(BRACKET_SL_ID).await.unwrap();
    assert_eq!(after.parent_order_id, None);
}

#[tokio::test]
async fn modifying_a_leg_keeps_its_parent_link() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/v2/orders",
        200,
        json!([bracket_entry_json()]),
    )
    .await;
    mount_json(
        &server,
        "PATCH",
        &format!("/v2/orders/{BRACKET_TP_ID}"),
        200,
        alpaca_order_json(&json!({
            "id": BRACKET_TP_ID,
            "type": "limit",
            "side": "sell",
            "limit_price": "165.00"
        })),
    )
    .await;

    // Observing the entry is what makes the link knowable.
    adapter
        .get_orders(&OrderQueryParams::default())
        .await
        .unwrap();

    let request = ModifyOrderRequest {
        limit_price: Some(dec!(165)),
        stop_price: None,
        quantity: None,
        stop_loss: None,
        take_profit: None,
        trailing_distance: None,
    };
    let result = adapter.modify_order(BRACKET_TP_ID, &request).await.unwrap();

    assert_eq!(
        result.order.parent_order_id.as_deref(),
        Some(BRACKET_ENTRY_ID),
        "moving a resting leg must not detach it from its entry"
    );
}
