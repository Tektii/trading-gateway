//! A strategy must be told when the broker refuses an exit for insufficient
//! balance or as a wash trade: until another fill arrives nothing tries again.

use std::sync::Arc;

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
use tektii_gateway_core::websocket::messages::{OrderEventType, WsErrorCode, WsMessage};
use tektii_gateway_test_support::mock_adapter::MockTradingAdapter;
use tektii_gateway_test_support::models::{test_order, test_order_request};

const PLATFORM: TradingPlatform = TradingPlatform::AlpacaPaper;
const SYMBOL: &str = "BTCUSD";
const PARENT: &str = "parent-1";
const SL_ID: &str = "exit:sl:parent-1";

const REFUSALS: [&str; 2] = [
    "insufficient balance for BTC (requested: 2, available: 1.9)",
    "potential wash trade detected",
];

fn refused(reason: &str) -> GatewayResult<OrderHandle> {
    Err(GatewayError::OrderRejected {
        reason: reason.to_string(),
        reject_code: None,
        details: None,
    })
}

fn accepted(id: &str) -> GatewayResult<OrderHandle> {
    Ok(OrderHandle {
        id: id.to_string(),
        client_order_id: None,
        correlation_id: None,
        status: OrderStatus::Open,
    })
}

fn refusing(reason: &str) -> MockTradingAdapter {
    MockTradingAdapter::new(PLATFORM).with_submit_order_response(refused(reason))
}

struct Fixture {
    router: EventRouter,
    exits: Arc<ExitHandler>,
    events: broadcast::Receiver<WsMessage>,
}

