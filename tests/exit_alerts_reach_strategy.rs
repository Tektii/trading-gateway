//! A connected strategy must be told when its position is left without an exit,
//! or was exited twice. It cannot protect a position it does not know is exposed.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use rust_decimal_macros::dec;

use tektii_gateway_core::adapter::BracketStrategy;
use tektii_gateway_core::error::{GatewayError, GatewayResult};
use tektii_gateway_core::events::router::EventRouter;
use tektii_gateway_core::models::{Order, OrderHandle, OrderStatus, TradingPlatform};
use tektii_gateway_core::websocket::messages::{OrderEventType, WsErrorCode, WsMessage};
use tektii_gateway_test_support::harness::{
    StrategyClient, TestGateway, spawn_test_gateway_with_exit_management,
};
use tektii_gateway_test_support::mock_adapter::MockTradingAdapter;
use tektii_gateway_test_support::models::test_order;

const PLATFORM: TradingPlatform = TradingPlatform::AlpacaPaper;
const PARENT: &str = "parent-id";

/// Longer than the default waits between attempts to place an exit.
const TIMEOUT: Duration = Duration::from_secs(5);
/// How long the stream must stay silent before nothing more is expected.
const QUIET: Duration = Duration::from_millis(300);

fn refused() -> GatewayError {
    GatewayError::OrderRejected {
        reason: "insufficient balance for BTC (requested: 1, available: 0.9)".to_string(),
        reject_code: None,
        details: None,
    }
}

fn unavailable() -> GatewayError {
    GatewayError::ProviderUnavailable {
        message: "connection reset".to_string(),
    }
}

fn accepted(id: &str) -> GatewayResult<OrderHandle> {
    Ok(OrderHandle {
        id: id.to_string(),
        client_order_id: None,
        correlation_id: None,
        status: OrderStatus::Open,
    })
}

/// A broker that accepts the entry and then fails every attempt to place an exit.
async fn gateway_failing_exits(error: fn() -> GatewayError) -> TestGateway {
    let adapter = (0..20).fold(
        MockTradingAdapter::new(PLATFORM)
            .with_bracket_strategy(BracketStrategy::PendingSlTp)
            .with_submit_order_response(accepted(PARENT)),
        |adapter, _| adapter.with_submit_order_response(Err(error())),
    );
    spawn_test_gateway_with_exit_management(Arc::new(adapter)).await
}

async fn submit_entry_with_exits(gw: &TestGateway) {
    let response = reqwest::Client::new()
        .post(format!("{}/orders", gw.base_url()))
        .json(&serde_json::json!({
            "symbol": "AAPL",
            "side": "BUY",
            "order_type": "MARKET",
            "quantity": "1",
            "stop_loss": "90",
            "take_profit": "120",
        }))
        .send()
        .await
        .expect("submit request failed");
    assert_eq!(response.status(), 201);
}

fn filled(id: &str) -> Order {
    Order {
        id: id.to_string(),
        symbol: "AAPL".to_string(),
        status: OrderStatus::Filled,
        quantity: dec!(1),
        filled_quantity: dec!(1),
        remaining_quantity: dec!(0),
        ..test_order()
    }
}

fn inject_fill(gw: &TestGateway, order: Order) {
    gw.inject_event(WsMessage::Order {
        event: OrderEventType::OrderFilled,
        order,
        parent_order_id: None,
        timestamp: Utc::now(),
    });
}

async fn router(gw: &TestGateway) -> Arc<EventRouter> {
    gw.state
        .provider_registry()
        .get_event_router(PLATFORM)
        .await
        .expect("event router registered")
}

/// What a strategy received, until the stream falls silent.
#[derive(Default)]
struct Received {
    alerts: Vec<(WsErrorCode, serde_json::Value)>,
    fills: Vec<String>,
}

