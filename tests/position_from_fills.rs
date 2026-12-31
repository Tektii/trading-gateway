//! Positions derived from fill events.
//!
//! A broker reports an order's running filled total, not the size of each fill.
//! Where it sends no position size, the gateway works the position out from those
//! totals, and cancels the position's exits once it reaches zero. A miscount
//! therefore cancels a stop that is still needed, or leaves one behind.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use tektii_gateway_core::adapter::{BracketStrategy, TradingAdapter};
use tektii_gateway_core::error::GatewayError;
use tektii_gateway_core::events::router::EventRouter;
use tektii_gateway_core::exit_management::{ExitHandler, ExitHandling};
use tektii_gateway_core::models::{
    Order, OrderHandle, OrderStatus, OrderType, Position, PositionSide, Side, TradingPlatform,
};
use tektii_gateway_core::websocket::messages::{
    InternalTradingEvent, OrderContext, OrderEventType, PositionEventType, WsMessage,
};
use tektii_gateway_test_support::harness::{TestGateway, spawn_test_gateway_with_exit_management};
use tektii_gateway_test_support::mock_adapter::MockTradingAdapter;
use tektii_gateway_test_support::models::{test_order, test_order_request, test_position};
use tokio::sync::Semaphore;

const SYMBOL: &str = "BTCUSD";
/// A provider with one position per symbol, whose fills name none.
const NETTING: TradingPlatform = TradingPlatform::BinanceSpotTestnet;
/// A provider that can hold several positions in a symbol and names each.
const HEDGING: TradingPlatform = TradingPlatform::Tektii;

struct Fixture {
    gw: TestGateway,
    router: Arc<EventRouter>,
    adapter: Arc<MockTradingAdapter>,
}

impl Fixture {
    /// `order_ids` are the ids the broker gives accepted orders, in order.
    async fn new(platform: TradingPlatform, order_ids: &[&str]) -> Self {
        Self::with_adapter(MockTradingAdapter::new(platform), order_ids).await
    }

    async fn with_adapter(adapter: MockTradingAdapter, order_ids: &[&str]) -> Self {
        let platform = adapter.platform();
        let adapter = order_ids.iter().fold(
            adapter.with_bracket_strategy(BracketStrategy::PendingSlTp),
            |adapter, id| {
                adapter.with_submit_order_response(Ok(OrderHandle {
                    id: (*id).to_string(),
                    client_order_id: None,
                    correlation_id: None,
                    status: OrderStatus::Open,
                }))
            },
        );
        let adapter = Arc::new(adapter);
        let gw = spawn_test_gateway_with_exit_management(Arc::clone(&adapter)).await;
        let registry = gw.state.provider_registry();
        registry.spawn_position_synthesis_task();
        let router = registry
            .get_event_router(platform)
            .await
            .expect("router registered");
        Self {
            gw,
            router,
            adapter,
        }
    }

    /// Submit an order for 1 with a stop-loss.
    async fn submit(&self, side: &str) {
        self.submit_for(side, "1").await;
    }

    async fn submit_for(&self, side: &str, quantity: &str) {
        self.submit_in(SYMBOL, side, quantity).await;
    }

    async fn submit_in(&self, symbol: &str, side: &str, quantity: &str) {
        let stop = if side == "BUY" { "90" } else { "110" };
        let response = reqwest::Client::new()
            .post(format!("{}/orders", self.gw.base_url()))
            .json(&serde_json::json!({
                "symbol": symbol,
                "side": side,
                "order_type": "MARKET",
                "quantity": quantity,
                "stop_loss": stop,
            }))
            .send()
            .await
            .expect("submit request failed");
        assert_eq!(response.status(), 201);
    }

