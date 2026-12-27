//! An entry order that ends unfilled must release the exits waiting on it.
//!
//! Exits still waiting never expire by age, so without this they would pile up
//! until the handler refuses new ones. Exits covering a filled quantity must
//! survive: dropping those would leave a position unprotected, or an order
//! resting at the broker that nobody cancels.

use std::sync::Arc;
use std::time::Duration;

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use tokio::sync::broadcast;

use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::error::{GatewayError, GatewayResult};
use tektii_gateway_core::events::router::EventRouter;
use tektii_gateway_core::exit_management::{ExitEntryStatus, ExitHandler, ExitHandling};
use tektii_gateway_core::models::{OrderHandle, OrderStatus, TradingPlatform};
use tektii_gateway_core::state::StateManager;
use tektii_gateway_core::websocket::messages::OrderEventType;
use tektii_gateway_test_support::mock_adapter::MockTradingAdapter;
use tektii_gateway_test_support::models::{test_order, test_order_request};

const PLATFORM: TradingPlatform = TradingPlatform::AlpacaPaper;
const SYMBOL: &str = "AAPL";
const PARENT: &str = "parent-1";
const SL_ID: &str = "exit:sl:parent-1";
const TP_ID: &str = "exit:tp:parent-1";

fn accepted(id: &str) -> GatewayResult<OrderHandle> {
    Ok(OrderHandle {
        id: id.to_string(),
        client_order_id: None,
        correlation_id: None,
        status: OrderStatus::Open,
    })
}

fn rejected(message: &str) -> GatewayResult<OrderHandle> {
    Err(GatewayError::ProviderError {
        message: message.to_string(),
        provider: None,
        source: None,
    })
}

struct Fixture {
    router: EventRouter,
    exits: Arc<ExitHandler>,
    adapter: Arc<MockTradingAdapter>,
}

impl Fixture {
    /// `submissions` are the broker's answers to each exit placement, in order.
    fn new(submissions: Vec<GatewayResult<OrderHandle>>) -> Self {
        Self::with_broker(
            submissions
                .into_iter()
                .fold(MockTradingAdapter::new(PLATFORM), |adapter, response| {
                    adapter.with_submit_order_response(response)
                }),
        )
    }

    fn with_broker(adapter: MockTradingAdapter) -> Self {
        let exits = Arc::new(ExitHandler::with_defaults(PLATFORM));
        let router = EventRouter::new(
            Arc::new(StateManager::new()),
            Arc::clone(&exits) as Arc<dyn ExitHandling>,
            broadcast::channel(64).0,
            PLATFORM,
        );
        Self {
            router,
            exits,
            adapter: Arc::new(adapter),
        }
    }

    fn with_adapter_set(self) -> Self {
        assert!(
            self.router
                .set_adapter(Arc::clone(&self.adapter) as Arc<dyn TradingAdapter>)
                .is_ok()
        );
        self
    }

    fn register_exits(&self) {
        let mut order = test_order_request();
        order.symbol = SYMBOL.to_string();
        order.quantity = dec!(2);
        order.stop_loss = Some(dec!(90));
        order.take_profit = Some(dec!(120));
        self.exits.register(PARENT, &order).expect("register exits");
    }

    async fn event(&self, event: OrderEventType, order_id: &str, filled: Decimal) {
        let mut order = test_order();
        order.id = order_id.to_string();
        order.symbol = SYMBOL.to_string();
        order.quantity = dec!(2);
        order.filled_quantity = filled;
        self.router.handle_order_event(event, &order, None).await;
    }

    async fn cancelled_on_position_close(&self) -> Vec<String> {
        self.exits
            .cancel_for_position_close(SYMBOL, None, self.adapter.as_ref())
            .await;
        let mut cancelled = self.adapter.cancelled_orders();
        cancelled.sort();
        cancelled
    }
}

#[tokio::test]
async fn unfilled_parent_releases_its_waiting_exits() {
    for event in [
        OrderEventType::OrderCancelled,
        OrderEventType::OrderRejected,
        OrderEventType::OrderExpired,
    ] {
        // No adapter is set: releasing exits needs nothing from the broker.
        let f = Fixture::new(vec![]);
        f.register_exits();

        f.event(event, PARENT, dec!(0)).await;

        assert_eq!(f.exits.pending_count(), 0, "{event:?}");
        assert_eq!(f.exits.primary_orders_count(), 0, "{event:?}");
    }
}

