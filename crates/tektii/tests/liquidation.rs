//! A liquidation closes a position without an order fill. The engine sends the closed
//! trade, then a position event with quantity 0, and waits for both to be acknowledged.
//! The exits must be gone before the strategy sees the event, as the engine's next price
//! could fill them.
//!
//! In hedging mode that event names the position. In netting mode it names one lot of the
//! symbol's position, which may stay open.

mod helpers;

use std::sync::Arc;
use std::time::Duration;

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::config::ReconnectionConfig;
use tektii_gateway_core::correlation::CorrelationStore;
use tektii_gateway_core::error::GatewayError;
use tektii_gateway_core::events::router::EventRouter;
use tektii_gateway_core::exit_management::{ExitHandler, ExitHandling};
use tektii_gateway_core::models::{
    OrderHandle, OrderRequest, OrderStatus, OrderType, Position, PositionSide, Side,
    TradingPlatform,
};
use tektii_gateway_core::state::StateManager;
use tektii_gateway_core::subscription::filter::SubscriptionFilter;
use tektii_gateway_core::websocket::connection::{WsConnection, WsConnectionManager};
use tektii_gateway_core::websocket::messages::{WsErrorCode, WsMessage};
use tektii_gateway_core::websocket::provider::WebSocketProvider;
use tektii_gateway_core::websocket::registry::ProviderRegistry;
use tektii_gateway_tektii::TektiiWebSocketProvider;
use tektii_gateway_test_support::mock_adapter::MockTradingAdapter;
use tektii_gateway_test_support::models::test_position;
use tektii_gateway_test_support::websocket::MockWsServer;
use tektii_protocol::rest as engine;
use tektii_protocol::websocket::ServerMessage;

const PLATFORM: TradingPlatform = TradingPlatform::Tektii;
const SYMBOL: &str = "AAPL";
/// The position id the engine uses for a symbol in netting mode.
const NET: &str = "pos-AAPL";
/// In place of an exit's id: the engine refuses the order.
const REFUSED: &str = "";

struct Backtest {
    engine: mpsc::UnboundedSender<String>,
    strategy: mpsc::Receiver<(WsMessage, Option<String>)>,
    adapter: Arc<MockTradingAdapter>,
    exits: Arc<ExitHandler>,
    last_received: Option<WsMessage>,
    _server: MockWsServer,
    _registry: ProviderRegistry,
}

impl Backtest {
    /// `exit_ids` are the ids the engine gives accepted exits, in order.
    async fn start(adapter: MockTradingAdapter, exit_ids: &[&str]) -> Self {
        let adapter = adapter.with_market_that_waits();
        let adapter = Arc::new(exit_ids.iter().fold(adapter, |adapter, id| {
            adapter.with_submit_order_response(if *id == REFUSED {
                Err(engine_error("exceeds position size"))
            } else {
                Ok(OrderHandle {
                    id: (*id).to_string(),
                    client_order_id: None,
                    correlation_id: None,
                    status: OrderStatus::Open,
                })
            })
        }));
        let (server, engine, _) = MockWsServer::start().await;
        let exits = Arc::new(ExitHandler::with_defaults(PLATFORM));
        let router = Arc::new(EventRouter::new(
            Arc::new(StateManager::new()),
            Arc::clone(&exits) as Arc<dyn ExitHandling>,
            broadcast::channel(64).0,
            PLATFORM,
        ));
        let provider = TektiiWebSocketProvider::new(
            server.url(),
            Arc::clone(&router),
            PLATFORM,
            CancellationToken::new(),
        );
        let connections = Arc::new(WsConnectionManager::new());
        let registry = ProviderRegistry::new(
            Arc::clone(&connections),
            SubscriptionFilter::new(&[]),
            CancellationToken::new(),
            ReconnectionConfig::default(),
            Arc::new(CorrelationStore::new()),
        );
        registry
            .register_event_router(
                PLATFORM,
                router,
                Arc::clone(&adapter) as Arc<dyn TradingAdapter>,
            )
            .await
            .expect("register router");
        let stream = provider
            .connect(helpers::minimal_provider_config())
            .await
            .expect("connect to engine");
        registry
            .register_provider(PLATFORM, Box::new(provider), stream, vec![], vec![])
            .await
            .expect("register provider");
        let (to_strategy, strategy) = mpsc::channel(64);
        let connection = WsConnection::new(to_strategy, "127.0.0.1:1".parse().expect("address"));
        let id = connections.add_connection(connection).await;
        registry.register_strategy_connection(id).await;
        Self {
            engine,
            strategy,
            adapter,
            exits,
            last_received: None,
            _server: server,
            _registry: registry,
        }
    }