    /// Deliver a fill and wait until the position work it causes is done.
    async fn fill(&self, order: Order) {
        let before = self.router.position_events_processed();
        self.gw.inject_event(fill_event(order));
        // Not every fill changes a position, so running out of time is no failure.
        let _ = tokio::time::timeout(Duration::from_millis(300), async {
            while self.router.position_events_processed() == before {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
    }

    /// Deliver a position report from the provider itself.
    async fn report_position(&self, id: &str, side: PositionSide, quantity: Decimal) {
        let before = self.router.position_events_processed();
        self.gw.inject_event(WsMessage::Position {
            event: PositionEventType::PositionModified,
            position: Position {
                id: id.to_string(),
                symbol: SYMBOL.to_string(),
                side,
                quantity,
                ..test_position()
            },
            timestamp: Utc::now(),
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while self.router.position_events_processed() == before {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("position report was not processed");
    }

    /// The side and size of each stop sent to the broker so far.
    fn stops(&self) -> Vec<(Side, Decimal)> {
        self.adapter
            .submitted_orders()
            .iter()
            .filter(|order| order.order_type == OrderType::Stop)
            .map(|order| (order.side, order.quantity))
            .collect()
    }

    fn is_waiting_to_place_exits(&self, order_id: &str) -> bool {
        self.gw
            .state
            .exit_handler_registry()
            .get(&self.adapter.platform())
            .expect("exit handler registered")
            .has_pending_for_primary(order_id)
    }

    fn position(&self) -> Option<Decimal> {
        self.router
            .state_manager()
            .get_position_by_symbol(SYMBOL)
            .map(|p| p.quantity)
    }
}

/// An order for `total` of which `filled` is now done.
fn filled(id: &str, side: Side, filled: Decimal, total: Decimal) -> Order {
    Order {
        id: id.to_string(),
        symbol: SYMBOL.to_string(),
        side,
        quantity: total,
        filled_quantity: filled,
        remaining_quantity: total - filled,
        status: if filled < total {
            OrderStatus::PartiallyFilled
        } else {
            OrderStatus::Filled
        },
        ..test_order()
    }
}

fn on_position(position_id: &str, order: Order) -> Order {
    Order {
        position_id: Some(position_id.to_string()),
        ..order
    }
}

fn fill_event(order: Order) -> WsMessage {
    WsMessage::Order {
        event: if order.status == OrderStatus::Filled {
            OrderEventType::OrderFilled
        } else {
            OrderEventType::OrderPartiallyFilled
        },
        order,
        parent_order_id: None,
        timestamp: Utc::now(),
    }
}

#[tokio::test]
async fn an_order_filling_in_parts_is_counted_once() {
    let f = Fixture::new(NETTING, &[]).await;

    f.fill(filled("buy", Side::Buy, dec!(1), dec!(2))).await;
    assert_eq!(f.position(), Some(dec!(1)));

    f.fill(filled("buy", Side::Buy, dec!(2), dec!(2))).await;
    assert_eq!(f.position(), Some(dec!(2)));
}

#[tokio::test]
async fn stop_is_cancelled_when_a_position_filled_in_parts_closes() {
    let f = Fixture::new(NETTING, &["entry", "stop"]).await;
    f.submit("BUY").await;
    f.fill(filled("entry", Side::Buy, dec!(0.4), dec!(1))).await;
    f.fill(filled("entry", Side::Buy, dec!(1), dec!(1))).await;

    f.fill(filled("close", Side::Sell, dec!(1), dec!(1))).await;

    assert_eq!(f.position(), None);
    assert!(
        f.adapter.cancelled_orders().contains(&"stop".to_string()),
        "a stop left behind would open a new position"
    );
}

#[tokio::test]
async fn a_repeated_fill_event_is_not_counted_again() {
    let f = Fixture::new(NETTING, &[]).await;

    for total in [dec!(1), dec!(1), dec!(2), dec!(2)] {
        f.fill(filled("buy", Side::Buy, total, dec!(2))).await;
    }

    assert_eq!(f.position(), Some(dec!(2)));
}

/// Alpaca's events can carry the position size as well.
#[tokio::test]
async fn a_fill_reported_with_and_without_a_position_size_is_counted_once() {
    let f = Fixture::new(NETTING, &[]).await;
    let internal = f.gw.state.provider_registry().order_updates_sender();

    for (order, size) in [
        (filled("buy", Side::Buy, dec!(1), dec!(2)), dec!(1)),
        (filled("buy", Side::Buy, dec!(2), dec!(2)), dec!(2)),
    ] {
        internal
            .send(InternalTradingEvent::with_context(
                fill_event(order.clone()),
                OrderContext::new().with_position_qty(size),
                NETTING,
            ))
            .expect("synthesis task is listening");
        f.fill(order).await;
    }

    assert_eq!(f.position(), Some(dec!(2)));
}

#[tokio::test]
async fn closing_one_position_keeps_the_stop_of_another_in_the_symbol() {
    let f = Fixture::new(HEDGING, &["entry-1", "stop-1", "entry-2", "stop-2"]).await;
    for n in ["1", "2"] {
        let position = format!("pos-{n}");
        f.submit("BUY").await;
        let entry = filled(&format!("entry-{n}"), Side::Buy, dec!(1), dec!(1));
        f.fill(on_position(&position, entry)).await;
        f.report_position(&position, PositionSide::Long, dec!(1))
            .await;
    }

    let close = filled("close-1", Side::Sell, dec!(1), dec!(1));
    f.fill(on_position("pos-1", close)).await;

    assert_eq!(f.adapter.cancelled_orders(), ["stop-1"]);
}

#[tokio::test]
async fn opening_the_opposite_position_keeps_both_stops() {
    let f = Fixture::new(HEDGING, &["entry-1", "stop-1", "entry-2", "stop-2"]).await;
    f.submit("BUY").await;
    let long = filled("entry-1", Side::Buy, dec!(1), dec!(1));
    f.fill(on_position("pos-1", long)).await;

    f.submit("SELL").await;
    let short = filled("entry-2", Side::Sell, dec!(1), dec!(1));
    f.fill(on_position("pos-2", short)).await;

    assert!(f.adapter.cancelled_orders().is_empty());
}

/// The provider's own report of a position already includes the fill.
#[tokio::test]
async fn a_position_reported_before_its_fill_is_counted_once() {
    let f = Fixture::new(HEDGING, &["entry-1", "stop-1"]).await;
    f.submit("BUY").await;
    f.report_position("pos-1", PositionSide::Long, dec!(1))
        .await;
    let entry = filled("entry-1", Side::Buy, dec!(1), dec!(1));
    f.fill(on_position("pos-1", entry)).await;
    assert_eq!(f.position(), Some(dec!(1)));

    f.report_position("pos-1", PositionSide::Long, dec!(0))
        .await;
    let close = filled("close-1", Side::Sell, dec!(1), dec!(1));
    f.fill(on_position("pos-1", close)).await;

    assert_eq!(f.adapter.cancelled_orders(), ["stop-1"]);
}

/// A fill may arrive without a position id. It then belongs to the position tracked
/// for the symbol, whose size must be right for the next entry too.
#[tokio::test]
async fn a_close_that_names_no_position_cancels_the_stop() {
    let f = Fixture::new(HEDGING, &["entry-1", "stop-1", "entry-2", "stop-2"]).await;
    for n in ["1", "2"] {
        f.submit("BUY").await;
        let entry = filled(&format!("entry-{n}"), Side::Buy, dec!(1), dec!(1));
        f.fill(on_position("pos", entry)).await;
        f.report_position("pos", PositionSide::Long, dec!(1)).await;

        let close = filled(&format!("close-{n}"), Side::Sell, dec!(1), dec!(1));
        f.fill(close).await;
        f.report_position("pos", PositionSide::Long, dec!(0)).await;
    }

    assert_eq!(f.adapter.cancelled_orders(), ["stop-1", "stop-2"]);
}

/// With several positions in the symbol, only an opposite one can be what it closed.
#[tokio::test]
async fn an_unnamed_close_never_guesses_between_positions() {
    let f = Fixture::new(HEDGING, &["entry-1", "stop-1", "entry-2", "stop-2"]).await;
    for (n, side) in [("1", Side::Buy), ("2", Side::Sell)] {
        f.submit(if side == Side::Buy { "BUY" } else { "SELL" })
            .await;
        let entry = filled(&format!("entry-{n}"), side, dec!(1), dec!(1));
        f.fill(on_position(&format!("pos-{n}"), entry)).await;
    }
    let second_long = filled("entry-3", Side::Buy, dec!(1), dec!(1));
    f.fill(on_position("pos-3", second_long)).await;

    f.fill(filled("sell", Side::Sell, dec!(1), dec!(1))).await;
    assert!(f.adapter.cancelled_orders().is_empty(), "two longs");

    f.fill(filled("buy", Side::Buy, dec!(1), dec!(1))).await;
    assert_eq!(f.adapter.cancelled_orders(), ["stop-2"], "one short");
}

/// An exit whose order is not placed yet belongs to its entry's position too.
#[tokio::test]
async fn closing_one_position_keeps_an_exit_not_yet_placed_for_another() {
    // The entry's first fill is too small to place a stop for, or arrives before
    // the exit is registered.
    for (first_fill, registered_first) in [(dec!(0.0005), true), (dec!(0.5), false)] {
        let exits = ExitHandler::with_defaults(HEDGING);
        let adapter = MockTradingAdapter::new(HEDGING);
        let mut entry = test_order_request();
        entry.symbol = SYMBOL.to_string();
        entry.quantity = dec!(1);
        entry.stop_loss = Some(dec!(90));

        if registered_first {
            exits.register("entry-2", &entry).expect("register exit");
        }
        let pos_2 = Some("pos-2");
        exits
            .handle_fill("entry-2", first_fill, dec!(1), None, pos_2, &adapter)
            .await;
        if !registered_first {
            exits.register("entry-2", &entry).expect("register exit");
        }

        exits
            .cancel_for_position_close(SYMBOL, PositionSide::Long, Some("pos-1"), &adapter)
            .await;
        exits.process_buffered_fill("entry-2", &adapter).await;
        exits
            .handle_fill("entry-2", dec!(1), dec!(1), None, pos_2, &adapter)
            .await;

        let covered: Decimal = adapter.submitted_orders().iter().map(|o| o.quantity).sum();
        assert_eq!(covered, dec!(1), "first fill of {first_fill}");
    }
}

/// Both kinds of provider can net: one that names positions does so on every fill
/// except one that only closes.
#[tokio::test]
async fn reversing_a_position_swaps_its_stop_for_one_of_the_new_size() {
    for platform in [NETTING, HEDGING] {
        for new_size in [dec!(1), dec!(2)] {
            let f = Fixture::new(platform, &["entry", "stop", "reversal", "new-stop"]).await;
            f.submit("BUY").await;
            let entry = filled("entry", Side::Buy, dec!(1), dec!(1));
            f.fill(on_position("pos", entry)).await;

            let sold = new_size + dec!(1);
            f.submit_for("SELL", &sold.to_string()).await;
            let reversal = filled("reversal", Side::Sell, sold, sold);
            f.fill(on_position("pos", reversal)).await;

            let case = format!("{platform}, new size {new_size}");
            assert_eq!(f.adapter.cancelled_orders(), ["stop"], "{case}");
            assert_eq!(
                f.stops(),
                [(Side::Sell, dec!(1)), (Side::Buy, new_size)],
                "{case}"
            );
            let position = f.router.state_manager().get_position_by_symbol(SYMBOL);
            let position = position.expect("a position is left");
            assert_eq!(position.side, PositionSide::Short, "{case}");
            assert_eq!(position.quantity, new_size, "{case}");
        }
    }
}

/// The fill of a market order can arrive before the broker's answer to its submit.
#[tokio::test]
async fn an_order_that_only_closes_places_no_stop() {
    for platform in [NETTING, HEDGING] {
        for fill_first in [false, true] {
            let f = Fixture::new(platform, &["entry", "stop", "close"]).await;
            f.submit("BUY").await;
            let entry = filled("entry", Side::Buy, dec!(1), dec!(1));
            f.fill(on_position("pos", entry)).await;

            let close = filled("close", Side::Sell, dec!(1), dec!(1));
            if fill_first {
                f.fill(close).await;
                f.submit("SELL").await;
            } else {
                f.submit("SELL").await;
                f.fill(close).await;
            }

            let case = format!("{platform}, fill first: {fill_first}");
            assert_eq!(f.stops(), [(Side::Sell, dec!(1))], "{case}");
            assert_eq!(f.adapter.cancelled_orders(), ["stop"], "{case}");
            assert!(!f.is_waiting_to_place_exits("close"), "{case}");
        }
    }
}

/// The part that closes the old position gets no stop, the part that opens the new
/// one does.
#[tokio::test]
async fn a_reversal_that_fills_in_parts_protects_only_what_each_part_opens() {
    for platform in [NETTING, HEDGING] {
        let f = Fixture::new(platform, &["entry", "stop", "reversal", "new-stop"]).await;
        f.submit("BUY").await;
        let entry = filled("entry", Side::Buy, dec!(1), dec!(1));
        f.fill(on_position("pos", entry)).await;
        f.submit_for("SELL", "3").await;

        f.fill(filled("reversal", Side::Sell, dec!(1), dec!(3)))
            .await;
        assert_eq!(f.stops(), [(Side::Sell, dec!(1))], "{platform}");

        for total in [dec!(2), dec!(3)] {
            let reversal = filled("reversal", Side::Sell, total, dec!(3));
            f.fill(on_position("pos", reversal)).await;
        }

        assert_eq!(f.adapter.cancelled_orders(), ["stop"], "{platform}");
        assert_eq!(
            f.stops()[1..],
            [(Side::Buy, dec!(1)), (Side::Buy, dec!(1))],
            "{platform}"
        );
    }
}

/// The gateway does not know of a position opened without it seeing a fill. It then
/// takes the sale of it for a new short, and the next buy for the close of that.
#[tokio::test]
async fn an_entry_keeps_its_stop_when_the_gateway_miscounted_the_position() {
    let long = Position {
        symbol: SYMBOL.to_string(),
        side: PositionSide::Long,
        quantity: dec!(1),
        ..test_position()
    };
    let brokers = [
        MockTradingAdapter::new(NETTING).with_position(long),
        // One that cannot say what is held.
        MockTradingAdapter::new(NETTING)
            .with_get_positions_error(GatewayError::internal("unavailable")),
    ];
    for broker in brokers {
        let broker = broker.with_empty_account_first();
        let f = Fixture::with_adapter(broker, &["entry", "stop"]).await;
        f.fill(filled("old", Side::Sell, dec!(1), dec!(1))).await;

        f.submit("BUY").await;
        f.fill(filled("entry", Side::Buy, dec!(1), dec!(1))).await;

        assert_eq!(f.stops(), [(Side::Sell, dec!(1))]);
        assert!(f.adapter.cancelled_orders().is_empty());
    }
}

#[tokio::test]
async fn exits_are_released_when_the_rest_of_a_closing_order_is_cancelled() {
    let f = Fixture::new(NETTING, &["entry", "stop", "close"]).await;
    f.submit("BUY").await;
    f.fill(filled("entry", Side::Buy, dec!(1), dec!(1))).await;
    f.submit_for("SELL", "2").await;
    let partly = filled("close", Side::Sell, dec!(1), dec!(2));
    f.fill(partly.clone()).await;
    assert!(f.is_waiting_to_place_exits("close"));

    let cancelled = Order {
        status: OrderStatus::Cancelled,
        ..partly
    };
    f.router
        .handle_order_event(OrderEventType::OrderCancelled, &cancelled, None)
        .await;

    assert!(!f.is_waiting_to_place_exits("close"));
}

/// Fills missed during a disconnect are looked up in no particular order, and some
/// not at all. Only the broker can say whether the position closed.
#[tokio::test]
async fn a_reconnect_cancels_a_stop_only_if_the_broker_holds_no_position() {
    let long = Position {
        symbol: SYMBOL.to_string(),
        side: PositionSide::Long,
        quantity: dec!(1),
        ..test_position()
    };
    let sold = filled("sell", Side::Sell, dec!(1), dec!(1));
    let broker = || MockTradingAdapter::new(NETTING).with_order(sold.clone());
    let cases = [
        // Something the gateway did not see bought it back.
        ("held", broker().with_position(long), false),
        ("flat", broker(), true),
        (
            "unknown",
            broker().with_get_positions_error(GatewayError::internal("unavailable")),
            false,
        ),
    ];
    for (case, broker, is_cancelled) in cases {
        let broker = broker.with_empty_account_first();
        let f = Fixture::with_adapter(broker, &["entry", "stop"]).await;
        f.submit("BUY").await;
        f.fill(filled("entry", Side::Buy, dec!(1), dec!(1))).await;
        let waiting = Order {
            status: OrderStatus::Open,
            filled_quantity: dec!(0),
            ..sold.clone()
        };
        f.router
            .handle_order_event(OrderEventType::OrderCreated, &waiting, None)
            .await;

        f.router.reconcile_after_reconnect().await;

        let cancelled = f.adapter.cancelled_orders().contains(&"stop".to_string());
        assert_eq!(cancelled, is_cancelled, "{case}");
    }
}

/// A simulation reports every fill from the start of its run, so what it holds beyond
/// the gateway's count comes from fills still to be handled, not from missed ones.
#[tokio::test]
async fn in_a_simulation_a_close_gets_no_stop_for_what_the_next_order_opened() {
    let short = Position {
        symbol: SYMBOL.to_string(),
        side: PositionSide::Short,
        quantity: dec!(1),
        ..test_position()
    };
    let engine = MockTradingAdapter::new(HEDGING)
        .with_market_that_waits()
        .with_position(short);
    let f = Fixture::with_adapter(engine, &["entry", "stop", "close", "short", "new-stop"]).await;
    f.submit("BUY").await;
    let entry = filled("entry", Side::Buy, dec!(1), dec!(1));
    f.fill(on_position("pos", entry)).await;
    f.submit("SELL").await;
    f.submit("SELL").await;

    f.fill(filled("close", Side::Sell, dec!(1), dec!(1))).await;
    let opening = filled("short", Side::Sell, dec!(1), dec!(1));
    f.fill(on_position("pos", opening)).await;

    assert_eq!(f.stops(), [(Side::Sell, dec!(1)), (Side::Buy, dec!(1))]);
}

/// The size a provider sends with a fill is out of date once later fills are counted.
#[tokio::test]
async fn a_position_size_sent_with_a_fill_already_counted_is_ignored() {
    let f = Fixture::new(NETTING, &["entry", "stop", "reversal", "new-stop"]).await;
    f.submit("BUY").await;
    let entry = filled("entry", Side::Buy, dec!(1), dec!(1));
    f.fill(entry.clone()).await;
    f.submit_for("SELL", "2").await;
    f.fill(filled("reversal", Side::Sell, dec!(2), dec!(2)))
        .await;

    let internal = f.gw.state.provider_registry().order_updates_sender();
    internal
        .send(InternalTradingEvent::with_context(
            fill_event(entry),
            OrderContext::new().with_position_qty(dec!(1)),
            NETTING,
        ))
        .expect("synthesis task is listening");
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert_eq!(f.adapter.cancelled_orders(), ["stop"]);
}

/// A position from before the gateway connected, or that it found after a reconnect,
/// counts. Alpaca writes a crypto pair as BTC/USD on orders and BTCUSD on positions.
#[tokio::test]
async fn a_position_the_broker_already_held_keeps_the_stop_until_all_of_it_closes() {
    let held = Position {
        symbol: "BTCUSD".to_string(),
        side: PositionSide::Long,
        quantity: dec!(1),
        ..test_position()
    };
    let pair = |order: Order| Order {
        symbol: "BTC/USD".to_string(),
        ..order
    };
    for (case, ordered_as, reconnects) in [
        ("restart", "BTC/USD", false),
        ("reconnect", "BTC/USD", true),
        ("ordered as the position is written", "BTCUSD", false),
    ] {
        let broker = MockTradingAdapter::new(NETTING).with_position(held.clone());
        let f = Fixture::with_adapter(broker, &["entry", "stop"]).await;
        if reconnects {
            f.router.reconcile_after_reconnect().await;
        }
        f.submit_in(ordered_as, "BUY", "1").await;
        f.fill(pair(filled("entry", Side::Buy, dec!(1), dec!(1))))
            .await;

        f.fill(pair(filled("sell-1", Side::Sell, dec!(1), dec!(1))))
            .await;
        assert!(f.adapter.cancelled_orders().is_empty(), "{case}");
        assert_eq!(f.position(), Some(dec!(1)), "{case}");

        f.fill(pair(filled("sell-2", Side::Sell, dec!(1), dec!(1))))
            .await;
        assert_eq!(f.adapter.cancelled_orders(), ["stop"], "{case}");
        assert_eq!(f.position(), None, "{case}");
    }
}

fn long(quantity: Decimal) -> Position {
    Position {
        symbol: SYMBOL.to_string(),
        side: PositionSide::Long,
        quantity,
        ..test_position()
    }
}

/// Wait until the first `count` fills have changed the position.
async fn positions_changed(f: &Fixture, count: u64) {
    tokio::time::timeout(Duration::from_secs(60), async {
        while f.router.position_events_processed() < count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("fills were not processed");
}

/// The broker's stream is open before it is asked what it holds, so its answer can
/// already include a fill that the stream brings too.
#[tokio::test]
async fn a_fill_during_the_first_load_is_counted_once() {
    let broker = || MockTradingAdapter::new(NETTING);
    let bought = filled("order", Side::Buy, dec!(1), dec!(1));
    let sold = filled("order", Side::Sell, dec!(1), dec!(1));
    let partly = filled("order", Side::Buy, dec!(4), dec!(10));
    let unfilled = Order {
        status: OrderStatus::Open,
        ..filled("order", Side::Buy, dec!(0), dec!(10))
    };
    let cases = [
        (
            "opened",
            broker().with_position(long(dec!(1))),
            bought.clone(),
            Some(dec!(1)),
        ),
        ("closed what was held", broker(), sold, None),
        (
            "part of an order listed before it",
            broker().with_order(unfilled).with_position(long(dec!(4))),
            partly.clone(),
            Some(dec!(4)),
        ),
        (
            "part of an order listed after it",
            broker()
                .with_order(partly.clone())
                .with_position(long(dec!(4))),
            partly,
            Some(dec!(4)),
        ),
        (
            "the first answer came before it",
            broker()
                .with_empty_account_first()
                .with_position(long(dec!(1))),
            bought,
            Some(dec!(1)),
        ),
    ];
    for (case, broker, fill, expected) in cases {
        let gate = Arc::new(Semaphore::new(0));
        let f = Fixture::with_adapter(broker.with_position_gate(Arc::clone(&gate)), &[]).await;
        while f.adapter.order_listings() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        f.gw.inject_event(fill_event(fill));
        gate.add_permits(1);
        positions_changed(&f, 1).await;

        assert_eq!(f.position(), expected, "{case}");
    }
}

#[tokio::test]
async fn a_trade_opened_and_closed_during_the_first_load_leaves_no_stop() {
    let gate = Arc::new(Semaphore::new(0));
    let broker = MockTradingAdapter::new(NETTING).with_position_gate(Arc::clone(&gate));
    let f = Fixture::with_adapter(broker, &["entry", "stop"]).await;
    f.submit("BUY").await;
    for (id, side) in [("entry", Side::Buy), ("close", Side::Sell)] {
        f.gw.inject_event(fill_event(filled(id, side, dec!(1), dec!(1))));
    }
    gate.add_permits(1);
    positions_changed(&f, 2).await;

    assert_eq!(f.position(), None);
    assert_eq!(f.adapter.cancelled_orders(), ["stop"]);
}

/// Alpaca takes its crypto fee from the coins bought, so the broker holds less than was
/// filled. The stop covers what is held, and goes when that is sold.
#[tokio::test]
async fn an_entry_that_fills_during_the_first_load_gets_a_stop_for_what_the_fee_left() {
    let gate = Arc::new(Semaphore::new(0));
    let broker = MockTradingAdapter::new(NETTING)
        .with_position_gate(Arc::clone(&gate))
        .with_position(long(dec!(0.9975)));
    let f = Fixture::with_adapter(broker, &["entry", "stop"]).await;
    f.submit("BUY").await;
    f.gw.inject_event(fill_event(filled("entry", Side::Buy, dec!(1), dec!(1))));
    gate.add_permits(1);
    positions_changed(&f, 1).await;

    assert_eq!(f.stops(), [(Side::Sell, dec!(0.9975))]);
    assert!(f.adapter.cancelled_orders().is_empty());

    f.fill(filled("close", Side::Sell, dec!(0.9975), dec!(0.9975)))
        .await;
    assert_eq!(f.position(), None);
    assert_eq!(f.adapter.cancelled_orders(), ["stop"]);
}

/// The fee can take a fill just under the smallest quantity that gets an exit. What was
/// filled decides, or the position would go without one and nobody would hear.
#[tokio::test]
async fn a_fee_does_not_make_a_fill_too_small_for_a_stop() {
    let bought = |filled_qty, total| filled("entry", Side::Buy, filled_qty, total);
    let cases = [
        (
            "smallest fill",
            "0.001",
            vec![(bought(dec!(0.001), dec!(0.001)), dec!(0.0009975))],
            vec![dec!(0.0009975)],
        ),
        (
            "smallest last part",
            "0.0025",
            vec![
                (bought(dec!(0.0015), dec!(0.0025)), dec!(0.00149625)),
                (bought(dec!(0.0025), dec!(0.0025)), dec!(0.00249375)),
            ],
            vec![dec!(0.00149625), dec!(0.0009975)],
        ),
        (
            "too small without the fee",
            "0.0009",
            vec![(bought(dec!(0.0009), dec!(0.0009)), dec!(0.00089775))],
            vec![],
        ),
        (
            "too small because most of it closed a position",
            "0.0015",
            vec![
                (
                    filled("short", Side::Sell, dec!(0.001), dec!(0.001)),
                    dec!(-0.001),
                ),
                (bought(dec!(0.0015), dec!(0.0015)), dec!(0.0005)),
            ],
            vec![],
        ),
    ];
    for (case, quantity, fills, expected) in cases {
        let f = Fixture::new(NETTING, &["entry", "stop-1", "stop-2"]).await;
        f.submit_for("BUY", quantity).await;
        for (order, held) in fills {
            let event = if order.status == OrderStatus::Filled {
                OrderEventType::OrderFilled
            } else {
                OrderEventType::OrderPartiallyFilled
            };
            f.router
                .handle_order_event_with_position(event, &order, None, Some(held))
                .await;
        }

        let stops: Vec<_> = f.stops().into_iter().map(|(_, size)| size).collect();
        assert_eq!(stops, expected, "{case}");
    }
}

#[tokio::test]
async fn a_first_load_that_fails_is_tried_again() {
    let gate = Arc::new(Semaphore::new(0));
    let broker = MockTradingAdapter::new(NETTING)
        .with_position_gate(Arc::clone(&gate))
        .with_position(long(dec!(1)))
        .with_get_positions_error(GatewayError::internal("unavailable"));
    let f = Fixture::with_adapter(broker, &[]).await;

    f.gw.inject_event(fill_event(filled("sell", Side::Sell, dec!(0.4), dec!(0.4))));
    gate.add_permits(1);
    positions_changed(&f, 1).await;

    // The broker's answer came after the fill, so it is what is left.
    assert_eq!(f.position(), Some(dec!(1)));
}

/// Fills still have to get their exits, and strategies their prices.
#[tokio::test(start_paused = true)]
async fn a_broker_that_never_answers_the_first_load_does_not_hold_up_fills() {
    let gate = Arc::new(Semaphore::new(0));
    let broker = MockTradingAdapter::new(NETTING).with_position_gate(gate);
    let f = Fixture::with_adapter(broker, &[]).await;

    f.gw.inject_event(fill_event(filled("buy", Side::Buy, dec!(1), dec!(1))));
    positions_changed(&f, 1).await;

    assert_eq!(f.position(), Some(dec!(1)));
}
