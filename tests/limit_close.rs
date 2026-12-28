//! A limit close that is still waiting when its position goes must be cancelled.
//!
//! It is an ordinary limit order at the broker. Left there, it could fill later
//! and open a position nobody asked for.

use std::sync::Arc;
use std::time::Duration;

use rust_decimal_macros::dec;
use tokio::sync::broadcast;

use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::error::GatewayError;
use tektii_gateway_core::events::router::EventRouter;
use tektii_gateway_core::exit_management::ExitHandler;
use tektii_gateway_core::limit_close::new_client_order_id;
use tektii_gateway_core::models::{
    Order, OrderStatus, OrderType, Position, PositionSide, Side, TradingPlatform,
};
use tektii_gateway_core::state::StateManager;
use tektii_gateway_core::websocket::messages::OrderEventType;
use tektii_gateway_test_support::harness::{
    TestGateway, spawn_test_gateway_with_adapter, spawn_test_gateway_with_exit_management,
};
use tektii_gateway_test_support::mock_adapter::MockTradingAdapter;
use tektii_gateway_test_support::models::{test_order, test_position};

const PLATFORM: TradingPlatform = TradingPlatform::AlpacaPaper;

fn waiting_sell(id: &str, symbol: &str) -> Order {
    Order {
        id: id.to_string(),
        client_order_id: Some(new_client_order_id()),
        symbol: symbol.to_string(),
        side: Side::Sell,
        order_type: OrderType::Limit,
        status: OrderStatus::Open,
        ..test_order()
    }
}

fn position(symbol: &str, side: PositionSide) -> Position {
    Position {
        symbol: symbol.to_string(),
        side,
        ..test_position()
    }
}

/// A broker with a limit close waiting to sell AAPL, and no positions.
fn broker() -> MockTradingAdapter {
    MockTradingAdapter::new(PLATFORM)
        .with_limit_close()
        .with_order(waiting_sell("close-1", "AAPL"))
}

fn router_for(adapter: &Arc<MockTradingAdapter>) -> EventRouter {
    let router = EventRouter::new(
        Arc::new(StateManager::new()),
        Arc::new(ExitHandler::with_defaults(PLATFORM)),
        broadcast::channel(16).0,
        PLATFORM,
    );
    let as_trait = Arc::clone(adapter) as Arc<dyn TradingAdapter>;
    assert!(router.set_adapter(as_trait).is_ok());
    router
}

/// Deliver the fill of a stop-loss, then let every look for orphans finish.
async fn cancelled_after_a_stop_fills(adapter: MockTradingAdapter) -> Vec<String> {
    cancelled_after(adapter, OrderEventType::OrderFilled, OrderStatus::Filled).await
}

async fn cancelled_after(
    adapter: MockTradingAdapter,
    event: OrderEventType,
    status: OrderStatus,
) -> Vec<String> {
    let adapter = Arc::new(adapter);
    let stop = Order {
        id: "stop-1".to_string(),
        side: Side::Sell,
        status,
        filled_quantity: dec!(1),
        ..test_order()
    };
    router_for(&adapter)
        .handle_order_event(event, &stop, None)
        .await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    adapter.cancelled_orders()
}

/// What is left must cover the order, or the rest of it opens a position the
/// other way. Two orders cannot both count on the same shares.
#[tokio::test(start_paused = true)]
async fn a_limit_close_for_more_than_is_left_of_the_position_is_cancelled() {
    let now = chrono::Utc::now();
    let sized = |id: &str, remaining, age| Order {
        created_at: now - Duration::from_secs(age),
        quantity: dec!(10),
        filled_quantity: dec!(10) - remaining,
        remaining_quantity: remaining,
        ..waiting_sell(id, "AAPL")
    };
    let adapter = MockTradingAdapter::new(PLATFORM)
        .with_limit_close()
        .with_order(sized("oldest", dec!(4), 30))
        .with_order(sized("fits-too", dec!(2), 20))
        .with_order(sized("too-many", dec!(2), 10))
        .with_position(Position {
            quantity: dec!(7),
            ..position("AAPL", PositionSide::Long)
        });

    let cancelled = cancelled_after_a_stop_fills(adapter).await;
    assert!(!cancelled.is_empty());
    assert!(cancelled.iter().all(|id| id == "too-many"), "{cancelled:?}");
}

/// An order can fill in many parts, and each look costs the broker a request.
#[tokio::test(start_paused = true)]
async fn orphans_are_looked_for_when_an_order_ends_not_at_each_partial_fill() {
    let partial = OrderEventType::OrderPartiallyFilled;
    let cancelled = cancelled_after(broker(), partial, OrderStatus::PartiallyFilled).await;
    assert!(cancelled.is_empty(), "cancelled: {cancelled:?}");

    let ended = OrderEventType::OrderCancelled;
    let cancelled = cancelled_after(broker(), ended, OrderStatus::Cancelled).await;
    assert!(cancelled.contains(&"close-1".to_string()));
}

