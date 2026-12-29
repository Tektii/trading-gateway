//! The list filters on Saxo, which lists only what is open and names no OCO group.

mod helpers;

use std::sync::Arc;

use helpers::{saxo_closed_position_json, saxo_order_json, test_adapter};
use serde_json::{Value, json};
use tektii_gateway_test_support::harness::{TestGateway, spawn_test_gateway_with_adapter};
use tektii_gateway_test_support::wiremock_helpers::{mount_json, start_mock_server};

async fn get(gateway: &TestGateway, path: &str) -> (u16, Value) {
    let url = format!("{}{path}", gateway.base_url());
    let response = reqwest::get(url).await.unwrap();
    (response.status().as_u16(), response.json().await.unwrap())
}

#[tokio::test]
async fn orders_are_filtered_by_time_and_limit() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;
    let orders = json!({"Data": [
        saxo_order_json(&json!({"OrderId": "old", "OrderTime": "2024-01-01T00:00:00Z"})),
        saxo_order_json(&json!({"OrderId": "new", "OrderTime": "2024-01-03T00:00:00Z"})),
    ]});
    mount_json(&server, "GET", "/port/v1/orders/me", 200, orders).await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(adapter)).await;

    for route in ["/orders", "/orders/history"] {
        for (query, expected) in [
            ("since=2024-01-02T00:00:00Z", "new"),
            ("until=2024-01-02T00:00:00Z", "old"),
            ("limit=1", "new"),
        ] {
            let (_, body) = get(&gateway, &format!("{route}?{query}")).await;
            let listed = body.as_array().unwrap();
            assert_eq!(listed.len(), 1, "{route}?{query}: {body}");
            assert_eq!(listed[0]["id"], expected, "{route}?{query}");
        }
    }
}

/// Saxo reports neither, so an empty list would wrongly mean "none matched".
#[tokio::test]
async fn filters_on_what_saxo_does_not_report_are_refused() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;
    let orders = json!({"Data": [saxo_order_json(&json!({}))]});
    mount_json(&server, "GET", "/port/v1/orders/me", 200, orders).await;
    let trades = json!({"Data": [saxo_closed_position_json(&json!({}))]});
    mount_json(&server, "GET", "/port/v1/closedpositions", 200, trades).await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(adapter)).await;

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