    /// Send an engine event and wait until the strategy has it.
    async fn send(&mut self, event: ServerMessage) {
        let json = serde_json::to_string(&event).expect("serialize engine event");
        self.engine.send(json).expect("engine is up");
        let (message, _) = tokio::time::timeout(Duration::from_secs(2), self.strategy.recv())
            .await
            .expect("strategy receives the event")
            .expect("strategy is connected");
        self.last_received = Some(message);
    }

    /// What the gateway does when a buy or sell with a stop-loss is submitted.
    fn submit_with_stop(&self, order_id: &str, side: Side, quantity: Decimal, stop: Decimal) {
        let order = OrderRequest {
            stop_loss: Some(stop),
            ..OrderRequest::market(SYMBOL, side, quantity)
        };
        self.exits.register(order_id, &order).expect("register");
    }

    async fn fill(
        &mut self,
        order_id: &str,
        side: engine::Side,
        filled: Decimal,
        total: Decimal,
        position_id: &str,
    ) {
        let (event, status) = if filled < total {
            (
                engine::OrderEventType::PartialFill,
                engine::OrderStatus::PartiallyFilled,
            )
        } else {
            (engine::OrderEventType::Filled, engine::OrderStatus::Filled)
        };
        let order = engine::Order {
            id: order_id.to_string(),
            side,
            quantity: total,
            filled_quantity: filled,
            status,
            position_id: Some(position_id.to_string()),
            ..helpers::make_engine_order()
        };
        let id = format!("{order_id}-{filled}");
        self.send(ServerMessage::order(id, event, order)).await;
    }

    /// Buy with a stop-loss, filled at once.
    async fn buy(&mut self, order_id: &str, quantity: Decimal, stop: Decimal, position_id: &str) {
        self.submit_with_stop(order_id, Side::Buy, quantity, stop);
        self.fill(order_id, engine::Side::Buy, quantity, quantity, position_id)
            .await;
    }

    /// Liquidate a long trade of 1 that `order_id` opened, leaving `held` in the symbol.
    async fn liquidate(
        &mut self,
        trade_id: &str,
        order_id: &str,
        position_id: &str,
        held: Vec<Position>,
    ) {
        self.adapter.set_positions(held);
        let trade = engine::Trade {
            id: trade_id.to_string(),
            order_id: order_id.to_string(),
            position_id: Some(position_id.to_string()),
            quantity: dec!(1),
            realized_pnl: Some(dec!(-5)),
            ..helpers::make_engine_trade()
        };
        self.send(ServerMessage::trade(format!("trade-{trade_id}"), trade))
            .await;
        let closed = engine::Position {
            id: trade_id.to_string(),
            quantity: Decimal::ZERO,
            ..helpers::make_engine_position()
        };
        self.send(ServerMessage::position(format!("pos-{trade_id}"), closed))
            .await;
    }

    /// The side, size and price of each stop sent to the engine so far.
    fn stops(&self) -> Vec<(Side, Decimal, Option<Decimal>)> {
        self.adapter
            .submitted_orders()
            .iter()
            .filter(|order| order.order_type == OrderType::Stop)
            .map(|order| (order.side, order.quantity, order.stop_price))
            .collect()
    }
}

fn engine_error(message: &str) -> GatewayError {
    GatewayError::ProviderError {
        message: message.to_string(),
        provider: None,
        source: None,
    }
}

