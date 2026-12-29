//! The age-based sweep must never forget an exit entry that still matters.
//!
//! An entry expires only when it has nothing live at the broker and is not
//! waiting for its entry order to fill. Forgetting any other entry leaves an
//! exit order nobody cancels, or a position that never gets its exits.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use tokio_util::sync::CancellationToken;

use tektii_gateway_core::exit_management::{
    ActualOrder, ActualOrderStatus, CancellationReason, ExitEntryStatus, ExitHandler,
    ExitHandlerRegistry, ExitHandling, ExitLegType,
};
use tektii_gateway_core::models::{OrderHandle, OrderStatus, PositionSide, TradingPlatform};
use tektii_gateway_test_support::mock_adapter::MockTradingAdapter;
use tektii_gateway_test_support::models::test_order_request;

const PLATFORM: TradingPlatform = TradingPlatform::AlpacaPaper;
const SYMBOL: &str = "AAPL";
const PARENT: &str = "parent-1";
const SL_ID: &str = "exit:sl:parent-1";
const TP_ID: &str = "exit:tp:parent-1";
const SHORT_TTL: Duration = Duration::from_millis(100);

/// A handler tracking a pending stop-loss and take-profit for `PARENT`.
fn handler_with_pending_legs() -> ExitHandler {
    let handler = ExitHandler::with_defaults(PLATFORM);
    let mut order = test_order_request();
    order.symbol = SYMBOL.to_string();
    order.quantity = dec!(2);
    order.stop_loss = Some(dec!(90));
    order.take_profit = Some(dec!(120));
    handler.register(PARENT, &order).expect("register exits");
    handler
}

/// An adapter that accepts the stop-loss as `sl-1` and the take-profit as `tp-1`.
fn adapter() -> MockTradingAdapter {
    ["sl-1", "tp-1"]
        .into_iter()
        .fold(MockTradingAdapter::new(PLATFORM), |adapter, id| {
            adapter.with_submit_order_response(Ok(OrderHandle {
                id: id.to_string(),
                client_order_id: None,
                correlation_id: None,
                status: OrderStatus::Open,
            }))
        })
}

async fn fill(
    handler: &ExitHandler,
    order_id: &str,
    filled: Decimal,
    adapter: &MockTradingAdapter,
) {
    handler
        .handle_fill(order_id, filled, dec!(2), None, None, adapter)
        .await;
}

/// Sweep once every tracked entry is older than the TTL.
async fn sweep_after_ttl(handler: &ExitHandler) -> usize {
    std::thread::sleep(SHORT_TTL * 2);
    handler.cleanup_expired_entries(SHORT_TTL).await
}

fn set_status(handler: &ExitHandler, placeholder_id: &str, status: ExitEntryStatus) {
    let mut entry = handler.get_entry(placeholder_id).expect("tracked entry");
    entry.set_status(status);
    handler.insert_entry(entry);
}

fn failed_with(orders: Vec<ActualOrder>) -> ExitEntryStatus {
    ExitEntryStatus::Failed {
        error: "rejected".to_string(),
        retry_count: 3,
        failed_at: Utc::now(),
        actual_orders: orders.into(),
    }
}

fn stop_order(status: ActualOrderStatus) -> ActualOrder {
    ActualOrder {
        order_id: "sl-1".to_string(),
        quantity: dec!(1),
        placed_at: Utc::now(),
        status,
        leg_type: ExitLegType::StopLoss,
    }
}

#[tokio::test]
async fn old_placed_legs_are_still_cancelled_on_position_close() {
    let (handler, adapter) = (handler_with_pending_legs(), adapter());
    fill(&handler, PARENT, dec!(2), &adapter).await;

    assert_eq!(sweep_after_ttl(&handler).await, 0);

    handler
        .cancel_for_position_close(SYMBOL, PositionSide::Long, None, &adapter)
        .await;
    let mut cancelled = adapter.cancelled_orders();
    cancelled.sort();
    assert_eq!(cancelled, ["sl-1", "tp-1"]);
}