#[tokio::test]
async fn partly_filled_parent_keeps_the_exits_covering_the_fill() {
    let f = Fixture::new(vec![accepted("sl-1"), accepted("tp-1")]).with_adapter_set();
    f.register_exits();
    f.event(OrderEventType::OrderPartiallyFilled, PARENT, dec!(1))
        .await;

    f.event(OrderEventType::OrderCancelled, PARENT, dec!(1))
        .await;

    assert_eq!(f.exits.get_placeholders_for_primary(PARENT).len(), 2);
    assert_eq!(f.cancelled_on_position_close().await, ["sl-1", "tp-1"]);
}

/// The Tektii adapter routes each event on its own task, so order can flip.
#[tokio::test]
async fn cancel_overtaking_its_partial_fill_still_gets_the_fill_protected() {
    let f = Fixture::new(vec![accepted("sl-1"), accepted("tp-1")]).with_adapter_set();
    f.register_exits();

    f.event(OrderEventType::OrderCancelled, PARENT, dec!(1))
        .await;
    f.event(OrderEventType::OrderPartiallyFilled, PARENT, dec!(1))
        .await;

    assert_eq!(f.cancelled_on_position_close().await, ["sl-1", "tp-1"]);
}

/// A leg refused on a partial fill is still `Pending` although it saw a fill.
/// It is kept even if the broker's cancel event omits the filled quantity.
#[tokio::test]
async fn leg_that_saw_a_fill_is_kept_even_when_unplaced() {
    let f =
        Fixture::new(vec![accepted("sl-1"), rejected("insufficient balance")]).with_adapter_set();
    f.register_exits();
    f.event(OrderEventType::OrderPartiallyFilled, PARENT, dec!(1))
        .await;
    assert_eq!(f.exits.get_status(TP_ID), Some(ExitEntryStatus::Pending));

    f.event(OrderEventType::OrderCancelled, PARENT, dec!(0))
        .await;

    assert_eq!(f.exits.get_status(TP_ID), Some(ExitEntryStatus::Pending));
    assert_eq!(f.exits.get_placeholders_for_primary(PARENT).len(), 2);
    assert_eq!(f.cancelled_on_position_close().await, ["sl-1"]);
}

#[tokio::test]
async fn cancelling_an_exit_leg_leaves_the_pair_alone() {
    let f =
        Fixture::new(vec![accepted("sl-1"), rejected("insufficient balance")]).with_adapter_set();
    f.register_exits();
    f.event(OrderEventType::OrderFilled, PARENT, dec!(2)).await;

    f.event(OrderEventType::OrderCancelled, "sl-1", dec!(0))
        .await;

    assert!(f.exits.get_entry(SL_ID).is_some());
    assert!(f.exits.get_entry(TP_ID).is_some());
}

/// The first placement is retried, so the cancel lands while a fill is being
/// processed and the second leg has not been reached yet.
#[tokio::test]
async fn cancel_during_fill_processing_waits_for_every_leg() {
    let f = Fixture::new(vec![
        rejected("connection reset"),
        accepted("sl-1"),
        accepted("tp-1"),
    ])
    .with_adapter_set();
    f.register_exits();

    tokio::join!(
        f.event(OrderEventType::OrderPartiallyFilled, PARENT, dec!(1)),
        async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            f.event(OrderEventType::OrderCancelled, PARENT, dec!(0))
                .await;
        }
    );

    assert_eq!(f.cancelled_on_position_close().await, ["sl-1", "tp-1"]);
}

/// The submit path registers exits only after the broker's response, and then
/// calls `process_buffered_fill`. The end of the order can arrive before that.
#[tokio::test]
async fn parent_ending_before_registration_releases_the_exits() {
    let f = Fixture::new(vec![]).with_adapter_set();
    f.event(OrderEventType::OrderRejected, PARENT, dec!(0))
        .await;

    f.register_exits();
    f.exits
        .process_buffered_fill(PARENT, f.adapter.as_ref())
        .await;

    assert_eq!(f.exits.pending_count(), 0);
}

#[tokio::test]
async fn partial_fill_and_cancel_before_registration_still_place_the_exits() {
    let f = Fixture::new(vec![accepted("sl-1"), accepted("tp-1")]).with_adapter_set();
    f.event(OrderEventType::OrderPartiallyFilled, PARENT, dec!(1))
        .await;
    f.event(OrderEventType::OrderCancelled, PARENT, dec!(1))
        .await;

    f.register_exits();
    f.exits
        .process_buffered_fill(PARENT, f.adapter.as_ref())
        .await;

    assert_eq!(f.cancelled_on_position_close().await, ["sl-1", "tp-1"]);
}

