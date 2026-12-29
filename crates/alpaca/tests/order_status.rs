//! What the gateway makes of each status Alpaca can report for an order.
//!
//! An order that can still fill must never read as ended: its waiting exits would
//! be released, and a later fill would have no stop-loss.

mod helpers;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use helpers::{alpaca_order_json, test_adapter};
use rust_decimal_macros::dec;
use serde_json::json;
use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::limit_close::{cancel_orphans, new_client_order_id};
use tektii_gateway_core::models::{OrderQueryParams, OrderStatus};
use tektii_gateway_core::websocket::messages::{OrderEventType, WsMessage};
use tektii_gateway_test_support::models::{test_order, test_order_request};
use tektii_gateway_test_support::wiremock_helpers::{mount_json, start_mock_server};
use wiremock::matchers::{method, path};
use wiremock::{Mock, Request, ResponseTemplate};

const ORDER_ID: &str = "11111111-1111-1111-1111-111111111111";

#[tokio::test]
async fn an_order_reads_as_ended_only_when_alpaca_says_it_has() {
    for (alpaca_status, expected) in [
        ("rejected", OrderStatus::Rejected),
        ("replaced", OrderStatus::Cancelled),
        ("pending_cancel", OrderStatus::PendingCancel),
        ("pending_replace", OrderStatus::Pending),
        ("held", OrderStatus::Pending),
        ("done_for_day", OrderStatus::Pending),
        ("a_status_added_later", OrderStatus::Pending),
    ] {
        let (server, base_url) = start_mock_server().await;
        let adapter = test_adapter(&base_url);
        let order = alpaca_order_json(&json!({"id": ORDER_ID, "status": alpaca_status}));
        let by_id = format!("/v2/orders/{ORDER_ID}");
        let closed = json!([{"symbol": "AAPL", "status": 200, "body": order}]);
        for (verb, path, status, body) in [
            ("GET", by_id.as_str(), 200, order.clone()),
            ("GET", "/v2/orders", 200, json!([order])),
            ("POST", "/v2/orders", 200, order.clone()),
            ("DELETE", "/v2/positions/AAPL", 200, order.clone()),
            ("DELETE", "/v2/positions", 207, closed),
        ] {
            mount_json(&server, verb, path, status, body).await;
        }

        let fetched = adapter.get_order(ORDER_ID).await.unwrap();
        assert_eq!(fetched.status, expected, "get, {alpaca_status}");

        let all = OrderQueryParams::default();
        let listed = adapter.get_orders(&all).await.unwrap();
        let listed: Vec<_> = listed.iter().map(|order| order.status).collect();
        assert_eq!(listed, [expected], "list, {alpaca_status}");

        let submitted = adapter.submit_order(&test_order_request()).await.unwrap();
        assert_eq!(submitted.status, expected, "submit, {alpaca_status}");

        for symbol in [Some("AAPL"), None] {
            let closed = adapter.close_all_positions(symbol).await.unwrap();
            assert_eq!(closed.len(), 1, "close, {alpaca_status}");
            assert_eq!(closed[0].status, expected, "close, {alpaca_status}");
        }
    }
}

/// Alpaca lists an order waiting to be cancelled among the open ones.
#[tokio::test]
async fn orders_waiting_to_be_cancelled_are_looked_for_among_the_open_ones() {
    let (server, base_url) = start_mock_server().await;
    mount_json(&server, "GET", "/v2/orders", 200, json!([])).await;

    let params = OrderQueryParams {
        status: Some(vec![OrderStatus::PendingCancel]),
        ..OrderQueryParams::default()
    };
    test_adapter(&base_url).get_orders(&params).await.unwrap();

    let sent = server.received_requests().await.unwrap();
    let query = sent[0].url.query().unwrap();
    assert!(query.contains("status=open"), "sent: {query}");
}

#[tokio::test]
async fn a_reconnect_keeps_the_waiting_exits_of_an_entry_that_can_still_fill() {
    for (alpaca_status, waiting) in [
        ("pending_cancel", 2),
        ("pending_replace", 2),
        ("held", 2),
        ("replaced", 0),
        ("canceled", 0),
    ] {
        let (server, base_url) = start_mock_server().await;
        let entry = alpaca_order_json(&json!({
            "id": ORDER_ID,
            "symbol": "BTC/USD",
            "status": alpaca_status,
        }));
        mount_json(
            &server,
            "GET",
            &format!("/v2/orders/{ORDER_ID}"),
            200,
            entry,
        )
        .await;
        mount_json(&server, "GET", "/v2/orders", 200, json!([])).await;
        mount_json(&server, "GET", "/v2/positions", 200, json!([])).await;

        let adapter = Arc::new(test_adapter(&base_url));
        let router = adapter.event_router();
        let as_trait = Arc::clone(&adapter) as Arc<dyn TradingAdapter>;
        assert!(router.set_adapter(as_trait).is_ok());
        let mut request = test_order_request();
        request.symbol = "BTC/USD".to_string();
        request.stop_loss = Some(dec!(40000));
        request.take_profit = Some(dec!(60000));
        let exits = adapter.exit_handler();
        exits.register(ORDER_ID, &request).expect("register exits");
        let mut open = test_order();
        open.id = ORDER_ID.to_string();
        open.status = OrderStatus::Open;
        router
            .handle_order_event(OrderEventType::OrderCreated, &open, None)
            .await;

        router.reconcile_after_reconnect().await;

        assert_eq!(
            exits.waiting_exits(ORDER_ID).len(),
            waiting,
            "{alpaca_status}"
        );
    }
}

