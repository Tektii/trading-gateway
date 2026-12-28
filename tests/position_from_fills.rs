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
use tektii_gateway_core::adapter::BracketStrategy;
use tektii_gateway_core::events::router::EventRouter;
use tektii_gateway_core::exit_management::{ExitHandler, ExitHandling};
use tektii_gateway_core::models::{
    Order, OrderHandle, OrderStatus, Position, PositionSide, Side, TradingPlatform,
};
use tektii_gateway_core::websocket::messages::{
    InternalTradingEvent, OrderContext, OrderEventType, PositionEventType, WsMessage,
};
use tektii_gateway_test_support::harness::{TestGateway, spawn_test_gateway_with_exit_management};
use tektii_gateway_test_support::mock_adapter::MockTradingAdapter;
use tektii_gateway_test_support::models::{test_order, test_order_request, test_position};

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
        let adapter = order_ids.iter().fold(
            MockTradingAdapter::new(platform).with_bracket_strategy(BracketStrategy::PendingSlTp),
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

    /// Submit an order with a stop-loss.
    async fn submit(&self, side: &str) {
        let stop = if side == "BUY" { "90" } else { "110" };
        let response = reqwest::Client::new()
            .post(format!("{}/orders", self.gw.base_url()))
            .json(&serde_json::json!({
                "symbol": SYMBOL,
                "side": side,
                "order_type": "MARKET",
                "quantity": "1",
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
            .cancel_for_position_close(SYMBOL, Some("pos-1"), &adapter)
            .await;
        exits.process_buffered_fill("entry-2", &adapter).await;
        exits
            .handle_fill("entry-2", dec!(1), dec!(1), None, pos_2, &adapter)
            .await;

        let covered: Decimal = adapter.submitted_orders().iter().map(|o| o.quantity).sum();
        assert_eq!(covered, dec!(1), "first fill of {first_fill}");
    }
}