/// As above, but the cancel event omits the filled quantity.
#[tokio::test]
async fn buffered_fill_wins_over_a_cancel_that_reports_no_fill() {
    for cancel_after_registration in [false, true] {
        let f = Fixture::new(vec![accepted("sl-1"), accepted("tp-1")]).with_adapter_set();
        f.event(OrderEventType::OrderPartiallyFilled, PARENT, dec!(1))
            .await;
        if cancel_after_registration {
            f.register_exits();
        }
        f.event(OrderEventType::OrderCancelled, PARENT, dec!(0))
            .await;
        if !cancel_after_registration {
            f.register_exits();
        }
        f.exits
            .process_buffered_fill(PARENT, f.adapter.as_ref())
            .await;

        assert_eq!(f.cancelled_on_position_close().await, ["sl-1", "tp-1"]);
    }
}

/// The fill is buffered, and the position closes before the submit path gets to
/// replay it, because another symbol's fill is being handled.
#[tokio::test(start_paused = true)]
async fn buffered_fill_places_nothing_once_its_position_has_closed() {
    let f = Fixture::with_broker(
        MockTradingAdapter::new(PLATFORM).with_get_order_delay(Duration::from_millis(150)),
    )
    .with_adapter_set();
    let mut other = test_order_request();
    other.symbol = "MSFT".to_string();
    other.stop_loss = Some(dec!(50));
    f.exits.register("other", &other).expect("register exit");
    f.event(OrderEventType::OrderFilled, PARENT, dec!(2)).await;

    tokio::join!(
        f.event(OrderEventType::OrderFilled, "other", dec!(2)),
        async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            f.exits
                .cancel_for_position_close(SYMBOL, None, f.adapter.as_ref())
                .await;
        },
        async {
            tokio::time::sleep(Duration::from_millis(40)).await;
            f.register_exits();
            f.exits
                .process_buffered_fill(PARENT, f.adapter.as_ref())
                .await;
        }
    );

    let submitted = f.adapter.submitted_orders();
    assert_eq!(submitted.len(), 1, "only the other symbol's stop");
    assert_eq!(submitted[0].symbol, "MSFT");
}

#[tokio::test]
async fn parent_cancelled_while_disconnected_releases_its_waiting_exits() {
    let mut order = test_order();
    order.id = PARENT.to_string();
    order.symbol = SYMBOL.to_string();
    order.filled_quantity = dec!(0);
    order.status = OrderStatus::Cancelled;
    let f = Fixture::with_broker(MockTradingAdapter::new(PLATFORM).with_order(order.clone()))
        .with_adapter_set();
    f.register_exits();
    order.status = OrderStatus::Open;
    f.router
        .handle_order_event(OrderEventType::OrderCreated, &order, None)
        .await;

    f.router.reconcile_after_reconnect().await;

    assert_eq!(f.exits.pending_count(), 0);
}

/// A modify moved the exits to a replacement, and the disconnect hid how it ended.
/// Alpaca reports an order still waiting to be replaced as rejected.
#[tokio::test]
async fn reconnect_settles_the_exits_of_a_modified_parent() {
    use OrderStatus::{Cancelled, Open, Rejected};
    for (parent_status, replacement_status, on_parent, on_replacement) in [
        (Cancelled, Open, 0, 2),
        (Open, Rejected, 2, 0),
        (Cancelled, Rejected, 0, 0),
        (Rejected, Open, 2, 2),
    ] {
        let order = |id: &str, status| {
            let mut order = test_order();
            order.id = id.to_string();
            order.symbol = SYMBOL.to_string();
            order.status = status;
            order
        };
        let f = Fixture::with_broker(
            MockTradingAdapter::new(PLATFORM)
                .with_order(order(PARENT, parent_status))
                .with_order(order("replacement", replacement_status)),
        )
        .with_adapter_set();
        f.register_exits();
        let mut request = test_order_request();
        request.stop_loss = Some(dec!(90));
        request.take_profit = Some(dec!(120));
        f.exits
            .register("replacement", &request)
            .expect("register exits");
        f.exits.detach_replaced_exits(PARENT, "replacement").await;
        for id in [PARENT, "replacement"] {
            f.router
                .handle_order_event(OrderEventType::OrderCreated, &order(id, Open), None)
                .await;
        }

        f.router.reconcile_after_reconnect().await;

        let case = format!("parent {parent_status:?}, replacement {replacement_status:?}");
        assert_eq!(f.exits.waiting_exits(PARENT).len(), on_parent, "{case}");
        assert_eq!(
            f.exits.waiting_exits("replacement").len(),
            on_replacement,
            "{case}"
        );
    }
}