/// The replacement is still working, so a strategy told that the order was cancelled
/// could place it a second time. What the order filled before that still counts.
#[tokio::test]
async fn a_reconnect_does_not_report_a_replaced_order_as_cancelled() {
    use OrderEventType::{OrderCancelled, OrderPartiallyFilled};
    for (alpaca_status, filled, expected) in [
        ("replaced", "0", vec![]),
        ("replaced", "4", vec![OrderPartiallyFilled]),
        ("canceled", "4", vec![OrderPartiallyFilled, OrderCancelled]),
    ] {
        let (server, base_url) = start_mock_server().await;
        let order = alpaca_order_json(&json!({
            "id": ORDER_ID,
            "status": alpaca_status,
            "filled_qty": filled,
        }));
        let by_id = format!("/v2/orders/{ORDER_ID}");
        mount_json(&server, "GET", &by_id, 200, order).await;
        mount_json(&server, "GET", "/v2/orders", 200, json!([])).await;
        mount_json(&server, "GET", "/v2/positions", 200, json!([])).await;
        let adapter = Arc::new(test_adapter(&base_url));
        let router = adapter.event_router();
        let as_trait = Arc::clone(&adapter) as Arc<dyn TradingAdapter>;
        assert!(router.set_adapter(as_trait).is_ok());
        let mut order = test_order();
        order.id = ORDER_ID.to_string();
        // Alpaca's stream reports the replace before the disconnect.
        for (event, status) in [
            (OrderEventType::OrderCreated, OrderStatus::Open),
            (OrderEventType::OrderModified, OrderStatus::Pending),
        ] {
            order.status = status;
            router.handle_order_event(event, &order, None).await;
        }
        let mut messages = router.broadcaster().subscribe();

        router.reconcile_after_reconnect().await;

        let mut events = Vec::new();
        while let Ok(message) = messages.try_recv() {
            if let WsMessage::Order { event, .. } = message {
                events.push(event);
            }
        }
        assert_eq!(events, expected, "{alpaca_status}, filled {filled}");
    }
}

/// Alpaca refuses a second cancel, which would be reported as a limit close that
/// may still be live.
#[tokio::test]
async fn a_leftover_limit_close_already_being_cancelled_is_not_cancelled_again() {
    let (server, base_url) = start_mock_server().await;
    let close = alpaca_order_json(&json!({
        "id": ORDER_ID,
        "client_order_id": new_client_order_id(),
        "side": "sell",
        "type": "limit",
        "status": "pending_cancel",
    }));
    let by_id = format!("/v2/orders/{ORDER_ID}");
    mount_json(&server, "GET", &by_id, 200, close.clone()).await;
    mount_json(&server, "GET", "/v2/orders", 200, json!([close])).await;
    mount_json(&server, "GET", "/v2/positions", 200, json!([])).await;

    cancel_orphans(&test_adapter(&base_url)).await;

    let requests = server.received_requests().await.unwrap();
    let count = |verb: &str| {
        let sent = requests.iter().filter(|r| r.method.as_str() == verb);
        sent.count()
    };
    assert!(count("GET") > 0, "nothing was checked");
    assert_eq!(count("DELETE"), 0);
}

/// Another look can cancel the order after this one read it. The refusal that
/// follows must not be reported as a limit close that may still be live.
#[tokio::test]
async fn a_cancel_refused_because_another_is_under_way_is_not_reported_as_a_failure() {
    let (server, base_url) = start_mock_server().await;
    let marker = new_client_order_id();
    let close = |status: &str| {
        alpaca_order_json(&json!({
            "id": ORDER_ID,
            "client_order_id": marker,
            "side": "sell",
            "type": "limit",
            "status": status,
        }))
    };
    let by_id = format!("/v2/orders/{ORDER_ID}");
    mount_json(&server, "GET", "/v2/orders", 200, json!([close("new")])).await;
    mount_json(&server, "GET", "/v2/positions", 200, json!([])).await;
    let refusal = json!({"message": "order is already pending cancel"});
    mount_json(&server, "DELETE", &by_id, 422, refusal).await;
    // Every look reads the order as live before its cancel, and not after.
    let reads = AtomicUsize::new(0);
    let answers = [close("new"), close("pending_cancel")];
    Mock::given(method("GET"))
        .and(path(by_id))
        .respond_with(move |_: &Request| {
            let read = reads.fetch_add(1, Ordering::Relaxed);
            ResponseTemplate::new(200).set_body_json(&answers[read % 2])
        })
        .mount(&server)
        .await;

    let log = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_writer(Arc::new(LogWriter(Arc::clone(&log))))
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    cancel_orphans(&test_adapter(&base_url)).await;

    let requests = server.received_requests().await.unwrap();
    assert!(requests.iter().any(|r| r.method.as_str() == "DELETE"));
    let log = String::from_utf8(log.lock().unwrap().clone()).unwrap();
    assert_eq!(log, "");
}

struct LogWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for &LogWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
