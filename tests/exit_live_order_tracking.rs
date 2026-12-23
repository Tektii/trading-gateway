//! An exit order that may still be live at the broker must stay tracked.
//!
//! Forgetting one leaves an order nobody cancels: it can fill long after its
//! position closed and sell something the trader still holds or bought again.

use std::sync::Arc;
use std::time::Duration;

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use tokio::sync::broadcast;

use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::error::{GatewayError, GatewayResult};
use tektii_gateway_core::events::router::EventRouter;
use tektii_gateway_core::exit_management::{
    ExitEntryStatus, ExitHandler, ExitHandlerConfig, ExitHandling,
};
use tektii_gateway_core::models::{Order, OrderHandle, OrderStatus, TradingPlatform};
use tektii_gateway_core::state::StateManager;
use tektii_gateway_core::websocket::messages::{OrderEventType, PositionEventType, WsMessage};
use tektii_gateway_test_support::mock_adapter::MockTradingAdapter;
use tektii_gateway_test_support::models::{test_order, test_order_request, test_position};

const PLATFORM: TradingPlatform = TradingPlatform::AlpacaPaper;
const SYMBOL: &str = "AAPL";
const PARENT: &str = "parent-1";
const SL_ID: &str = "exit:sl:parent-1";

/// One retry, so a broker that fails twice in a row has used up every attempt.
const ATTEMPTS: usize = 2;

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

fn stop_order(id: &str, status: OrderStatus) -> Order {
    Order {
        id: id.to_string(),
        symbol: SYMBOL.to_string(),
        quantity: dec!(1),
        status,
        ..test_order()
    }
}

/// A broker that refuses `times` cancels of `order_id`.
fn refusing_cancel(
    adapter: MockTradingAdapter,
    order_id: &str,
    times: usize,
) -> MockTradingAdapter {
    (0..times).fold(adapter, |adapter, _| {
        adapter.with_cancel_order_response(order_id, Err(unavailable()))
    })
}

struct Fixture {
    router: EventRouter,
    exits: Arc<ExitHandler>,
    adapter: Arc<MockTradingAdapter>,
    events: broadcast::Receiver<WsMessage>,
}

impl Fixture {
    /// A parent order for 2 with a stop-loss waiting for it to fill.
    fn new(adapter: MockTradingAdapter) -> Self {
        Self::with_retry_delay(adapter, Duration::from_millis(1))
    }

    fn with_retry_delay(adapter: MockTradingAdapter, retry_delay: Duration) -> Self {
        let adapter = Arc::new(adapter);
        let exits = Arc::new(ExitHandler::new(
            PLATFORM,
            ExitHandlerConfig {
                retry_delays: vec![retry_delay; ATTEMPTS - 1],
                ..ExitHandlerConfig::default()
            },
        ));
        let mut order = test_order_request();
        order.symbol = SYMBOL.to_string();
        order.quantity = dec!(2);
        order.stop_loss = Some(dec!(90));
        exits.register(PARENT, &order).expect("register exit");

        let (tx, events) = broadcast::channel(64);
        let router = EventRouter::new(
            Arc::new(StateManager::new()),
            Arc::clone(&exits) as Arc<dyn ExitHandling>,
            tx,
            PLATFORM,
        );
        assert!(
            router
                .set_adapter(Arc::clone(&adapter) as Arc<dyn TradingAdapter>)
                .is_ok()
        );
        Self {
            router,
            exits,
            adapter,
            events,
        }
    }

    async fn fill_parent(&self, filled: Decimal) {
        let order = Order {
            id: PARENT.to_string(),
            symbol: SYMBOL.to_string(),
            quantity: dec!(2),
            filled_quantity: filled,
            ..test_order()
        };
        let event = if filled < order.quantity {
            OrderEventType::OrderPartiallyFilled
        } else {
            OrderEventType::OrderFilled
        };
        self.router.handle_order_event(event, &order, None).await;
    }

    async fn close_position(&self) {
        let mut position = test_position();
        position.symbol = SYMBOL.to_string();
        self.router
            .handle_position_event(PositionEventType::PositionClosed, &position)
            .await;
    }

    fn tracked_order_ids(&self) -> Vec<String> {
        self.exits.get_status(SL_ID).map_or_else(Vec::new, |s| {
            s.actual_orders()
                .iter()
                .map(|o| o.order_id.clone())
                .collect()
        })
    }

    fn is_cancelled(&self) -> bool {
        matches!(
            self.exits.get_status(SL_ID),
            Some(ExitEntryStatus::Cancelled { .. })
        )
    }

