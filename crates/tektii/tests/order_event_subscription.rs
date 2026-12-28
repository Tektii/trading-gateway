//! The gateway needs the engine's order events to place stop-losses and
//! take-profits, whatever the strategy subscribed to. A strategy that did not
//! subscribe to order events must not see them, and the engine, which waits for
//! every event to be acknowledged, must not be left waiting for one it never got.

mod helpers;

use std::sync::Arc;
use std::time::Duration;

use rust_decimal_macros::dec;
use tokio::sync::{broadcast, mpsc};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::config::ReconnectionConfig;
use tektii_gateway_core::correlation::CorrelationStore;
use tektii_gateway_core::events::router::EventRouter;
use tektii_gateway_core::exit_management::{ExitHandler, ExitHandling};
use tektii_gateway_core::models::{OrderRequest, TradingPlatform};
use tektii_gateway_core::state::StateManager;
use tektii_gateway_core::subscription::filter::SubscriptionFilter;
use tektii_gateway_core::websocket::connection::{WsConnection, WsConnectionManager};
use tektii_gateway_core::websocket::messages::{InstrumentSubscription, WsMessage};
use tektii_gateway_core::websocket::provider::WebSocketProvider;
use tektii_gateway_core::websocket::registry::ProviderRegistry;
use tektii_gateway_tektii::TektiiWebSocketProvider;
use tektii_gateway_test_support::mock_adapter::MockTradingAdapter;
use tektii_gateway_test_support::models::test_order_request;
use tektii_gateway_test_support::websocket::MockWsServer;
use tektii_protocol::rest::{OrderEventType, OrderStatus, Side};
use tektii_protocol::websocket::{ClientMessage, ServerMessage};

const PLATFORM: TradingPlatform = TradingPlatform::Tektii;
const SYMBOL: &str = "AAPL";
const ENTRY: &str = "entry-1";
const FILL_EVENT: &str = "event-fill";
const CANDLE_EVENT: &str = "event-candle";
const CLOSE_EVENT: &str = "event-close";
const POSITION: &str = "position-1";
/// How long the engine takes to answer a cancel.
const CANCEL_TIME: Duration = Duration::from_millis(50);
const WAIT: Duration = Duration::from_secs(2);
/// How long a channel must stay silent before nothing more is expected.
const QUIET: Duration = Duration::from_millis(300);

/// A gateway between an engine and one strategy, holding an entry order that
/// waits to fill with both a stop-loss and a take-profit.
struct Backtest {
    engine: MockWsServer,
    to_gateway: mpsc::UnboundedSender<String>,
    from_gateway: mpsc::UnboundedReceiver<String>,
    strategy: mpsc::Receiver<(WsMessage, Option<String>)>,
    adapter: Arc<MockTradingAdapter>,
    state: Arc<StateManager>,
    registry: ProviderRegistry,
}

impl Backtest {
    async fn start(subscriptions: &[(&str, &[&str])]) -> Self {
        let (engine, to_gateway, from_gateway) = MockWsServer::start().await;

        let exits = Arc::new(ExitHandler::with_defaults(PLATFORM));
        let entry = OrderRequest {
            symbol: SYMBOL.into(),
            quantity: dec!(10),
            stop_loss: Some(dec!(95)),
            take_profit: Some(dec!(110)),
            ..test_order_request()
        };
        exits.register(ENTRY, &entry).expect("register exits");

        let state = Arc::new(StateManager::new());
        let router = Arc::new(EventRouter::new(
            Arc::clone(&state),
            exits as Arc<dyn ExitHandling>,
            broadcast::channel(64).0,
            PLATFORM,
        ));
        let provider = TektiiWebSocketProvider::new(
            engine.url(),
            Arc::clone(&router),
            PLATFORM,
            CancellationToken::new(),
        );

        let subscriptions: Vec<_> = subscriptions
            .iter()
            .map(|(instrument, events)| {
                let events = events.iter().map(ToString::to_string).collect();
                InstrumentSubscription::new(PLATFORM, (*instrument).to_string(), events)
            })
            .collect();
        let connections = Arc::new(WsConnectionManager::new());
        let registry = ProviderRegistry::new(
            Arc::clone(&connections),
            SubscriptionFilter::new(&subscriptions),
            CancellationToken::new(),
            ReconnectionConfig::default(),
            Arc::new(CorrelationStore::new()),
        );
        registry.spawn_position_synthesis_task();
        let adapter =
            Arc::new(MockTradingAdapter::new(PLATFORM).with_cancel_order_delay(CANCEL_TIME));
        registry
            .register_event_router(
                PLATFORM,
                router,
                Arc::clone(&adapter) as Arc<dyn TradingAdapter>,
            )
            .await
            .expect("register router");

        let (to_strategy, strategy) = mpsc::channel(64);
        let connection = WsConnection::new(to_strategy, "127.0.0.1:1".parse().expect("address"));
        let id = connections.add_connection(connection).await;
        registry.register_strategy_connection(id).await;

        let stream = provider
            .connect(helpers::minimal_provider_config())
            .await
            .expect("connect to engine");
        let bridge = provider.ack_bridge().await.expect("bridge after connect");
        registry.set_tektii_ack_bridge(bridge).await;
        registry
            .register_provider(PLATFORM, Box::new(provider), stream, vec![], vec![])
            .await
            .expect("register provider");

        Self {
            engine,
            to_gateway,
            from_gateway,
            strategy,
            adapter,
            state,
            registry,
        }
    }

