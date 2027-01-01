//! Submitting and modifying the orders of an OCO pair.
//!
//! Alpaca puts a modify on a new order with a new id. That order takes the place of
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
use tektii_gateway_core::websocket::messages::{OrderEventType, WsErrorCode, WsMessage};
use tektii_gateway_test_support::models::{test_order, test_order_request};
use tektii_gateway_test_support::wiremock_helpers::{mount_json, start_mock_server};
use tokio::sync::broadcast;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const ORIGINAL: &str = "11111111-1111-1111-1111-111111111111";
const PARTNER: &str = "22222222-2222-2222-2222-222222222222";
const REPLACEMENT: &str = "33333333-3333-3333-3333-333333333333";

async fn start() -> (MockServer, Arc<AlpacaAdapter>) {
    let (server, base_url) = start_mock_server().await;
    let adapter = Arc::new(test_adapter(&base_url));
    let as_trait = Arc::clone(&adapter) as Arc<dyn TradingAdapter>;
    assert!(adapter.event_router().set_adapter(as_trait).is_ok());
    (server, adapter)
}

/// Submit the pair `ORIGINAL` and `PARTNER` through the adapter.
async fn submit_pair(server: &MockServer, adapter: &AlpacaAdapter) {
    for id in [ORIGINAL, PARTNER] {
        submit(server, adapter, id, Duration::ZERO).await;
        send(adapter, OrderEventType::OrderCreated, id).await;
    }
}

/// Submit an order of the pair, which Alpaca answers after `delay`.
async fn submit(server: &MockServer, adapter: &AlpacaAdapter, id: &str, delay: Duration) {
    Mock::given(method("POST"))
        .and(path("/v2/orders"))
        .and(body_partial_json(json!({ "client_order_id": id })))
        .respond_with(order_json(&json!({ "id": id })).set_delay(delay))
        .mount(server)
        .await;
    let request = OrderRequest {
        client_order_id: Some(id.to_string()),
        oco_group_id: Some("pair".to_string()),
        ..test_order_request()
    };
    assert_eq!(adapter.submit_order(&request).await.unwrap().id, id);
}

async fn start_with_pair() -> (MockServer, Arc<AlpacaAdapter>) {
    let (server, adapter) = start().await;
    submit_pair(&server, &adapter).await;
    (server, adapter)
}

fn order_json(overrides: &Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(alpaca_order_json(overrides))
}

/// Answer the modify with `response`, and lookups of the two orders with these statuses.
async fn mount_modify(
    server: &MockServer,
    response: ResponseTemplate,
    original_status: &str,
    replacement_status: &str,
) {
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
    let original = json!({
        "id": ORIGINAL, "status": original_status, "replaced_by": REPLACEMENT
    });
    let by_id = format!("/v2/orders/{ORIGINAL}");
    mount_json(server, "GET", &by_id, 200, alpaca_order_json(&original)).await;

    let status = replacement_status.to_string();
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

/// The same, for when the gateway sends them in no fixed order.
async fn cancelled_sorted(server: &MockServer) -> Vec<String> {
    let mut cancelled = cancelled(server).await;
    cancelled.sort();
    cancelled
}

fn double_exit_alerts(messages: &mut broadcast::Receiver<WsMessage>) -> usize {
    let mut alerts = 0;
    while let Ok(message) = messages.try_recv() {
        if let WsMessage::Error { code, .. } = message {
            assert_eq!(code, WsErrorCode::OcoDoubleExit);
            alerts += 1;
        }
    }
    alerts
}

/// Its event comes while the gateway does not yet know which pair it is in, and can
/// come again.
#[tokio::test]
async fn an_order_that_ended_before_its_submit_returned_cancels_the_other_order() {
    for (event, status) in [
        (OrderEventType::OrderFilled, "filled"),
        (OrderEventType::OrderRejected, "rejected"),
    ] {
        let (server, adapter) = start().await;
        submit(&server, &adapter, ORIGINAL, Duration::ZERO).await;
        let ended = alpaca_order_json(&json!({ "id": PARTNER, "status": status }));
        let by_id = format!("/v2/orders/{PARTNER}");
        mount_json(&server, "GET", &by_id, 200, ended).await;

        let early_event = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            send(&adapter, event, PARTNER).await;
        };
        tokio::join!(
            submit(&server, &adapter, PARTNER, Duration::from_millis(300)),
            early_event
        );
        assert_eq!(cancelled(&server).await, [ORIGINAL], "{status}");

        send(&adapter, event, PARTNER).await;
        assert_eq!(cancelled(&server).await, [ORIGINAL], "{status}");
    }
}