fn long(id: &str, quantity: Decimal) -> Position {
    Position {
        id: id.to_string(),
        symbol: SYMBOL.to_string(),
        side: PositionSide::Long,
        quantity,
        ..test_position()
    }
}

#[tokio::test]
async fn a_liquidated_position_loses_its_stop_and_only_that() {
    let engine = MockTradingAdapter::new(PLATFORM);
    let mut run = Backtest::start(engine, &["stop-1", "stop-2"]).await;
    run.buy("order-1", dec!(1), dec!(90), "trade-1").await;
    run.buy("order-2", dec!(1), dec!(80), "trade-2").await;

    let held = vec![long("trade-2", dec!(1))];
    run.liquidate("trade-1", "order-1", "trade-1", held).await;

    assert_eq!(run.adapter.cancelled_orders(), ["stop-1"]);
}

#[tokio::test]
async fn a_net_position_liquidated_to_nothing_loses_its_stop() {
    let engine = MockTradingAdapter::new(PLATFORM);
    let mut run = Backtest::start(engine, &["stop-1", "new-stop"]).await;
    run.buy("order-1", dec!(1), dec!(90), NET).await;

    run.liquidate("trade-1", "order-1", NET, vec![]).await;
    assert_eq!(run.adapter.cancelled_orders(), ["stop-1"]);

    // The next sale opens a short. Counted against the liquidated long, it would look
    // like a close, and get no stop.
    run.submit_with_stop("order-2", Side::Sell, dec!(1), dec!(110));
    run.fill("order-2", engine::Side::Sell, dec!(1), dec!(1), NET)
        .await;
    assert_eq!(
        run.stops()[1..],
        [(Side::Buy, dec!(1), Some(dec!(110)))],
        "the new position's own stop"
    );
    assert_eq!(run.adapter.cancelled_orders(), ["stop-1"]);
}

/// The engine closes the lots with the largest loss first, so any of them can go.
#[tokio::test]
async fn a_liquidated_lot_takes_its_own_stop_and_leaves_the_others() {
    let engine = MockTradingAdapter::new(PLATFORM);
    let mut run = Backtest::start(engine, &["stop-1", "stop-2", "stop-3"]).await;
    run.buy("order-1", dec!(1), dec!(80), NET).await;
    run.buy("order-2", dec!(1), dec!(90), NET).await;
    run.buy("order-3", dec!(1), dec!(85), NET).await;

    // Both are gone by the time the first event is sent.
    let held = vec![long(NET, dec!(1))];
    run.liquidate("trade-2", "order-2", NET, held.clone()).await;
    assert_eq!(run.adapter.cancelled_orders(), ["stop-2"]);
    run.liquidate("trade-3", "order-3", NET, held).await;
    assert_eq!(run.adapter.cancelled_orders(), ["stop-2", "stop-3"]);

    run.liquidate("trade-1", "order-1", NET, vec![]).await;
    assert_eq!(
        run.adapter.cancelled_orders(),
        ["stop-2", "stop-3", "stop-1"]
    );
}

/// Otherwise its stop would go on to close the other order's lot.
#[tokio::test]
async fn a_liquidated_lot_loses_its_stop_when_another_lot_has_none() {
    let engine = MockTradingAdapter::new(PLATFORM);
    let mut run = Backtest::start(engine, &["stop-2"]).await;
    run.fill("order-1", engine::Side::Buy, dec!(1), dec!(1), NET)
        .await;
    run.buy("order-2", dec!(1), dec!(90), NET).await;

    let held = vec![long(NET, dec!(1))];
    run.liquidate("trade-2", "order-2", NET, held).await;

    assert_eq!(run.adapter.cancelled_orders(), ["stop-2"]);
}

