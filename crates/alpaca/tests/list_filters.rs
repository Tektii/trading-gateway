//! What the gateway asks Alpaca for so that it can apply the list filters itself.

mod helpers;

use std::collections::HashMap;
use std::sync::Arc;

use helpers::{alpaca_activity_json, alpaca_order_json, test_adapter};
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::models::{OrderRequest, Side};
use tektii_gateway_test_support::harness::{TestGateway, spawn_test_gateway_with_adapter};
use tektii_gateway_test_support::wiremock_helpers::{mount_json, start_mock_server};
use wiremock::matchers::{path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn ids(gateway: &TestGateway, path: &str) -> Vec<String> {
    let url = format!("{}{path}", gateway.base_url());
    let listed: Vec<Value> = reqwest::get(url).await.unwrap().json().await.unwrap();
    let id = |item: Value| item["id"].as_str().unwrap().to_string();
    listed.into_iter().map(id).collect()
}

/// The query of the last request, as Alpaca reads it.
async fn last_query(server: &MockServer) -> HashMap<String, String> {
    let requests = server.received_requests().await.unwrap();
    let query = requests.last().unwrap().url.query_pairs();
    query.into_owned().collect()
}

#[tokio::test]
async fn orders_are_filtered_by_side_and_client_order_id() {
    let (server, base_url) = start_mock_server().await;
    let orders = json!([
        alpaca_order_json(&json!({"id": "buy", "client_order_id": "other"})),
        alpaca_order_json(&json!({"id": "sell", "client_order_id": "mine", "side": "sell"})),
    ]);
    mount_json(&server, "GET", "/v2/orders", 200, orders).await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    for route in ["/orders", "/orders/history"] {
        for query in ["side=SELL&limit=1", "client_order_id=mine"] {
            let path = format!("{route}?{query}");
            assert_eq!(ids(&gateway, &path).await, ["sell"], "{path}");
            assert_eq!(last_query(&server).await["limit"], "500", "{path}");
        }
    }
}

#[tokio::test]
async fn orders_are_filtered_by_oco_group() {
    let (server, base_url) = start_mock_server().await;
    let first = alpaca_order_json(&json!({"id": "first"}));
    mount_json(&server, "POST", "/v2/orders", 200, first.clone()).await;
    let orders = json!([first, alpaca_order_json(&json!({"id": "ungrouped"}))]);
    mount_json(&server, "GET", "/v2/orders", 200, orders).await;
    let adapter = Arc::new(test_adapter(&base_url));
    let gateway = spawn_test_gateway_with_adapter(Arc::clone(&adapter)).await;

    let mut request = OrderRequest::limit("AAPL", Side::Buy, dec!(10), dec!(150));
    request.oco_group_id = Some("pair".to_string());
    adapter.submit_order(&request).await.unwrap();

    for route in ["/orders", "/orders/history"] {
        let path = format!("{route}?oco_group_id=pair");
        assert_eq!(ids(&gateway, &path).await, ["first"], "{path}");
    }
}

/// A retrying strategy looks up its order by its own ID, and must not conclude
/// from a fill that the order was never placed. Open orders are asked for on their
/// own, or enough newer ones that ended would push an open one off the page.
#[tokio::test]
async fn alpaca_is_asked_for_every_state_the_filters_can_match() {
    let (server, base_url) = start_mock_server().await;
    for (status, id) in [("open", "resting"), ("closed", "ended")] {
        let state = if status == "open" { "new" } else { "filled" };
        let order = json!({"id": id, "client_order_id": "mine", "status": state});
        Mock::given(path("/v2/orders"))
            .and(query_param("status", status))
            .respond_with(ResponseTemplate::new(200).set_body_json([alpaca_order_json(&order)]))
            .mount(&server)
            .await;
    }
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    for (query, expected) in [
        ("side=BUY", &["resting"][..]),
        ("status=OPEN", &["resting"]),
        ("status=FILLED,CANCELLED", &["ended"]),
        ("status=OPEN,FILLED", &["resting", "ended"]),
        ("client_order_id=mine", &["resting", "ended"]),
        ("client_order_id=mine&status=OPEN", &["resting"]),
    ] {
        let path = format!("/orders?{query}");
        assert_eq!(ids(&gateway, &path).await, expected, "{query}");
    }
}

/// The two lists are read one after the other, so an order can be on both.
#[tokio::test]
async fn an_order_that_ends_between_the_two_lists_is_returned_once() {
    let (server, base_url) = start_mock_server().await;
    for (status, state) in [("open", "new"), ("closed", "filled")] {
        let order = json!({"client_order_id": "mine", "status": state});
        Mock::given(path("/v2/orders"))
            .and(query_param("status", status))
            .respond_with(ResponseTemplate::new(200).set_body_json([alpaca_order_json(&order)]))
            .mount(&server)
            .await;
    }
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    let url = format!("{}/orders?client_order_id=mine", gateway.base_url());
    let listed: Vec<Value> = reqwest::get(url).await.unwrap().json().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["status"], "FILLED");
}

/// An unescaped `+00:00` reaches Alpaca as a space, which is not a time.
#[tokio::test]
async fn a_time_limit_reaches_alpaca_readable() {
    let (server, base_url) = start_mock_server().await;
    mount_json(&server, "GET", "/v2/orders", 200, json!([])).await;
    let activities = "/v2/account/activities/FILL";
    mount_json(&server, "GET", activities, 200, json!([])).await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    for route in ["/orders", "/orders/history", "/trades"] {
        ids(&gateway, &format!("{route}?until=2024-01-02T00:00:00Z")).await;
        let until = &last_query(&server).await["until"];
        assert_eq!(until, "2024-01-02T00:00:00Z", "{route}");
    }
}

#[tokio::test]
async fn crypto_trades_are_found_by_the_symbol_without_a_slash() {
    let (server, base_url) = start_mock_server().await;
    let activities = "/v2/account/activities/FILL";
    let trades = json!([
        alpaca_activity_json("BTC/USD"),
        alpaca_activity_json("AAPL")
    ]);
    mount_json(&server, "GET", activities, 200, trades).await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    assert_eq!(ids(&gateway, "/trades?symbol=BTCUSD").await.len(), 1);
    assert_eq!(ids(&gateway, "/trades?symbol=BTC/USD").await.len(), 1);
}