    /// Whether an unprotected position was announced since the last call.
    fn announced_unprotected(&mut self) -> bool {
        self.last_unprotected_details().is_some()
    }

    /// Details of the last unprotected position announced since the last call.
    fn last_unprotected_details(&mut self) -> Option<serde_json::Value> {
        let mut last = None;
        while let Ok(message) = self.events.try_recv() {
            if let WsMessage::Error { details, .. } = message {
                last = details;
            }
        }
        last
    }
}

/// A stop-loss for the first half of the fill is live; the second was rejected.
async fn failed_exit_with_a_live_order() -> Fixture {
    let adapter = (0..ATTEMPTS).fold(
        MockTradingAdapter::new(PLATFORM)
            .with_order(stop_order("sl-1", OrderStatus::Open))
            .with_submit_order_response(accepted("sl-1")),
        |adapter, _| adapter.with_submit_order_response(Err(unavailable())),
    );
    let f = Fixture::new(adapter);
    f.fill_parent(dec!(1)).await;
    f.fill_parent(dec!(2)).await;
    assert!(matches!(
        f.exits.get_status(SL_ID),
        Some(ExitEntryStatus::Failed { .. })
    ));
    f
}

#[tokio::test]
async fn failed_exit_with_a_live_order_is_still_cancelled_after_a_reconnect() {
    let f = failed_exit_with_a_live_order().await;

    f.router.reconcile_after_reconnect().await;
    f.close_position().await;

    assert_eq!(f.adapter.cancelled_orders(), ["sl-1"]);
}

#[tokio::test]
async fn failed_exit_is_announced_on_each_reconnect_until_its_order_is_cancelled() {
    let mut f = failed_exit_with_a_live_order().await;
    f.announced_unprotected();

    for _ in 0..2 {
        f.router.reconcile_after_reconnect().await;
        assert!(f.announced_unprotected());
    }

    f.close_position().await;
    f.router.reconcile_after_reconnect().await;
    assert!(!f.announced_unprotected());
}

/// A fully filled parent whose stop-loss rests at the broker as `sl-1`.
async fn placed_exit(adapter: MockTradingAdapter) -> Fixture {
    let f = Fixture::new(adapter.with_submit_order_response(accepted("sl-1")));
    f.fill_parent(dec!(2)).await;
    assert_eq!(f.tracked_order_ids(), ["sl-1"]);
    f
}

#[tokio::test]
async fn exit_stays_tracked_when_its_cancel_fails_and_is_retried_on_the_next_close() {
    let adapter =
        MockTradingAdapter::new(PLATFORM).with_order(stop_order("sl-1", OrderStatus::Open));
    let mut f = placed_exit(refusing_cancel(adapter, "sl-1", ATTEMPTS)).await;

    f.close_position().await;
    assert_eq!(f.tracked_order_ids(), ["sl-1"]);
    assert_eq!(f.adapter.cancelled_orders().len(), ATTEMPTS);

    f.router.reconcile_after_reconnect().await;
    assert!(
        !f.announced_unprotected(),
        "the position is closed, so nothing is unprotected"
    );

    f.close_position().await;
    assert!(f.is_cancelled());
}

#[tokio::test]
async fn failed_cancel_is_retried_before_giving_up() {
    let adapter =
        MockTradingAdapter::new(PLATFORM).with_order(stop_order("sl-1", OrderStatus::Open));
    let f = placed_exit(refusing_cancel(adapter, "sl-1", 1)).await;

    f.close_position().await;

    assert_eq!(f.adapter.cancelled_orders(), ["sl-1", "sl-1"]);
    assert!(f.is_cancelled());
}

#[tokio::test]
async fn failed_cancel_of_a_finished_or_unknown_order_needs_no_retry() {
    for status in [
        Some(OrderStatus::Filled),
        Some(OrderStatus::Cancelled),
        Some(OrderStatus::Rejected),
        Some(OrderStatus::Expired),
        None,
    ] {
        let adapter = MockTradingAdapter::new(PLATFORM);
        let adapter = match status {
            Some(status) => adapter.with_order(stop_order("sl-1", status)),
            None => adapter,
        };
        let f = placed_exit(refusing_cancel(adapter, "sl-1", 1)).await;

        f.close_position().await;

        assert!(f.is_cancelled(), "{status:?}");
        assert_eq!(f.adapter.cancelled_orders(), ["sl-1"], "{status:?}");
    }
}