/// The fill finds no order to cancel, as the other one has yet to join the pair. Its
/// cancel can come too late, and it can also have filled by the time it joins.
#[tokio::test]
async fn an_order_whose_partner_filled_during_its_submit_is_cancelled() {
    for both_during_submit in [false, true] {
        let (server, adapter) = start().await;
        submit(&server, &adapter, ORIGINAL, Duration::ZERO).await;
        let status = if both_during_submit { "filled" } else { "new" };
        let current = alpaca_order_json(&json!({ "id": PARTNER, "status": status }));
        let by_id = format!("/v2/orders/{PARTNER}");
        mount_json(&server, "GET", &by_id, 200, current).await;
        let mut messages = adapter.event_router().broadcaster().subscribe();

        let early_fills = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            send(&adapter, OrderEventType::OrderFilled, ORIGINAL).await;
            if both_during_submit {
                send(&adapter, OrderEventType::OrderFilled, PARTNER).await;
            }
        };
        tokio::join!(
            submit(&server, &adapter, PARTNER, Duration::from_millis(300)),
            early_fills
        );
        let expected: &[&str] = if both_during_submit { &[] } else { &[PARTNER] };
        assert_eq!(cancelled(&server).await, expected);

        send(&adapter, OrderEventType::OrderFilled, PARTNER).await;
        assert_eq!(
            double_exit_alerts(&mut messages),
            1,
            "both during submit: {both_during_submit}"
        );
    }
}

/// Also when the replacement had to be looked up, as Alpaca's answer was lost.
#[tokio::test]
async fn a_fill_of_the_other_order_cancels_the_replacement() {
    for answer in [accepted(), ResponseTemplate::new(504)] {
        let (server, adapter) = start_with_pair().await;
        mount_modify(&server, answer, "replaced", "new").await;

        let replacement = modify(&adapter).await;
        send(&adapter, OrderEventType::OrderModified, ORIGINAL).await;
        send(&adapter, OrderEventType::OrderCreated, REPLACEMENT).await;
        send(&adapter, OrderEventType::OrderFilled, PARTNER).await;

        assert_eq!(replacement.oco_group_id.as_deref(), Some("pair"));
        assert_eq!(cancelled(&server).await, [REPLACEMENT]);
    }
}

/// Alpaca can still refuse the replace, which its stream may report only as a change of
/// the original.
#[tokio::test]
async fn an_original_not_known_to_be_replaced_is_cancelled_too() {
    let (server, adapter) = start_with_pair().await;
    mount_modify(&server, accepted(), "pending_replace", "new").await;

    modify(&adapter).await;
    send(&adapter, OrderEventType::OrderModified, ORIGINAL).await;
    send(&adapter, OrderEventType::OrderFilled, PARTNER).await;

    assert_eq!(cancelled_sorted(&server).await, [ORIGINAL, REPLACEMENT]);
}

/// Its fill event came while the gateway did not yet know which pair it is in, and can
/// come again.
#[tokio::test]
async fn a_replacement_that_filled_before_the_modify_returned_cancels_the_other_order() {
    for answer in [accepted(), ResponseTemplate::new(504)] {
        let (server, adapter) = start_with_pair().await;
        mount_modify(&server, answer, "replaced", "filled").await;

        send(&adapter, OrderEventType::OrderFilled, REPLACEMENT).await;
        modify(&adapter).await;
        send(&adapter, OrderEventType::OrderFilled, REPLACEMENT).await;

        assert_eq!(cancelled(&server).await, [PARTNER]);
    }
}

/// Whether the fill comes while the modify is under way, or the modify while the fill is
/// being handled.
#[tokio::test]
async fn a_fill_of_the_other_order_around_the_modify_cancels_the_replacement() {
    for (fill_after, modify_after) in [(50, 0), (0, 50)] {
        let (server, adapter) = start_with_pair().await;
        let slow = Duration::from_millis(300);
        let answer = accepted().set_delay(slow);
        mount_modify(&server, answer, "replaced", "new").await;
        let refused = ResponseTemplate::new(422).set_delay(slow);
        Mock::given(method("DELETE"))
            .respond_with(refused.set_body_json(json!({ "message": "pending replace" })))
            .mount(&server)
            .await;

        let fill = async {
            tokio::time::sleep(Duration::from_millis(fill_after)).await;
            send(&adapter, OrderEventType::OrderFilled, PARTNER).await;
        };
        let modify = async {
            tokio::time::sleep(Duration::from_millis(modify_after)).await;
            modify(&adapter).await;
        };
        tokio::join!(fill, modify);

        assert_eq!(
            cancelled(&server).await,
            [ORIGINAL, REPLACEMENT],
            "fill after {fill_after} ms"
        );
    }
}

