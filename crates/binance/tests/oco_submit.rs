//! An order joins its OCO group only once Binance has answered its submit.

mod helpers;

use std::sync::Arc;
use std::time::Duration;

use helpers::{
    binance_coin_order_json, binance_futures_order_json, binance_spot_order_json,
    test_coin_futures_adapter, test_futures_adapter, test_spot_adapter,
};
use serde_json::{Value, json};
use tektii_gateway_test_support::oco::double_exits_after_a_fill_during_the_submit;
use tektii_gateway_test_support::wiremock_helpers::start_mock_server;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A Binance that answers the first submit with order 1, and the second, later, with
/// order 2.
async fn start(order_json: fn(&Value) -> Value) -> (MockServer, String) {
    let (server, base_url) = start_mock_server().await;
    for (id, delay) in [(1, 0), (2, 300)] {
        let answer = ResponseTemplate::new(200).set_body_json(order_json(&json!({"orderId": id})));
        Mock::given(method("POST"))
            .respond_with(answer.set_delay(Duration::from_millis(delay)))
            .up_to_n_times(1)
            .mount(&server)
            .await;
    }
    (server, base_url)
}

#[tokio::test]
async fn a_fill_during_a_spot_submit_counts_towards_a_double_exit() {
    let (_server, base_url) = start(binance_spot_order_json).await;
    let adapter = Arc::new(test_spot_adapter(&base_url));
    let router = adapter.event_router();
    let alerts = double_exits_after_a_fill_during_the_submit(adapter, router, ["1", "2"]).await;
    assert_eq!(alerts, 1);
}

#[tokio::test]
async fn a_fill_during_a_futures_submit_counts_towards_a_double_exit() {
    let (_server, base_url) = start(binance_futures_order_json).await;
    let adapter = Arc::new(test_futures_adapter(&base_url));
    let router = adapter.event_router();
    let alerts = double_exits_after_a_fill_during_the_submit(adapter, router, ["1", "2"]).await;
    assert_eq!(alerts, 1);
}

#[tokio::test]
async fn a_fill_during_a_coin_futures_submit_counts_towards_a_double_exit() {
    let (_server, base_url) = start(binance_coin_order_json).await;
    let adapter = Arc::new(test_coin_futures_adapter(&base_url));
    let router = adapter.event_router();
    let alerts = double_exits_after_a_fill_during_the_submit(adapter, router, ["1", "2"]).await;
    assert_eq!(alerts, 1);
}