/// Every lot is closed before the first event, so the size left says nothing about one.
#[tokio::test]
async fn each_lot_liquidated_together_loses_only_its_own_share_of_the_stops() {
    let engine = MockTradingAdapter::new(PLATFORM);
    let stops = ["stop-1", "stop-2a", "stop-2b", "stop-3"];
    let mut run = Backtest::start(engine, &stops).await;
    run.buy("order-1", dec!(1), dec!(80), NET).await;
    run.submit_with_stop("order-2", Side::Buy, dec!(2), dec!(90));
    for filled in [dec!(1), dec!(2)] {
        run.fill("order-2", engine::Side::Buy, filled, dec!(2), NET)
            .await;
    }
    run.buy("order-3", dec!(1), dec!(85), NET).await;

    let held = vec![long(NET, dec!(2))];
    run.liquidate("trade-2a", "order-2", NET, held.clone())
        .await;
    run.liquidate("trade-3", "order-3", NET, held).await;

    assert_eq!(run.adapter.cancelled_orders(), ["stop-2a", "stop-3"]);
}

/// Buy 4 in parts of 3 and 1, each with its own lot and stop. Sell 1 of the first, and
/// have the second liquidated.
async fn liquidate_the_second_part(run: &mut Backtest) {
    run.submit_with_stop("order-1", Side::Buy, dec!(4), dec!(90));
    for filled in [dec!(3), dec!(4)] {
        run.fill("order-1", engine::Side::Buy, filled, dec!(4), NET)
            .await;
    }
    run.fill("sale", engine::Side::Sell, dec!(1), dec!(1), NET)
        .await;
    let held = vec![long(NET, dec!(2))];
    run.liquidate("trade-2", "order-1", NET, held).await;
}

#[tokio::test]
async fn a_stop_for_more_than_is_left_is_resized() {
    let engine = MockTradingAdapter::new(PLATFORM);
    let mut run = Backtest::start(engine, &["stop-3", "stop-1", "resized"]).await;

    liquidate_the_second_part(&mut run).await;

    assert_eq!(run.adapter.cancelled_orders(), ["stop-3"]);
    let stop = |quantity| (Side::Sell, quantity, Some(dec!(90)));
    assert_eq!(run.stops(), [stop(dec!(3)), stop(dec!(1)), stop(dec!(1))]);
}

#[tokio::test]
async fn the_strategy_is_told_when_a_resized_stop_is_refused() {
    let engine = MockTradingAdapter::new(PLATFORM);
    // The second refusal is of the attempt to put the stop back.
    let exits = ["stop-3", "stop-1", REFUSED, REFUSED];
    let mut run = Backtest::start(engine, &exits).await;

    liquidate_the_second_part(&mut run).await;

    // The alert comes before the position event, which is therefore still waiting.
    let alert = run.last_received.take().expect("an event was received");
    let WsMessage::Error { code, details, .. } = alert else {
        panic!("expected an alert, got {alert:?}");
    };
    assert_eq!(code, WsErrorCode::PositionUnprotected);
    assert_eq!(details.expect("details")["order_id"], "order-1");
}

/// The event alone does not say whether the symbol is closed.
#[tokio::test]
async fn nothing_is_cancelled_while_the_positions_cannot_be_read() {
    let engine =
        MockTradingAdapter::new(PLATFORM).with_get_positions_error(engine_error("no answer"));
    let mut run = Backtest::start(engine, &["stop-1"]).await;
    run.buy("order-1", dec!(1), dec!(90), NET).await;

    let held = vec![long(NET, dec!(1))];
    run.liquidate("trade-0", "order-0", NET, held).await;

    assert!(run.adapter.cancelled_orders().is_empty());
}

#[tokio::test]
async fn a_lot_whose_positions_read_failed_is_settled_at_the_next_event() {
    let engine =
        MockTradingAdapter::new(PLATFORM).with_get_positions_error(engine_error("no answer"));
    let mut run = Backtest::start(engine, &["stop-1", "stop-2", "stop-3"]).await;
    run.buy("order-1", dec!(1), dec!(80), NET).await;
    run.buy("order-2", dec!(1), dec!(90), NET).await;
    run.buy("order-3", dec!(1), dec!(85), NET).await;

    let held = vec![long(NET, dec!(1))];
    run.liquidate("trade-2", "order-2", NET, held.clone()).await;
    run.liquidate("trade-3", "order-3", NET, held).await;

    assert_eq!(run.adapter.cancelled_orders(), ["stop-2", "stop-3"]);
}