async fn receive(client: &mut StrategyClient) -> Received {
    let mut received = Received::default();
    let mut wait = TIMEOUT;
    while let Some(message) = client.recv_message(wait).await {
        wait = QUIET;
        match message {
            WsMessage::Error { code, details, .. } => received
                .alerts
                .push((code, details.expect("alert carries details"))),
            WsMessage::Order { order, .. } => received.fills.push(order.id),
            other => panic!("unexpected message {other:?}"),
        }
    }
    received
}

#[tokio::test]
async fn failed_exit_alerts_the_strategy_once_and_repeats_after_a_broker_reconnect() {
    for error in [refused, unavailable] {
        let gw = gateway_failing_exits(error).await;
        let mut client = StrategyClient::connect(&gw).await;
        submit_entry_with_exits(&gw).await;

        inject_fill(&gw, filled(PARENT));

        let received = receive(&mut client).await;
        assert_eq!(received.fills, [PARENT]);
        assert_eq!(received.alerts.len(), 1, "{:?}", received.alerts);
        let (code, details) = &received.alerts[0];
        assert_eq!(*code, WsErrorCode::PositionUnprotected);
        assert_eq!(details["order_id"], PARENT);
        assert_eq!(details["failed_exits"].as_array().map(Vec::len), Some(2));

        let router = router(&gw).await;
        router.reconcile_after_reconnect().await;

        let repeated = receive(&mut client).await;
        assert!(repeated.fills.is_empty());
        assert_eq!(repeated.alerts.len(), 1, "{:?}", repeated.alerts);
        let (code, details) = &repeated.alerts[0];
        assert_eq!(*code, WsErrorCode::PositionUnprotected);
        assert_eq!(details["order_id"], PARENT);
        assert_eq!(details["rebroadcast"], true);

        assert_eq!(router.critical_notifications_dropped(), 0);
    }
}

/// The fill can arrive before the broker's answer to the submit. The exits are
/// then placed by the submit request, not by the event stream.
#[tokio::test]
async fn failed_exit_on_the_submit_path_alerts_the_strategy_once() {
    let gw = gateway_failing_exits(refused).await;
    let mut client = StrategyClient::connect(&gw).await;
    inject_fill(&gw, filled(PARENT));
    let early = receive(&mut client).await;
    assert_eq!(early.fills, [PARENT]);
    assert!(early.alerts.is_empty(), "{:?}", early.alerts);

    submit_entry_with_exits(&gw).await;

    let received = receive(&mut client).await;
    assert!(received.fills.is_empty());
    assert_eq!(received.alerts.len(), 1, "{:?}", received.alerts);
    let (code, details) = &received.alerts[0];
    assert_eq!(*code, WsErrorCode::PositionUnprotected);
    assert_eq!(details["order_id"], PARENT);
    assert_eq!(details["symbol"], "AAPL");
    assert_eq!(details["failed_exits"].as_array().map(Vec::len), Some(2));
}

#[tokio::test]
async fn oco_double_exit_alerts_the_strategy_once() {
    let adapter = Arc::new(MockTradingAdapter::new(PLATFORM));
    let gw = spawn_test_gateway_with_exit_management(adapter).await;
    let mut client = StrategyClient::connect(&gw).await;

    for id in ["stop", "target"] {
        inject_fill(
            &gw,
            Order {
                oco_group_id: Some("group-1".to_string()),
                ..filled(id)
            },
        );
    }

    let received = receive(&mut client).await;
    assert_eq!(received.fills, ["stop", "target"]);
    assert_eq!(received.alerts.len(), 1, "{:?}", received.alerts);
    let (code, details) = &received.alerts[0];
    assert_eq!(*code, WsErrorCode::OcoDoubleExit);
    assert_eq!(details["first_fill"]["order_id"], "stop");
    assert_eq!(details["second_fill"]["order_id"], "target");
}

#[tokio::test]
async fn alert_with_no_strategy_connected_counts_as_dropped() {
    let gw = gateway_failing_exits(refused).await;
    submit_entry_with_exits(&gw).await;
    let router = router(&gw).await;

    router
        .handle_order_event(OrderEventType::OrderFilled, &filled(PARENT), None)
        .await;

    assert_eq!(router.critical_notifications_dropped(), 1);
}
