//! Modifying one order of an OCO pair.
//!
//! Alpaca puts the change on a new order with a new id. That order takes the place of
//! the original in the pair, so that a fill of either side still cancels the other.

mod helpers;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use helpers::{alpaca_order_json, test_adapter};
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tektii_gateway_alpaca::AlpacaAdapter;
use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::models::{ModifyOrderRequest, Order, OrderRequest, OrderStatus};
use tektii_gateway_core::websocket::messages::OrderEventType;
use tektii_gateway_test_support::models::{test_order, test_order_request};
use tektii_gateway_test_support::wiremock_helpers::{mount_json, start_mock_server};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const ORIGINAL: &str = "11111111-1111-1111-1111-111111111111";
const PARTNER: &str = "22222222-2222-2222-2222-222222222222";
const REPLACEMENT: &str = "33333333-3333-3333-3333-333333333333";

/// The pair `ORIGINAL` and `PARTNER`, submitted through the adapter.
async fn submit_pair() -> (MockServer, Arc<AlpacaAdapter>) {
    let (server, base_url) = start_mock_server().await;
    let adapter = Arc::new(test_adapter(&base_url));
    let as_trait = Arc::clone(&adapter) as Arc<dyn TradingAdapter>;
    assert!(adapter.event_router().set_adapter(as_trait).is_ok());

    for id in [ORIGINAL, PARTNER] {
        Mock::given(method("POST"))
            .and(path("/v2/orders"))
            .and(body_partial_json(json!({ "client_order_id": id })))
            .respond_with(order_json(&json!({ "id": id })))
            .mount(&server)
            .await;
        let request = OrderRequest {
            client_order_id: Some(id.to_string()),
            oco_group_id: Some("pair".to_string()),
            ..test_order_request()
        };
        assert_eq!(adapter.submit_order(&request).await.unwrap().id, id);
        send(&adapter, OrderEventType::OrderCreated, id).await;
    }
    (server, adapter)
}

fn order_json(overrides: &Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(alpaca_order_json(overrides))
}

/// Answer the modify with `response`. Looked up, the original reads as replaced and the
/// replacement has `status`.
async fn mount_modify(server: &MockServer, response: ResponseTemplate, status: &str) {
    let requested = Arc::new(Mutex::new(Value::Null));
    let sent = Arc::clone(&requested);
    Mock::given(method("PATCH"))
        .and(path(format!("/v2/orders/{ORIGINAL}")))
        .respond_with(move |request: &Request| {
            let body: Value = request.body_json().unwrap();
            *sent.lock().unwrap() = body["client_order_id"].clone();
            response.clone()
        })
        .mount(server)
        .await;
    let replaced = json!({ "id": ORIGINAL, "status": "replaced", "replaced_by": REPLACEMENT });
    let by_id = format!("/v2/orders/{ORIGINAL}");
    mount_json(server, "GET", &by_id, 200, alpaca_order_json(&replaced)).await;

    let status = status.to_string();
    Mock::given(method("GET"))
        .and(path(format!("/v2/orders/{REPLACEMENT}")))
        .respond_with(move |_: &Request| {
            order_json(&json!({
                "id": REPLACEMENT,
                "client_order_id": *requested.lock().unwrap(),
                "status": status,
            }))
        })
        .mount(server)
        .await;
}

fn accepted() -> ResponseTemplate {
    order_json(&json!({ "id": REPLACEMENT }))
}

async fn modify(adapter: &AlpacaAdapter) -> Order {
    let request = ModifyOrderRequest {
        limit_price: Some(dec!(160)),
        ..Default::default()
    };
    let result = adapter.modify_order(ORIGINAL, &request).await.unwrap();
    assert_eq!(result.order.id, REPLACEMENT);
    result.order
}

/// Send an event of Alpaca's stream, which names no OCO group.
async fn send(adapter: &AlpacaAdapter, event: OrderEventType, id: &str) {
    let mut order = test_order();
    order.id = id.to_string();
    match event {
        OrderEventType::OrderFilled => {
            order.status = OrderStatus::Filled;
            order.filled_quantity = order.quantity;
        }
        OrderEventType::OrderRejected => order.status = OrderStatus::Rejected,
        // How a `replaced` event reads.
        OrderEventType::OrderModified => order.status = OrderStatus::Pending,
        _ => {}
    }
    adapter
        .event_router()
        .handle_order_event(event, &order, None)
        .await;
}

