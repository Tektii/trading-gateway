//! What the gateway asks OANDA for so that it can apply the list filters itself.

mod helpers;

use std::collections::HashMap;
use std::sync::Arc;

use helpers::{oanda_order_json, oanda_trade_json, test_adapter};
use serde_json::{Value, json};
use tektii_gateway_test_support::harness::{TestGateway, spawn_test_gateway_with_adapter};
use tektii_gateway_test_support::wiremock_helpers::{mount_json, start_mock_server};
use wiremock::MockServer;

const ORDERS: &str = "/v3/accounts/test-account-123/orders";
const TRADES: &str = "/v3/accounts/test-account-123/trades";

async fn get(gateway: &TestGateway, path: &str) -> (u16, Value) {
    let url = format!("{}{path}", gateway.base_url());
    let response = reqwest::get(url).await.unwrap();
    (response.status().as_u16(), response.json().await.unwrap())
}

async fn ids(gateway: &TestGateway, path: &str) -> Vec<String> {
    let (status, body) = get(gateway, path).await;
    assert_eq!(status, 200, "{path}: {body}");
    let listed = body.as_array().unwrap().iter();
    let id = |item: &Value| item["id"].as_str().unwrap().to_string();
    listed.map(id).collect()
}

async fn last_query(server: &MockServer) -> HashMap<String, String> {
    let requests = server.received_requests().await.unwrap();
    let query = requests.last().unwrap().url.query_pairs();
    query.into_owned().collect()
}

#[tokio::test]
async fn orders_are_filtered_after_asking_for_the_largest_page() {
    let (server, base_url) = start_mock_server().await;
    let orders = json!({"orders": [
        oanda_order_json(&json!({"id": "2"})),
        oanda_order_json(&json!({
            "id": "1",
            "units": "-10000",
            "state": "FILLED",
            "clientExtensions": {"id": "mine"},
            "createTime": "2024-01-14T10:30:00.000000000Z",
        })),
    ]});
    mount_json(&server, "GET", ORDERS, 200, orders).await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    for route in ["/orders", "/orders/history"] {
        for query in [
            "side=SELL&limit=1",
            "status=FILLED",
            "client_order_id=mine",
            "until=2024-01-15T00:00:00Z",
        ] {
            let path = format!("{route}?{query}");
            assert_eq!(ids(&gateway, &path).await, ["1"], "{path}");
            assert_eq!(last_query(&server).await["count"], "500", "{path}");
        }
    }
}

/// A retrying strategy looks up its order by its own ID, and must not conclude
/// from a fill that the order was never placed.
#[tokio::test]
async fn ended_orders_are_asked_for_when_the_filters_can_match_one() {
    let (server, base_url) = start_mock_server().await;
    mount_json(&server, "GET", ORDERS, 200, json!({"orders": []})).await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    for (query, state) in [
        ("side=BUY", None),
        ("status=OPEN", None),
        ("status=OPEN,FILLED", Some("ALL")),
        ("client_order_id=mine", Some("ALL")),
    ] {
        ids(&gateway, &format!("/orders?{query}")).await;
        let sent = last_query(&server).await;
        assert_eq!(sent.get("state").map(String::as_str), state, "{query}");
    }
}

/// The listing can hold types the gateway does not know.
#[tokio::test]
async fn an_unknown_order_does_not_hide_the_one_looked_up() {
    let (server, base_url) = start_mock_server().await;
    let orders = json!({"orders": [
        oanda_order_json(&json!({"id": "2", "type": "FIXED_PRICE"})),
        oanda_order_json(&json!({"id": "1", "clientExtensions": {"id": "mine"}})),
    ]});
    mount_json(&server, "GET", ORDERS, 200, orders).await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    assert_eq!(ids(&gateway, "/orders?client_order_id=mine").await, ["1"]);
}

/// Oanda filters by instrument itself, and names none on a trade's own exits.
#[tokio::test]
async fn a_symbol_filter_keeps_the_exits_attached_to_a_trade() {
    let (server, base_url) = start_mock_server().await;
    let mut stop = oanda_order_json(&json!({"id": "9", "type": "STOP_LOSS"}));
    let fields = stop.as_object_mut().unwrap();
    fields.remove("instrument");
    fields.remove("units");
    mount_json(&server, "GET", ORDERS, 200, json!({"orders": [stop]})).await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    assert_eq!(ids(&gateway, "/orders?symbol=EUR_USD").await, ["9"]);
}

#[tokio::test]
async fn trades_are_filtered_by_time_after_asking_for_the_largest_page() {
    let (server, base_url) = start_mock_server().await;
    let trades = json!({"trades": [oanda_trade_json("EUR_USD", "10000")]});
    mount_json(&server, "GET", TRADES, 200, trades).await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    let since = "/trades?symbol=EUR_USD&since=2024-01-16T00:00:00Z";
    assert!(ids(&gateway, since).await.is_empty());
    let sent = last_query(&server).await;
    assert_eq!(sent["count"], "500");
    assert_eq!(sent["instrument"], "EUR_USD");
}

/// Oanda reports neither, so an empty list would wrongly mean "none matched".
#[tokio::test]
async fn filters_on_what_oanda_does_not_report_are_refused() {
    let (_server, base_url) = start_mock_server().await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    for (path, field) in [
        ("/orders?oco_group_id=pair", "oco_group_id"),
        ("/orders/history?oco_group_id=pair", "oco_group_id"),
        ("/trades?order_id=1", "order_id"),
    ] {
        let (status, body) = get(&gateway, path).await;
        assert_eq!(status, 400, "{path}: {body}");
        assert!(body.to_string().contains(field), "{path}: {body}");
    }
}