impl Fixture {
    /// A parent order for 2 with a stop-loss waiting for it to fill. A single
    /// counted failure opens the circuit breaker.
    fn new(adapter: MockTradingAdapter) -> Self {
        let exits = Arc::new(ExitHandler::new(
            PLATFORM,
            ExitHandlerConfig {
                circuit_breaker_threshold: 1,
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
                .set_adapter(Arc::new(adapter) as Arc<dyn TradingAdapter>)
                .is_ok()
        );
        Self {
            router,
            exits,
            events,
        }
    }

    async fn fill_parent(&self, event: OrderEventType, filled: Decimal) {
        let order = Order {
            id: PARENT.to_string(),
            symbol: SYMBOL.to_string(),
            quantity: dec!(2),
            filled_quantity: filled,
            ..test_order()
        };
        self.router.handle_order_event(event, &order, None).await;
    }

    /// The gateway works out position events from the quantity left after each fill.
    async fn position_after_fill(&self, quantity: Decimal) {
        let order = Order {
            symbol: SYMBOL.to_string(),
            ..test_order()
        };
        self.router
            .synthesize_position_from_fill(&order, quantity)
            .await;
    }

    /// The stop-loss orders live at the broker: id and quantity.
    fn placed(&self) -> Vec<(String, Decimal)> {
        let status = self.exits.get_status(SL_ID).expect("exit is tracked");
        status
            .actual_orders()
            .iter()
            .map(|order| (order.order_id.clone(), order.quantity))
            .collect()
    }

    /// The failed exits of each `PositionUnprotected` sent since the last call.
    fn alerts(&mut self) -> Vec<serde_json::Value> {
        std::iter::from_fn(|| self.events.try_recv().ok())
            .filter_map(|message| match message {
                WsMessage::Error {
                    code: WsErrorCode::PositionUnprotected,
                    details,
                    ..
                } => Some(details.expect("alert carries details")["failed_exits"].clone()),
                _ => None,
            })
            .collect()
    }
}

#[tokio::test]
async fn refusal_on_a_full_fill_alerts_the_strategy_and_fails_the_exit() {
    for reason in REFUSALS {
        let mut f = Fixture::new(refusing(reason));

        f.fill_parent(OrderEventType::OrderFilled, dec!(2)).await;

        let alerts = f.alerts();
        assert_eq!(alerts.len(), 1, "{reason}");
        assert_eq!(alerts[0][0]["type"], "StopLoss", "{reason}");
        let error = alerts[0][0]["error"].as_str().expect("error text");
        assert!(error.contains(reason), "{error}");
        let status = f.exits.get_status(SL_ID);
        assert!(
            matches!(status, Some(ExitEntryStatus::Failed { .. })),
            "{reason}: {status:?}"
        );
        assert!(!f.exits.is_circuit_breaker_open().await, "{reason}");
    }
}

/// The rest of the entry may never fill, so the alert cannot wait for it. The exit
/// itself still can: the next fill places it for the whole quantity.
#[tokio::test]
async fn refusal_on_a_partial_fill_alerts_the_strategy_and_is_retried_on_the_next_fill() {
    for reason in REFUSALS {
        let mut f = Fixture::new(refusing(reason).with_submit_order_response(accepted("sl-1")));

        f.fill_parent(OrderEventType::OrderPartiallyFilled, dec!(1))
            .await;
        assert_eq!(f.alerts().len(), 1, "{reason}");
        assert_eq!(f.exits.get_status(SL_ID), Some(ExitEntryStatus::Pending));

        f.fill_parent(OrderEventType::OrderFilled, dec!(2)).await;
        assert!(f.alerts().is_empty(), "{reason}");
        let status = f.exits.get_status(SL_ID).expect("exit is tracked");
        let orders = status.actual_orders();
        assert_eq!(orders.len(), 1, "{reason}");
        assert_eq!(orders[0].order_id, "sl-1", "{reason}");
        assert_eq!(orders[0].quantity, dec!(2), "{reason}");
    }
}

/// Alpaca takes its crypto fee out of the coins bought, so the account holds slightly
/// less than was filled and refuses an exit for all of it. The figures are those of a
/// 0.25% fee, and the refusals are worded as Alpaca words them.
#[tokio::test]
async fn exit_covers_what_the_fee_left_of_a_fill() {
    let mut f = Fixture::new(
        refusing("insufficient balance for BTC (requested: 2, available: 1.995)")
            .with_submit_order_response(accepted("sl-1")),
    );

    f.fill_parent(OrderEventType::OrderFilled, dec!(2)).await;

    assert!(f.alerts().is_empty());
    assert_eq!(f.placed(), [("sl-1".to_string(), dec!(1.995))]);
}

/// The last part can be small next to the fee on the whole fill.
#[tokio::test]
async fn exit_covers_what_the_fee_left_of_a_fill_in_parts() {
    let mut f = Fixture::new(
        refusing("insufficient balance for BTC (requested: 1.9, available: 1.89525)")
            .with_submit_order_response(accepted("sl-1"))
            .with_submit_order_response(refused(
                "insufficient balance for BTC (requested: 0.10475, available: 0.09975)",
            ))
            .with_submit_order_response(accepted("sl-2")),
    );

    f.fill_parent(OrderEventType::OrderPartiallyFilled, dec!(1.9))
        .await;
    f.fill_parent(OrderEventType::OrderFilled, dec!(2)).await;

    assert!(f.alerts().is_empty());
    assert_eq!(
        f.placed(),
        [
            ("sl-1".to_string(), dec!(1.89525)),
            ("sl-2".to_string(), dec!(0.09975)),
        ]
    );
}

/// An order can finish at the broker while the exit for its first part is being placed.
/// The coins are then all covered before its last fill is handled, and what that fill
/// still asks for is the fee.
#[tokio::test]
async fn exits_that_already_cover_everything_are_not_reported_when_the_last_part_is_refused() {
    let mut f = Fixture::new(
        MockTradingAdapter::new(PLATFORM)
            .with_submit_order_response(accepted("sl-1"))
            .with_submit_order_response(refused(
                "insufficient balance for BTC (requested: 0.998, available: 0.995)",
            ))
            .with_submit_order_response(accepted("sl-2"))
            .with_submit_order_response(refused(
                "insufficient balance for BTC (requested: 0.005, available: 0)",
            )),
    );

    f.fill_parent(OrderEventType::OrderPartiallyFilled, dec!(1))
        .await;
    f.fill_parent(OrderEventType::OrderPartiallyFilled, dec!(1.998))
        .await;
    f.fill_parent(OrderEventType::OrderFilled, dec!(2)).await;
    f.position_after_fill(dec!(2)).await;
    f.router.reconcile_after_reconnect().await;

    assert!(f.alerts().is_empty());
    let status = f.exits.get_status(SL_ID);
    assert!(
        matches!(status, Some(ExitEntryStatus::Placed { .. })),
        "{status:?}"
    );
    assert_eq!(
        f.placed(),
        [
            ("sl-1".to_string(), dec!(1)),
            ("sl-2".to_string(), dec!(0.995)),
        ]
    );
}

/// With both exits, the stop reserves every coin and the take-profit is refused with
/// none available. It has no order live, so the strategy must still hear.
#[tokio::test]
async fn an_exit_with_no_order_live_is_reported_when_nothing_is_available() {
    let mut f = Fixture::new(refusing(
        "insufficient balance for BTC (requested: 2, available: 0)",
    ));

    f.fill_parent(OrderEventType::OrderFilled, dec!(2)).await;

    assert_eq!(f.alerts().len(), 1);
    assert!(f.placed().is_empty());
}

/// Closing the position settles the exit: a reconnect must not then report the
/// closed position as unprotected. While the position is open it must.
#[tokio::test]
async fn reconnect_repeats_the_alert_only_while_the_position_is_open() {
    for reason in REFUSALS {
        for closed in [false, true] {
            let mut f = Fixture::new(refusing(reason));
            f.fill_parent(OrderEventType::OrderFilled, dec!(2)).await;
            f.position_after_fill(dec!(2)).await;
            if closed {
                f.position_after_fill(dec!(0)).await;
            }
            assert_eq!(f.alerts().len(), 1, "{reason}: the refusal itself");

            f.router.reconcile_after_reconnect().await;

            let repeated = f.alerts().len();
            assert_eq!(repeated, usize::from(!closed), "{reason}, closed: {closed}");
        }
    }
}