/// A strategy can use a group id again, and the fill of an earlier pair can still be on
/// record.
#[tokio::test]
async fn a_fill_of_an_earlier_pair_does_not_cancel_the_replacement() {
    let (server, adapter) = start().await;
    let state = adapter.state_manager();
    state.add_to_oco_group("earlier", "pair");
    send(&adapter, OrderEventType::OrderFilled, "earlier").await;
    submit_pair(&server, &adapter).await;
    mount_modify(&server, accepted(), "replaced", "new").await;

    modify(&adapter).await;

    assert_eq!(cancelled(&server).await, [""; 0]);
}

/// Alpaca can accept a modify and still fill the original first. It then rejects the
/// replacement.
#[tokio::test]
async fn an_original_that_filled_after_all_cancels_the_other_order() {
    let (server, adapter) = start_with_pair().await;
    mount_modify(&server, accepted(), "pending_replace", "new").await;

    modify(&adapter).await;
    send(&adapter, OrderEventType::OrderFilled, ORIGINAL).await;
    send(&adapter, OrderEventType::OrderRejected, REPLACEMENT).await;

    assert_eq!(cancelled_sorted(&server).await, [PARTNER, REPLACEMENT]);
}

/// Whether the rejection comes after the modify returned or before.
#[tokio::test]
async fn a_rejected_replacement_leaves_the_original_in_the_pair() {
    for early in [false, true] {
        let (server, adapter) = start_with_pair().await;
        let status = if early { "rejected" } else { "new" };
        mount_modify(&server, accepted(), "new", status).await;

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

/// Alpaca refuses to cancel an order that waits to be replaced, so the cancel that the
/// fill sent for the original may have failed.
#[tokio::test]
async fn a_replacement_rejected_after_the_other_order_filled_cancels_the_original() {
    for early in [false, true] {
        let (server, adapter) = start_with_pair().await;
        let status = if early { "rejected" } else { "new" };
        mount_modify(&server, accepted(), "new", status).await;

        if early {
            send(&adapter, OrderEventType::OrderFilled, PARTNER).await;
            modify(&adapter).await;
            assert_eq!(cancelled(&server).await, [ORIGINAL, ORIGINAL]);
        } else {
            modify(&adapter).await;
            send(&adapter, OrderEventType::OrderFilled, PARTNER).await;
            send(&adapter, OrderEventType::OrderRejected, REPLACEMENT).await;
            let cancelled = cancelled(&server).await;
            assert_eq!(cancelled.len(), 3, "{cancelled:?}");
            assert_eq!(cancelled[2], ORIGINAL);
        }
    }
}

#[tokio::test]
async fn an_original_that_fills_after_the_other_order_is_a_double_exit() {
    let (server, adapter) = start_with_pair().await;
    mount_modify(&server, accepted(), "pending_replace", "new").await;
    let mut messages = adapter.event_router().broadcaster().subscribe();

    modify(&adapter).await;
    send(&adapter, OrderEventType::OrderFilled, PARTNER).await;
    send(&adapter, OrderEventType::OrderRejected, REPLACEMENT).await;
    send(&adapter, OrderEventType::OrderFilled, ORIGINAL).await;

    assert_eq!(double_exit_alerts(&mut messages), 1);
}

/// The replacement was not yet in the pair at the first fill, but its original was.
#[tokio::test]
async fn a_replacement_that_joined_after_the_other_order_filled_can_double_exit() {
    let (server, adapter) = start_with_pair().await;
    mount_modify(&server, accepted(), "replaced", "new").await;
    let mut messages = adapter.event_router().broadcaster().subscribe();

    send(&adapter, OrderEventType::OrderFilled, PARTNER).await;
    modify(&adapter).await;
    send(&adapter, OrderEventType::OrderFilled, REPLACEMENT).await;

    assert_eq!(double_exit_alerts(&mut messages), 1);
}