#[tokio::test]
async fn old_sibling_is_still_cancelled_when_one_leg_fills() {
    let (handler, adapter) = (handler_with_pending_legs(), adapter());
    fill(&handler, PARENT, dec!(2), &adapter).await;

    sweep_after_ttl(&handler).await;
    fill(&handler, "tp-1", dec!(2), &adapter).await;

    assert_eq!(adapter.cancelled_orders(), ["sl-1"]);
}

#[tokio::test]
async fn old_pending_legs_are_still_placed_on_a_later_fill() {
    let (handler, adapter) = (handler_with_pending_legs(), adapter());

    assert_eq!(sweep_after_ttl(&handler).await, 0);

    fill(&handler, PARENT, dec!(2), &adapter).await;
    assert_eq!(adapter.submitted_orders().len(), 2);
}

#[tokio::test]
async fn old_partially_triggered_legs_are_kept() {
    let (handler, adapter) = (handler_with_pending_legs(), adapter());
    fill(&handler, PARENT, dec!(1), &adapter).await;

    assert_eq!(sweep_after_ttl(&handler).await, 0);
    assert_eq!(handler.pending_count(), 2);
}

#[tokio::test]
async fn old_failed_leg_is_kept_while_an_order_may_be_live() {
    let now = Utc::now();
    for status in [
        ActualOrderStatus::Open,
        ActualOrderStatus::PartiallyFilled {
            filled_qty: dec!(0.5),
            updated_at: now,
        },
        ActualOrderStatus::PendingCancel { requested_at: now },
        ActualOrderStatus::Unknown,
    ] {
        let handler = handler_with_pending_legs();
        set_status(
            &handler,
            SL_ID,
            failed_with(vec![stop_order(status.clone())]),
        );

        assert_eq!(sweep_after_ttl(&handler).await, 0, "{status:?}");
    }
}

#[tokio::test]
async fn old_entries_with_nothing_live_expire() {
    let now = Utc::now();
    for status in [
        ExitEntryStatus::Cancelled {
            cancelled_at: now,
            reason: CancellationReason::UserRequested,
        },
        ExitEntryStatus::Expired { expired_at: now },
        failed_with(vec![]),
        failed_with(vec![stop_order(ActualOrderStatus::Cancelled {
            cancelled_at: now,
        })]),
    ] {
        let handler = handler_with_pending_legs();
        set_status(&handler, SL_ID, status.clone());

        assert_eq!(sweep_after_ttl(&handler).await, 1, "{status:?}");
        assert!(handler.get_entry(SL_ID).is_none(), "{status:?}");
        assert!(handler.get_entry(TP_ID).is_some(), "sibling still pending");
    }
}

/// Paused time runs the periodic sweeps at once; entry age uses the real clock.
#[tokio::test(start_paused = true)]
async fn configured_ttl_decides_when_an_entry_expires() {
    for (ttl, expected_left) in [(SHORT_TTL, 0), (Duration::from_secs(3600), 1)] {
        let handler = Arc::new(ExitHandler::with_defaults(PLATFORM));
        let mut order = test_order_request();
        order.stop_loss = Some(dec!(90));
        handler.register(PARENT, &order).expect("register exit");
        handler.cancel_entry(SL_ID).expect("cancel exit");
        std::thread::sleep(SHORT_TTL * 2);

        let registry = ExitHandlerRegistry::new();
        registry.register(PLATFORM, Arc::clone(&handler));
        let token = CancellationToken::new();
        registry.spawn_cleanup_tasks(&token, ttl);
        tokio::time::sleep(Duration::from_secs(3 * 3600)).await;
        token.cancel();

        assert_eq!(handler.pending_count(), expected_left, "ttl {ttl:?}");
    }
}

/// The age that counts is how long the exit has been finished, not how long its
/// entry order was open: a fresh failure must stay visible for the whole TTL.
#[tokio::test]
async fn late_failure_is_remembered_for_the_full_ttl() {
    let handler = handler_with_pending_legs();
    std::thread::sleep(SHORT_TTL * 2);
    set_status(&handler, SL_ID, failed_with(vec![]));

    assert_eq!(handler.cleanup_expired_entries(SHORT_TTL).await, 0);
    assert_eq!(handler.get_failed_entries().len(), 1);

    assert_eq!(sweep_after_ttl(&handler).await, 1);
}
