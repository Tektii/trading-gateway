//! Retrying a failed exit cancel must not open the adapter's circuit breaker.
//!
//! An open breaker refuses every order until someone resets it, so a brief
//! outage during a position close would stop the strategy from trading.

#[allow(dead_code)]
mod helpers;

use helpers::test_adapter;
use rust_decimal_macros::dec;
use serde_json::json;
use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::exit_management::{ExitHandler, ExitHandling};
use tektii_gateway_core::models::{OrderHandle, OrderStatus, PositionSide, TradingPlatform};
use tektii_gateway_test_support::mock_adapter::MockTradingAdapter;
use tektii_gateway_test_support::models::test_order_request;
use tektii_gateway_test_support::wiremock_helpers::start_mock_server;
use wiremock::matchers::any;
use wiremock::{Mock, ResponseTemplate};

const PLATFORM: TradingPlatform = TradingPlatform::OandaPractice;
const SYMBOL: &str = "EUR_USD";

/// A handler whose stop-loss and take-profit rest as orders 101 and 102.
async fn handler_with_placed_exits() -> ExitHandler {
    let broker =
        ["101", "102"]
            .into_iter()
            .fold(MockTradingAdapter::new(PLATFORM), |broker, id| {
                broker.with_submit_order_response(Ok(OrderHandle {
                    id: id.to_string(),
                    client_order_id: None,
                    correlation_id: None,
                    status: OrderStatus::Open,
                }))
            });
    let handler = ExitHandler::with_defaults(PLATFORM);
    let mut order = test_order_request();
    order.symbol = SYMBOL.to_string();
    order.quantity = dec!(2);
    order.stop_loss = Some(dec!(90));
    order.take_profit = Some(dec!(110));
    handler.register("parent-1", &order).expect("register");
    handler
        .handle_fill("parent-1", dec!(2), dec!(2), None, None, &broker)
        .await;
    handler
}

#[tokio::test]
async fn brief_outage_during_a_close_leaves_the_breaker_closed() {
    let (server, url) = start_mock_server().await;
    // Down for each leg's first cancel and the lookup after it, then healthy.
    Mock::given(any())
        .respond_with(
            ResponseTemplate::new(503).set_body_json(json!({"errorMessage": "maintenance"})),
        )
        .up_to_n_times(4)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;
    let adapter = test_adapter(&url);

    let cancelled = handler_with_placed_exits()
        .await
        .cancel_for_position_close(SYMBOL, PositionSide::Long, None, &adapter)
        .await;

    let breaker = adapter.circuit_breaker_status().await.expect("breaker");
    assert_eq!(breaker.state, "closed");
    assert_eq!(
        breaker.failure_count, 2,
        "one per leg, from its first cancel"
    );
    assert_eq!(cancelled.len(), 2);
}
