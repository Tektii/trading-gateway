//! The order list filters against an engine that applies only some of them.

mod helpers;

use std::sync::Arc;

use helpers::{engine_order_handle_json, engine_order_json, test_adapter};
use rust_decimal_macros::dec;
use serde_json::json;
use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::models::{Order, OrderRequest, Side};
use tektii_gateway_test_support::harness::{TestGateway, spawn_test_gateway_with_adapter};
use tektii_gateway_test_support::models::test_order;
use tektii_gateway_test_support::wiremock_helpers::{mount_json, start_mock_server};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const STARTED_AT: u64 = 1_704_067_200_000;

/// An engine holding 150 orders, the oldest listed first. Only `order-120` is a sell.
async fn engine_with_150_orders(server: &MockServer) {
    let list = |request: &Request| {
        let mut query = request.url.query_pairs();
        let limit = query.find(|(key, _)| key == "limit");
        let limit = limit.map_or(100, |(_, value)| value.parse().unwrap());
        let orders: Vec<_> = (0..150)
            .take(limit)
            .map(|n| {
                engine_order_json(&json!({
                    "id": format!("order-{n}"),
                    "client_order_id": format!("client-{n}"),
                    "side": if n == 120 { "sell" } else { "buy" },
                    "created_at": STARTED_AT + n * 1000,
                }))
            })
            .collect();
        ResponseTemplate::new(200).set_body_json(json!({ "orders": orders }))
    };
    Mock::given(method("GET"))
        .and(path("/api/v1/orders"))
        .respond_with(list)
        .mount(server)
        .await;
}

async fn order_ids(gateway: &TestGateway, path: &str) -> Vec<String> {
    let url = format!("{}{path}", gateway.base_url());
    let orders: Vec<Order> = reqwest::get(url).await.unwrap().json().await.unwrap();
    orders.into_iter().map(|order| order.id).collect()
}

#[tokio::test]
async fn an_order_past_the_first_hundred_is_found() {
    let (server, base_url) = start_mock_server().await;
    engine_with_150_orders(&server).await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    for route in ["/orders", "/orders/history"] {
        for query in [
            "side=SELL",
            "side=SELL&limit=1",
            "client_order_id=client-120",
            "since=2024-01-01T00:02:00Z&until=2024-01-01T00:02:01Z",
        ] {
            let path = format!("{route}?{query}");
            assert_eq!(order_ids(&gateway, &path).await, ["order-120"], "{path}");
        }
        let newest = order_ids(&gateway, &format!("{route}?limit=2")).await;
        assert_eq!(newest, ["order-149", "order-148"], "{route}");
    }
}

/// The gateway stops tracking an order once it ends, but history lists little else.
#[tokio::test]
async fn an_ended_order_is_still_found_by_its_oco_group() {
    let (server, base_url) = start_mock_server().await;
    let handle = engine_order_handle_json(&json!({"id": "order-1"}));
    mount_json(&server, "POST", "/api/v1/orders", 200, handle).await;
    let orders = [
        engine_order_json(&json!({"id": "order-1", "status": "filled"})),
        engine_order_json(&json!({"id": "order-2", "status": "filled"})),
    ];
    let orders = json!({ "orders": orders });
    mount_json(&server, "GET", "/api/v1/orders", 200, orders).await;
    let adapter = Arc::new(test_adapter(&base_url));
    let gateway = spawn_test_gateway_with_adapter(Arc::clone(&adapter)).await;

    // What the event router records: the order opens, then fills.
    let tracked = adapter.state_manager();
    tracked.upsert_order(&Order {
        id: "order-1".to_string(),
        ..test_order()
    });
    let mut request = OrderRequest::limit("AAPL", Side::Buy, dec!(10), dec!(150));
    request.oco_group_id = Some("pair".to_string());
    adapter.submit_order(&request).await.unwrap();
    assert!(tracked.remove_order("order-1"));

    for route in ["/orders", "/orders/history"] {
        let path = format!("{route}?oco_group_id=pair");
        assert_eq!(order_ids(&gateway, &path).await, ["order-1"], "{path}");
    }
}

/// The engine lists open orders first, and orders of one moment newest first by a
/// sequence it does not report. Neither may be lost, or a limit would drop a live stop.
#[tokio::test]
async fn the_engines_own_order_is_kept() {
    let (server, base_url) = start_mock_server().await;
    let listed = [
        ("old-stop", "open", 0),
        ("z", "filled", 60_000),
        ("a", "filled", 60_000),
        ("m", "filled", 60_000),
    ];
    let orders = listed.map(|(id, status, after)| {
        engine_order_json(&json!({"id": id, "status": status, "created_at": STARTED_AT + after}))
    });
    let orders = json!({ "orders": orders });
    mount_json(&server, "GET", "/api/v1/orders", 200, orders).await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    for route in ["/orders", "/orders/history"] {
        let all = order_ids(&gateway, route).await;
        assert_eq!(all, ["old-stop", "z", "a", "m"], "{route}");
        let first = order_ids(&gateway, &format!("{route}?limit=2")).await;
        assert_eq!(first, ["old-stop", "z"], "{route}");
    }
}