/// No answer about the order is not evidence that it is finished.
#[tokio::test]
async fn exit_stays_tracked_when_the_order_cannot_be_checked() {
    // The first lookup is the one made right after placing the order.
    let adapter = (0..=ATTEMPTS).fold(MockTradingAdapter::new(PLATFORM), |adapter, _| {
        adapter.with_get_order_error(unavailable())
    });
    let f = placed_exit(refusing_cancel(adapter, "sl-1", ATTEMPTS)).await;

    f.close_position().await;

    assert_eq!(f.tracked_order_ids(), ["sl-1"]);
}

/// The parent is still working when its position closes. Its later fills get no
/// exits, as after a clean close, and must not displace the order still live.
#[tokio::test]
async fn only_the_live_order_stays_tracked_whatever_the_parent_does_next() {
    let adapter = MockTradingAdapter::new(PLATFORM)
        .with_order(stop_order("sl-1", OrderStatus::Open))
        .with_order(stop_order("sl-2", OrderStatus::Open))
        .with_submit_order_response(accepted("sl-1"))
        .with_submit_order_response(accepted("sl-2"));
    let f = Fixture::new(refusing_cancel(adapter, "sl-2", ATTEMPTS));
    f.fill_parent(dec!(0.5)).await;
    f.fill_parent(dec!(1.5)).await;
    assert_eq!(f.tracked_order_ids(), ["sl-1", "sl-2"]);

    f.close_position().await;
    assert_eq!(f.tracked_order_ids(), ["sl-2"]);

    f.fill_parent(dec!(2)).await;
    assert_eq!(f.tracked_order_ids(), ["sl-2"]);
    assert_eq!(f.adapter.submitted_orders().len(), 2);
}

/// Moving a stop cancelled it, and neither the new one nor the old one was
/// accepted. Nothing is live, so one announcement on reconnect is enough.
#[tokio::test]
async fn failed_exit_whose_order_was_cancelled_by_a_move_is_cleared_on_reconnect() {
    let adapter = MockTradingAdapter::new(PLATFORM)
        .with_submit_order_response(accepted("sl-1"))
        .with_modify_order_response("sl-1", Err(GatewayError::unsupported("modify", "mock")))
        .with_submit_order_response(Err(unavailable()))
        .with_submit_order_response(Err(unavailable()));
    let mut f = Fixture::new(adapter);
    f.fill_parent(dec!(2)).await;
    f.exits
        .replace_exit_leg(SL_ID, dec!(95), f.adapter.as_ref())
        .await
        .expect_err("the move and the restore were both refused");

    f.router.reconcile_after_reconnect().await;

    let details = f.last_unprotected_details().expect("announced once");
    assert_eq!(
        details["failed_exits"][0]["actual_order_ids"],
        serde_json::json!([]),
        "a cancelled order must not be reported as live"
    );
    assert!(f.exits.get_entry(SL_ID).is_none());
}

/// The parent's last fill arrives while the close is still retrying its cancel.
/// Handling it then would replace the record of the order that is still live.
#[tokio::test(start_paused = true)]
async fn parent_fill_during_the_close_does_not_displace_the_live_order() {
    let adapter = MockTradingAdapter::new(PLATFORM)
        .with_order(stop_order("sl-1", OrderStatus::Open))
        .with_submit_order_response(accepted("sl-1"))
        .with_submit_order_response(Err(unavailable()))
        .with_submit_order_response(accepted("sl-2"));
    let f = Fixture::with_retry_delay(
        refusing_cancel(adapter, "sl-1", ATTEMPTS),
        Duration::from_millis(300),
    );
    f.fill_parent(dec!(1)).await;

    tokio::join!(f.close_position(), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        f.fill_parent(dec!(2)).await;
    });

    assert_eq!(f.tracked_order_ids(), ["sl-1"]);
    assert_eq!(f.adapter.submitted_orders().len(), 1);
}

/// One task handles the events of every symbol, so a broker that stops
/// answering must not hold it for the length of each request's timeout.
#[tokio::test(start_paused = true)]
async fn a_broker_that_stops_answering_does_not_hold_up_the_close_for_long() {
    let adapter = MockTradingAdapter::new(PLATFORM)
        .with_order(stop_order("sl-1", OrderStatus::Open))
        .with_get_order_delay(Duration::from_secs(30));
    let f = placed_exit(refusing_cancel(adapter, "sl-1", ATTEMPTS)).await;

    let started = tokio::time::Instant::now();
    f.close_position().await;

    assert!(started.elapsed() < Duration::from_secs(6));
    assert_eq!(f.tracked_order_ids(), ["sl-1"]);
}