/// The orders the gateway asked Alpaca to cancel, in order.
async fn cancelled(server: &MockServer) -> Vec<String> {
    let requests = server.received_requests().await.unwrap();
    requests
        .iter()
        .filter(|request| request.method.as_str() == "DELETE")
        .map(|request| request.url.path().replace("/v2/orders/", ""))
        .collect()
}

/// Also when the replacement had to be looked up, as Alpaca's answer was lost.
#[tokio::test]
async fn a_fill_of_the_other_order_cancels_the_replacement() {
    for answer in [accepted(), ResponseTemplate::new(504)] {
        let (server, adapter) = submit_pair().await;
        mount_modify(&server, answer, "new").await;

        let replacement = modify(&adapter).await;
        send(&adapter, OrderEventType::OrderModified, ORIGINAL).await;
        send(&adapter, OrderEventType::OrderCreated, REPLACEMENT).await;
        send(&adapter, OrderEventType::OrderFilled, PARTNER).await;

        assert_eq!(replacement.oco_group_id.as_deref(), Some("pair"));
        assert_eq!(cancelled(&server).await, [REPLACEMENT]);
    }
}

/// Its fill event came while the gateway did not yet know which pair it is in, and can
/// come again.
#[tokio::test]
async fn a_replacement_that_filled_before_the_modify_returned_cancels_the_other_order() {
    for answer in [accepted(), ResponseTemplate::new(504)] {
        let (server, adapter) = submit_pair().await;
        mount_modify(&server, answer, "filled").await;

        send(&adapter, OrderEventType::OrderFilled, REPLACEMENT).await;
        modify(&adapter).await;
        send(&adapter, OrderEventType::OrderFilled, REPLACEMENT).await;

        assert_eq!(cancelled(&server).await, [PARTNER]);
    }
}

#[tokio::test]
async fn a_fill_of_the_other_order_during_the_modify_cancels_the_replacement() {
    let (server, adapter) = submit_pair().await;
    let slow = accepted().set_delay(Duration::from_millis(300));
    mount_modify(&server, slow, "new").await;

    let fill = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        send(&adapter, OrderEventType::OrderFilled, PARTNER).await;
    };
    tokio::join!(modify(&adapter), fill);

    assert_eq!(cancelled(&server).await, [ORIGINAL, REPLACEMENT]);
}

/// Alpaca can accept a modify and still fill the original first. It then rejects the
/// replacement.
#[tokio::test]
async fn an_original_that_filled_after_all_cancels_the_other_order() {
    let (server, adapter) = submit_pair().await;
    mount_modify(&server, accepted(), "new").await;

    modify(&adapter).await;
    send(&adapter, OrderEventType::OrderFilled, ORIGINAL).await;
    send(&adapter, OrderEventType::OrderRejected, REPLACEMENT).await;

    let mut cancelled = cancelled(&server).await;
    cancelled.sort();
    assert_eq!(cancelled, [PARTNER, REPLACEMENT]);
}

/// Whether the rejection comes after the modify returned or before.
#[tokio::test]
async fn a_rejected_replacement_leaves_the_original_in_the_pair() {
    for early in [false, true] {
        let (server, adapter) = submit_pair().await;
        let status = if early { "rejected" } else { "new" };
        mount_modify(&server, accepted(), status).await;

        if early {
            send(&adapter, OrderEventType::OrderRejected, REPLACEMENT).await;
        }
        modify(&adapter).await;
        if !early {
            send(&adapter, OrderEventType::OrderRejected, REPLACEMENT).await;
        }
        assert_eq!(cancelled(&server).await, [""; 0], "early: {early}");

        send(&adapter, OrderEventType::OrderFilled, PARTNER).await;
        assert_eq!(cancelled(&server).await, [ORIGINAL], "early: {early}");
    }
}