#[tokio::test(start_paused = true)]
async fn a_waiting_limit_close_is_cancelled_when_a_stop_closes_the_position() {
    let cancelled = cancelled_after_a_stop_fills(broker()).await;
    assert!(cancelled.contains(&"close-1".to_string()));
}

#[tokio::test(start_paused = true)]
async fn a_waiting_limit_close_is_cancelled_when_the_position_changes_direction() {
    let flipped = broker().with_position(position("AAPL", PositionSide::Short));
    let cancelled = cancelled_after_a_stop_fills(flipped).await;
    assert!(cancelled.contains(&"close-1".to_string()));
}

/// Two trades on one symbol and side are listed as one position. A limit close
/// for the first must not wait on to close the second.
#[tokio::test(start_paused = true)]
async fn a_limit_close_for_one_of_two_trades_is_cancelled_when_that_trade_closes() {
    let for_trade = |id: &str, trade: &str| Order {
        position_id: Some(trade.to_string()),
        ..waiting_sell(id, "AAPL")
    };
    let whole_side = position("AAPL", PositionSide::Long);
    let adapter = MockTradingAdapter::new(PLATFORM)
        .with_limit_close()
        .with_order(for_trade("for-closed-trade", "trade-1"))
        .with_order(Order {
            symbol: "MSFT".to_string(),
            ..for_trade("for-open-position", "MSFT_LONG")
        })
        .with_position(Position {
            id: "AAPL_LONG".to_string(),
            ..whole_side
        })
        .with_position(Position {
            id: "MSFT_LONG".to_string(),
            ..position("MSFT", PositionSide::Long)
        });

    let cancelled = cancelled_after_a_stop_fills(adapter).await;
    assert!(!cancelled.is_empty());
    assert!(
        cancelled.iter().all(|id| id == "for-closed-trade"),
        "{cancelled:?}"
    );
}

/// A simulation moves on as soon as the strategy acknowledges the fill, and its
/// next price could fill a limit close that is still waiting.
#[tokio::test(start_paused = true)]
async fn in_a_simulation_the_cancel_comes_before_the_strategy_sees_the_fill() {
    let adapter = Arc::new(
        broker()
            .with_market_that_waits()
            .with_get_order_delay(Duration::from_millis(100)),
    );
    let router = router_for(&adapter);
    let mut strategy = router.broadcaster().subscribe();
    let seen_with_fill = tokio::spawn({
        let adapter = Arc::clone(&adapter);
        async move {
            strategy.recv().await.unwrap();
            adapter.cancelled_orders()
        }
    });
    let stop = Order {
        id: "stop-1".to_string(),
        status: OrderStatus::Filled,
        filled_quantity: dec!(1),
        ..test_order()
    };
    router
        .handle_order_event(OrderEventType::OrderFilled, &stop, None)
        .await;

    assert_eq!(seen_with_fill.await.unwrap(), ["close-1"]);
}

/// The strategy must not be held up by the later looks, which wait seconds.
#[tokio::test(start_paused = true)]
async fn in_a_simulation_a_failed_cancel_is_tried_again_without_holding_the_fill() {
    let refused = Err(GatewayError::ProviderUnavailable {
        message: "connection reset".to_string(),
    });
    let adapter = broker()
        .with_market_that_waits()
        .with_cancel_order_response("close-1", refused);
    let adapter = Arc::new(adapter);
    let started = tokio::time::Instant::now();
    router_for(&adapter)
        .handle_order_event(
            OrderEventType::OrderFilled,
            &Order {
                status: OrderStatus::Filled,
                filled_quantity: dec!(1),
                ..test_order()
            },
            None,
        )
        .await;
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(adapter.cancelled_orders(), ["close-1"]);

    tokio::time::sleep(Duration::from_secs(10)).await;
    assert!(adapter.cancelled_orders().len() > 1);
}

