//! Moving a stop-loss or take-profit on the engine must never silently lose it.
//!
//! The engine cannot modify an order, so a move cancels the resting exit before
//! the new one is accepted. If the new one is rejected, the original has to be
//! put back, or the position reported as unprotected.

mod helpers;

use std::sync::atomic::{AtomicUsize, Ordering};

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tektii_gateway_core::exit_management::{
    ExitHandler, ExitHandling, ExitLegType, ReplaceExitLegError,
};
use tektii_gateway_core::models::{OrderRequest, Side, TradingPlatform};
use tektii_gateway_tektii::TektiiAdapter;
use tektii_gateway_test_support::wiremock_helpers::start_mock_server;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use helpers::{engine_order_handle_json, engine_order_json, test_adapter};

const PARENT: &str = "parent-1";
const POSITION_ID: &str = "pos-1";
/// The engine rejects a price that is off the instrument's tick size.
const OFF_TICK: Decimal = dec!(95.003);

/// An engine that numbers the orders it accepts `exit-1`, `exit-2`, ... It
/// rejects off-tick prices, and every order after the first `max_accepted`.
async fn engine(order_type: &str, max_accepted: usize) -> (MockServer, TektiiAdapter) {
    let (server, base_url) = start_mock_server().await;

    let accepted = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/api/v1/orders"))
        .respond_with(move |request: &Request| {
            let order: Value = request.body_json().expect("order body");
            if trigger(&order) == OFF_TICK || accepted.load(Ordering::SeqCst) == max_accepted {
                return ResponseTemplate::new(422).set_body_json(json!({
                    "code": "VALIDATION_ERROR",
                    "message": "price is not aligned to tick size 0.01"
                }));
            }
            let id = format!("exit-{}", accepted.fetch_add(1, Ordering::SeqCst) + 1);
            ResponseTemplate::new(201).set_body_json(engine_order_handle_json(&json!({ "id": id })))
        })
        .mount(&server)
        .await;

    let resting = engine_order_json(&json!({
        "id": "exit-1",
        "order_type": order_type,
        "side": "sell",
        "quantity": "1",
        "price": "90",
        "position_id": POSITION_ID,
    }));
    Mock::given(method("GET"))
        .and(path("/api/v1/orders/exit-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(resting))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/api/v1/orders/exit-1"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let adapter = test_adapter(&base_url);
    (server, adapter)
}

/// The price an exit order rests at: the stop of a stop, the limit of a limit.
fn trigger(order: &Value) -> Decimal {
    ["stop_price", "limit_price"]
        .iter()
        .find_map(|field| serde_json::from_value(order[*field].clone()).ok())
        .expect("exit order carries a price")
}

/// Trigger prices of every exit order sent to the engine, oldest first.
async fn submitted_triggers(server: &MockServer) -> Vec<Decimal> {
    server
        .received_requests()
        .await
        .expect("request recording is on")
        .iter()
        .filter(|request| request.method.as_str() == "POST")
        .map(|request| trigger(&request.body_json().expect("order body")))
        .collect()
}

/// A filled position whose exit rests at 90 as `exit-1`.
async fn position_with_exit(leg_type: ExitLegType, adapter: &TektiiAdapter) -> ExitHandler {
    let exits = ExitHandler::with_defaults(TradingPlatform::Tektii);
    let mut entry = OrderRequest::market("AAPL", Side::Buy, dec!(1));
    match leg_type {
        ExitLegType::StopLoss => entry.stop_loss = Some(dec!(90)),
        ExitLegType::TakeProfit => entry.take_profit = Some(dec!(90)),
    }
    exits.register(PARENT, &entry).expect("register exit");
    exits
        .handle_fill(PARENT, dec!(1), dec!(1), None, Some(POSITION_ID), adapter)
        .await;
    exits
}

async fn move_off_tick(
    exits: &ExitHandler,
    leg_type: ExitLegType,
    adapter: &TektiiAdapter,
) -> ReplaceExitLegError {
    let leg = exits
        .live_exit_leg(POSITION_ID, leg_type)
        .expect("exit is resting before the move");
    exits
        .replace_exit_leg(&leg.placeholder_id, OFF_TICK, adapter)
        .await
        .expect_err("the engine rejects an off-tick price")
}

async fn assert_rejected_move_restores(leg_type: ExitLegType, order_type: &str) {
    let (server, adapter) = engine(order_type, usize::MAX).await;
    let exits = position_with_exit(leg_type, &adapter).await;

    let error = move_off_tick(&exits, leg_type, &adapter).await;

    assert!(
        matches!(error, ReplaceExitLegError::StillProtected(_)),
        "got {error:?}"
    );
    assert_eq!(
        submitted_triggers(&server).await,
        [dec!(90), OFF_TICK, dec!(90)],
        "the original exit must be placed again after the rejection"
    );
    let leg = exits
        .live_exit_leg(POSITION_ID, leg_type)
        .expect("the restored exit is tracked");
    assert_eq!(leg.trigger_price, dec!(90));
    assert_eq!(leg.status.actual_orders()[0].order_id, "exit-2");
}

#[tokio::test]
async fn a_rejected_stop_loss_move_restores_the_original() {
    assert_rejected_move_restores(ExitLegType::StopLoss, "stop").await;
}

#[tokio::test]
async fn a_rejected_take_profit_move_restores_the_original() {
    assert_rejected_move_restores(ExitLegType::TakeProfit, "limit").await;
}

#[tokio::test]
async fn a_move_that_cannot_be_undone_reports_the_position_unprotected() {
    let (_server, adapter) = engine("stop", 1).await;
    let exits = position_with_exit(ExitLegType::StopLoss, &adapter).await;

    let error = move_off_tick(&exits, ExitLegType::StopLoss, &adapter).await;

    assert!(
        matches!(
            &error,
            ReplaceExitLegError::Unprotected { cancelled_order_id, .. }
                if cancelled_order_id == "exit-1"
        ),
        "got {error:?}"
    );
}