    fn emit(&self, event: &ServerMessage) {
        let json = serde_json::to_string(event).expect("serialize engine event");
        self.to_gateway.send(json).expect("engine is up");
    }

    fn fill_entry(&self) {
        self.fill(FILL_EVENT, ENTRY, Side::Buy);
    }

    fn fill(&self, event_id: &str, order_id: &str, side: Side) {
        let mut order = helpers::make_engine_order();
        order.id = order_id.to_string();
        order.symbol = SYMBOL.to_string();
        order.side = side;
        order.position_id = Some(POSITION.to_string());
        order.status = OrderStatus::Filled;
        order.filled_quantity = order.quantity;
        self.emit(&ServerMessage::order(
            event_id,
            OrderEventType::Filled,
            order,
        ));
    }

    fn emit_candle(&self) {
        self.emit(&ServerMessage::candle(
            CANDLE_EVENT,
            SYMBOL,
            "1m",
            1_775_001_720_000,
            dec!(100),
            dec!(101),
            dec!(99),
            dec!(100),
            100.0,
        ));
    }

    /// The event ids in the next acknowledgement the engine gets.
    async fn next_ack(&mut self) -> Vec<String> {
        let raw = timeout(WAIT, self.from_gateway.recv())
            .await
            .expect("the engine is still waiting for an acknowledgement")
            .expect("engine connection is open");
        match helpers::parse_client_message(&raw) {
            ClientMessage::EventAck {
                events_processed, ..
            } => events_processed,
            other => panic!("expected EventAck, got {other:?}"),
        }
    }

    async fn assert_engine_still_waits(&mut self) {
        let ack = timeout(QUIET, self.from_gateway.recv()).await;
        assert!(ack.is_err(), "acknowledged too early: {ack:?}");
    }

    /// The next message the strategy gets, and the engine event id on it.
    async fn next_message(&mut self) -> (WsMessage, Option<String>) {
        timeout(WAIT, self.strategy.recv())
            .await
            .expect("nothing reached the strategy")
            .expect("strategy connection is open")
    }
}

#[tokio::test]
async fn a_candles_only_strategy_gets_its_exits_but_no_order_events() {
    let mut backtest = Backtest::start(&[(SYMBOL, &["candle_1m"])]).await;

    backtest.fill_entry();

    // The engine moves on once it has the acknowledgement, so the exits must
    // already be there.
    assert_eq!(backtest.next_ack().await, [FILL_EVENT]);
    let exits = backtest.adapter.submitted_orders();
    assert_eq!(exits.len(), 2, "{exits:?}");
    assert!(exits.iter().any(|exit| exit.stop_price == Some(dec!(95))));
    assert!(exits.iter().any(|exit| exit.limit_price == Some(dec!(110))));

    // The candle is the first thing the strategy sees, and still waits for it.
    backtest.emit_candle();
    let (message, event_id) = backtest.next_message().await;
    assert!(matches!(message, WsMessage::Candle { .. }), "{message:?}");
    backtest.assert_engine_still_waits().await;
    let acked = [event_id.expect("engine event id")];
    backtest.registry.handle_strategy_ack(&acked).await;
    assert_eq!(backtest.next_ack().await, [CANDLE_EVENT]);

    backtest.engine.shutdown().await;
}

/// The engine's next price could fill an order that should be gone by then.
#[tokio::test]
async fn a_linked_order_is_cancelled_before_the_engine_moves_on() {
    let mut backtest = Backtest::start(&[(SYMBOL, &["candle_1m"])]).await;
    // What the adapter does when the strategy submits each order.
    backtest.state.add_to_oco_group("stop", "group-1");
    backtest.state.add_to_oco_group("target", "group-1");

    backtest.fill(CLOSE_EVENT, "stop", Side::Sell);

    assert_eq!(backtest.next_ack().await, [CLOSE_EVENT]);
    assert_eq!(backtest.adapter.cancelled_orders(), ["target"]);

    backtest.engine.shutdown().await;
}

#[tokio::test]
async fn the_exits_of_a_closed_position_are_cancelled_before_the_engine_moves_on() {
    let mut backtest = Backtest::start(&[(SYMBOL, &["candle_1m"])]).await;
    backtest.fill_entry();
    assert_eq!(backtest.next_ack().await, [FILL_EVENT]);

    backtest.fill(CLOSE_EVENT, "close-1", Side::Sell);

    assert_eq!(backtest.next_ack().await, [CLOSE_EVENT]);
    let cancelled = backtest.adapter.cancelled_orders();
    assert_eq!(cancelled.len(), 2, "{cancelled:?}");

    backtest.engine.shutdown().await;
}

/// One subscription to `order_update` asks for the order events of the whole run,
/// as it does at the engine.
#[tokio::test]
async fn a_strategy_that_subscribed_to_order_events_still_gets_and_paces_them() {
    let subscriptions: &[(&str, &[&str])] = &[
        (SYMBOL, &["candle_1m"]),
        ("MSFT", &["candle_1m", "order_update"]),
    ];
    let mut backtest = Backtest::start(subscriptions).await;

    backtest.fill_entry();

    let (message, event_id) = backtest.next_message().await;
    assert!(
        matches!(&message, WsMessage::Order { order, .. } if order.id == ENTRY),
        "{message:?}"
    );
    backtest.assert_engine_still_waits().await;
    let acked = [event_id.expect("engine event id")];
    backtest.registry.handle_strategy_ack(&acked).await;
    assert_eq!(backtest.next_ack().await, [FILL_EVENT]);

    backtest.engine.shutdown().await;
}