/// Where each trade is a position of its own, an order must be checked against
/// the one it names, not against another on the same symbol and side.
#[tokio::test(start_paused = true)]
async fn limit_closes_for_two_positions_on_one_side_are_checked_separately() {
    let now = chrono::Utc::now();
    let closing = |position: &str, quantity, age| Order {
        position_id: Some(position.to_string()),
        quantity,
        remaining_quantity: quantity,
        created_at: now - Duration::from_secs(age),
        ..waiting_sell(&format!("close-{position}"), "AAPL")
    };
    let held = |id: &str, quantity| Position {
        id: id.to_string(),
        quantity,
        ..position("AAPL", PositionSide::Long)
    };
    let adapter = MockTradingAdapter::new(PLATFORM)
        .with_limit_close()
        .with_order(closing("small", dec!(5), 20))
        .with_order(closing("large", dec!(10), 10))
        .with_position(held("large", dec!(10)))
        .with_position(held("small", dec!(5)));

    let cancelled = cancelled_after_a_stop_fills(adapter).await;
    assert!(cancelled.is_empty(), "cancelled: {cancelled:?}");
}

#[tokio::test(start_paused = true)]
async fn a_failed_cancel_of_an_orphaned_limit_close_is_tried_again() {
    let refused = Err(GatewayError::ProviderUnavailable {
        message: "connection reset".to_string(),
    });
    let adapter = broker().with_cancel_order_response("close-1", refused);
    let cancelled = cancelled_after_a_stop_fills(adapter).await;
    assert!(cancelled.len() > 1, "cancelled: {cancelled:?}");
}

#[tokio::test(start_paused = true)]
async fn orders_that_are_not_orphaned_limit_closes_are_left_alone() {
    let own_order = Order {
        client_order_id: Some("my-order".to_string()),
        ..waiting_sell("own-1", "MSFT")
    };
    let adapter = MockTradingAdapter::new(PLATFORM)
        .with_limit_close()
        .with_order(own_order)
        .with_order(waiting_sell("close-1", "AAPL"))
        .with_position(position("AAPL", PositionSide::Long))
        // Alpaca spells a pair one way on orders and another on positions.
        .with_order(waiting_sell("close-2", "BTC/USD"))
        .with_position(position("BTCUSD", PositionSide::Long));

    let cancelled = cancelled_after_a_stop_fills(adapter).await;
    assert!(cancelled.is_empty(), "cancelled: {cancelled:?}");
}

/// The broker may have placed the order even though the submit failed, and may
/// list it only a moment later.
#[tokio::test]
async fn a_failed_limit_close_is_looked_for_even_when_not_listed_at_once() {
    let adapter = Arc::new(
        broker()
            .with_empty_order_listing_first()
            .with_close_position_response(
                "AAPL_position",
                Err(GatewayError::ProviderUnavailable {
                    message: "unavailable".to_string(),
                }),
            ),
    );
    let gateway = spawn_test_gateway_with_adapter(Arc::clone(&adapter)).await;

    let response = close_at_limit(&gateway).await;

    assert_eq!(response.status(), 503);
    assert_cancels_close_1(&adapter).await;
}

#[tokio::test]
async fn a_reconnect_that_cannot_read_positions_still_looks_for_orphans() {
    let refused = GatewayError::ProviderUnavailable {
        message: "unavailable".to_string(),
    };
    let adapter = Arc::new(broker().with_get_positions_error(refused));
    router_for(&adapter).reconcile_after_reconnect().await;
    assert_cancels_close_1(&adapter).await;
}

#[tokio::test]
async fn a_limit_close_orphaned_during_a_disconnect_is_cancelled_on_reconnect() {
    let adapter = Arc::new(broker());
    router_for(&adapter).reconcile_after_reconnect().await;
    assert_cancels_close_1(&adapter).await;
}

async fn close_at_limit(gateway: &TestGateway) -> reqwest::Response {
    reqwest::Client::new()
        .delete(format!("{}/positions/AAPL_position", gateway.base_url()))
        .json(&serde_json::json!({"order_type": "LIMIT", "limit_price": "160"}))
        .send()
        .await
        .unwrap()
}

async fn assert_cancels_close_1(adapter: &MockTradingAdapter) {
    for _ in 0..100 {
        if adapter.cancelled_orders().contains(&"close-1".to_string()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the orphaned limit close was not cancelled");
}

/// The position can close between the gateway reading it and the order landing.
/// Its fill has then already been handled, so nothing else would look again.
#[tokio::test]
async fn a_limit_close_that_lands_after_its_position_closed_is_cancelled() {
    let adapter = Arc::new(broker());
    let gateway: TestGateway = spawn_test_gateway_with_adapter(Arc::clone(&adapter)).await;

    let response = close_at_limit(&gateway).await;

    assert_eq!(response.status(), 200);
    assert_cancels_close_1(&adapter).await;
}

#[tokio::test]
async fn a_limit_close_orphaned_while_the_gateway_was_down_is_cancelled_at_startup() {
    let adapter = Arc::new(broker());
    let _gateway = spawn_test_gateway_with_exit_management(Arc::clone(&adapter)).await;
    assert_cancels_close_1(&adapter).await;
}
