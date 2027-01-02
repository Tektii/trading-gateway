//! What a strategy is told, and what the gateway protects, when orders changed while
//! the broker was disconnected.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use chrono::Utc;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use tokio::sync::{Semaphore, broadcast, mpsc};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use tektii_gateway_core::adapter::{AdapterRegistry, BracketStrategy, TradingAdapter};
use tektii_gateway_core::api::extractors::ValidatedJson;
use tektii_gateway_core::api::routes;
use tektii_gateway_core::api::state::GatewayState;
use tektii_gateway_core::config::ReconnectionConfig;
use tektii_gateway_core::correlation::CorrelationStore;
use tektii_gateway_core::error::{GatewayError, GatewayResult};
use tektii_gateway_core::events::router::EventRouter;
use tektii_gateway_core::exit_management::{ExitHandler, ExitHandlerRegistry, ExitHandling};
use tektii_gateway_core::models::{
    Order, OrderHandle, OrderRequest, OrderStatus, Position, Side, TradingPlatform,
};
use tektii_gateway_core::state::StateManager;
use tektii_gateway_core::subscription::filter::SubscriptionFilter;
use tektii_gateway_core::websocket::connection::{WsConnection, WsConnectionManager};
use tektii_gateway_core::websocket::messages::{
    ConnectionEventType, InstrumentSubscription, OrderEventType, WsErrorCode, WsMessage,
};
use tektii_gateway_core::websocket::provider::{ProviderEvent, ProviderStream};
use tektii_gateway_core::websocket::registry::ProviderRegistry;
use tektii_gateway_test_support::mock_adapter::MockTradingAdapter;
use tektii_gateway_test_support::mock_provider::MockWebSocketProvider;
use tektii_gateway_test_support::models::{
    test_order, test_order_request, test_position, test_quote,
};

const PLATFORM: TradingPlatform = TradingPlatform::AlpacaPaper;
const SYMBOL: &str = "BTCUSD";
const ENTRY: &str = "entry-1";

/// How long the stream must stay silent before nothing more is expected.
const QUIET: Duration = Duration::from_millis(200);

fn order(id: &str, status: OrderStatus, filled: Decimal) -> Order {
    Order {
        id: id.to_string(),
        symbol: SYMBOL.to_string(),
        side: Side::Buy,
        quantity: dec!(10),
        filled_quantity: filled,
        remaining_quantity: dec!(10) - filled,
        status,
        ..test_order()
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

fn subscription(event: &str) -> InstrumentSubscription {
    InstrumentSubscription {
        platform: PLATFORM,
        instrument: SYMBOL.to_string(),
        events: vec![event.to_string()],
    }
}

/// A gateway with a strategy and a broker stream that reconnects when it drops.
struct Fixture {
    strategy: mpsc::Receiver<(WsMessage, Option<String>)>,
    stream: Option<mpsc::UnboundedSender<ProviderEvent>>,
    next_stream: mpsc::UnboundedSender<ProviderEvent>,
    router: Arc<EventRouter>,
    exits: Arc<ExitHandler>,
    adapter: Arc<MockTradingAdapter>,
    correlation: Arc<CorrelationStore>,
    state: GatewayState,
}

impl Fixture {
    /// `adapter` holds the orders as the broker reports them after the disconnect.
    async fn new(adapter: MockTradingAdapter, subscriptions: &[InstrumentSubscription]) -> Self {
        Self::start(adapter.with_empty_account_first(), subscriptions, false).await
    }

    /// `submit_first` submits an entry before the broker's stream first connects.
    async fn start(
        adapter: MockTradingAdapter,
        subscriptions: &[InstrumentSubscription],
        submit_first: bool,
    ) -> Self {
        let adapter = Arc::new(adapter);
        let exits = Arc::new(ExitHandler::with_defaults(PLATFORM));
        let router = Arc::new(EventRouter::new(
            Arc::new(StateManager::new()),
            Arc::clone(&exits) as Arc<dyn ExitHandling>,
            // As in production, nothing listens to the router's own channel.
            broadcast::channel(64).0,
            PLATFORM,
        ));
        let connections = Arc::new(WsConnectionManager::new());
        let correlation = Arc::new(CorrelationStore::new());
        let registry = Arc::new(ProviderRegistry::new(
            Arc::clone(&connections),
            SubscriptionFilter::new(subscriptions),
            CancellationToken::new(),
            ReconnectionConfig {
                initial_backoff: Duration::from_millis(1),
                max_backoff: Duration::from_millis(10),
                max_retry_duration: Duration::from_secs(1),
            },
            Arc::clone(&correlation),
        ));
        registry
            .register_event_router(
                PLATFORM,
                Arc::clone(&router),
                Arc::clone(&adapter) as Arc<dyn TradingAdapter>,
            )
            .await
            .expect("register router");

        let (tx, strategy) = mpsc::channel(1024);
        let connection = WsConnection::new(tx, "127.0.0.1:9999".parse().unwrap());
        let id = connection.id;
        connections.add_connection(connection).await;
        registry.register_strategy_connection(id).await;

        let exit_registry = ExitHandlerRegistry::new();
        exit_registry.register(PLATFORM, Arc::clone(&exits));
        let state = GatewayState::new(
            AdapterRegistry::new(Arc::clone(&adapter) as Arc<dyn TradingAdapter>, PLATFORM),
            connections,
            Arc::clone(&registry),
            Arc::new(exit_registry),
            Arc::clone(&correlation),
            None,
        );
        if submit_first {
            submit(state.clone()).await;
        }

        let provider = MockWebSocketProvider::new(true);
        let (next_stream, reconnected) = MockWebSocketProvider::make_event_stream();
        provider.push_reconnect_result(Ok(reconnected));
        let (stream, events) = MockWebSocketProvider::make_event_stream();
        registry
            .register_provider(PLATFORM, Box::new(provider), events, vec![], vec![])
            .await
            .expect("register provider");

        Self {
            strategy,
            stream: Some(stream),
            next_stream,
            router,
            exits,
            adapter,
            correlation,
            state,
        }
    }

    /// An order the gateway saw open before the disconnect.
    async fn track(&self, id: &str) {
        let open = order(id, OrderStatus::Open, dec!(0));
        self.router
            .handle_order_event(OrderEventType::OrderCreated, &open, None)
            .await;
        self.correlation.store(id, &format!("correlation-{id}"));
    }

    fn register_stop(&self) {
        let mut request = test_order_request();
        request.symbol = SYMBOL.to_string();
        request.quantity = dec!(10);
        request.stop_loss = Some(dec!(40000));
        self.exits.register(ENTRY, &request).expect("register stop");
    }

    /// Submit an entry with a stop-loss, as `POST /orders` does.
    async fn submit(&self) {
        submit(self.state.clone()).await;
    }

    /// Drop the broker stream, and return what the strategy was sent up to
    /// `BROKER_RECONNECTED`.
    async fn reconnect(&mut self) -> Vec<WsMessage> {
        self.stream = None;
        let mut received = Vec::new();
        loop {
            let (message, _) = timeout(Duration::from_secs(5), self.strategy.recv())
                .await
                .expect("timed out before BROKER_RECONNECTED")
                .expect("strategy channel closed");
            match message {
                WsMessage::Connection {
                    event: ConnectionEventType::BrokerDisconnected,
                    ..
                } => {}
                WsMessage::Connection {
                    event: ConnectionEventType::BrokerReconnected,
                    ..
                } => return received,
                other => received.push(other),
            }
        }
    }

    /// Send an event on the new stream, and return what else the strategy gets.
    async fn after_reconnect(&mut self, events: Vec<(OrderEventType, Order)>) -> Vec<WsMessage> {
        for (event, order) in events {
            let message = WsMessage::Order {
                event,
                order,
                parent_order_id: None,
                timestamp: Utc::now(),
            };
            self.next_stream.send(message.into()).expect("stream open");
        }
        let mut received = Vec::new();
        while let Ok(Some((message, _))) = timeout(QUIET, self.strategy.recv()).await {
            received.push(message);
        }
        received
    }
}

async fn submit(state: GatewayState) {
    let request = OrderRequest {
        stop_loss: Some(dec!(40000)),
        ..OrderRequest::market(SYMBOL, Side::Buy, dec!(10))
    };
    let submitted = routes::submit_order(State(state), ValidatedJson(request)).await;
    assert!(submitted.is_ok(), "the broker accepts the order");
}

/// The event, status and filled quantity of each order event.
fn order_events(messages: &[WsMessage]) -> Vec<(OrderEventType, OrderStatus, Decimal)> {
    messages
        .iter()
        .map(|message| match message {
            WsMessage::Order { event, order, .. } => (*event, order.status, order.filled_quantity),
            other => panic!("unexpected message {other:?}"),
        })
        .collect()
}

#[tokio::test]
async fn part_of_an_entry_that_filled_while_disconnected_gets_its_stop() {
    use OrderEventType::{
        OrderCancelled, OrderExpired, OrderFilled, OrderPartiallyFilled, OrderRejected,
    };
    for (status, ending) in [
        (OrderStatus::Cancelled, Some(OrderCancelled)),
        (OrderStatus::Rejected, Some(OrderRejected)),
        (OrderStatus::Expired, Some(OrderExpired)),
        (OrderStatus::PendingCancel, None),
        (OrderStatus::Pending, None),
        (OrderStatus::PartiallyFilled, None),
    ] {
        let broker = MockTradingAdapter::new(PLATFORM)
            .with_order(order(ENTRY, status, dec!(4)))
            .with_submit_order_response(accepted("stop-1"));
        let mut f = Fixture::new(broker, &[]).await;
        f.register_stop();
        f.track(ENTRY).await;

        let received = f.reconnect().await;

        let stops: Vec<_> = f
            .adapter
            .submitted_orders()
            .iter()
            .map(|stop| (stop.side, stop.quantity))
            .collect();
        assert_eq!(stops, [(Side::Sell, dec!(4))], "{status:?}");

        // The fill came before the order ended, so it is reported as it was then.
        let fill_status = if ending.is_some() {
            OrderStatus::PartiallyFilled
        } else {
            status
        };
        let mut expected = vec![(OrderPartiallyFilled, fill_status, dec!(4))];
        expected.extend(ending.map(|event| (event, status, dec!(4))));
        assert_eq!(order_events(&received), expected, "{status:?}");
        assert!(expected.iter().all(|(event, ..)| *event != OrderFilled));
    }
}

/// A fill the strategy was told of before the disconnect is not reported again.
#[tokio::test]
async fn an_ending_without_a_new_fill_is_reported_alone() {
    let broker = MockTradingAdapter::new(PLATFORM)
        .with_order(order(ENTRY, OrderStatus::Cancelled, dec!(4)))
        .with_submit_order_response(accepted("stop-1"));
    let mut f = Fixture::new(broker, &[]).await;
    f.register_stop();
    f.track(ENTRY).await;
    let partial = order(ENTRY, OrderStatus::PartiallyFilled, dec!(4));
    f.router
        .handle_order_event(OrderEventType::OrderPartiallyFilled, &partial, None)
        .await;

    let received = f.reconnect().await;

    assert_eq!(
        order_events(&received),
        [(
            OrderEventType::OrderCancelled,
            OrderStatus::Cancelled,
            dec!(4)
        )]
    );
    assert_eq!(f.adapter.submitted_orders().len(), 1);
}

#[tokio::test]
async fn missed_events_carry_the_ids_that_live_ones_do() {
    let stop_filled = Order {
        side: Side::Sell,
        ..order("stop-1", OrderStatus::Filled, dec!(10))
    };
    let broker = MockTradingAdapter::new(PLATFORM)
        .with_order(stop_filled)
        .with_submit_order_response(accepted("stop-1"));
    let mut f = Fixture::new(broker, &[]).await;
    f.register_stop();
    let filled = order(ENTRY, OrderStatus::Filled, dec!(10));
    f.router
        .handle_order_event(OrderEventType::OrderFilled, &filled, None)
        .await;
    f.track("stop-1").await;

    let received = f.reconnect().await;

    let [
        WsMessage::Order {
            event: OrderEventType::OrderFilled,
            order,
            parent_order_id,
            ..
        },
    ] = received.as_slice()
    else {
        panic!("expected one fill, got {received:?}");
    };
    assert_eq!(order.id, "stop-1");
    assert_eq!(order.correlation_id.as_deref(), Some("correlation-stop-1"));
    assert_eq!(order.parent_order_id.as_deref(), Some(ENTRY));
    assert_eq!(parent_order_id.as_deref(), Some(ENTRY));
    assert_eq!(f.correlation.get("stop-1"), None, "the order has ended");
}

#[tokio::test]
async fn missed_events_follow_the_subscriptions() {
    for (subscribed, expected) in [("order_update", 1), ("quote", 0)] {
        let broker = MockTradingAdapter::new(PLATFORM).with_order(order(
            ENTRY,
            OrderStatus::Filled,
            dec!(10),
        ));
        let mut f = Fixture::new(broker, &[subscription(subscribed)]).await;
        f.track(ENTRY).await;

        let received = f.reconnect().await;

        assert_eq!(received.len(), expected, "{subscribed}: {received:?}");
    }
}

/// The gateway does not guess what happened to the order. If the broker's stream then
/// tells, the strategy gets that event as it would any other.
#[tokio::test]
async fn an_order_whose_fate_is_unknown_is_reported_as_unknown() {
    let broker = || MockTradingAdapter::new(PLATFORM);
    let unavailable = GatewayError::ProviderUnavailable {
        message: "connection reset".to_string(),
    };
    for (case, broker) in [
        ("gone", broker()),
        ("lookup failed", broker().with_get_order_error(unavailable)),
        (
            "filled by an unknown amount",
            broker().with_order(order(ENTRY, OrderStatus::Filled, dec!(0))),
        ),
    ] {
        let mut f = Fixture::new(broker, &[]).await;
        f.track(ENTRY).await;

        let received = f.reconnect().await;

        let [
            WsMessage::Error {
                code: WsErrorCode::InternalError,
                details: Some(details),
                ..
            },
        ] = received.as_slice()
        else {
            panic!("{case}: expected one error, got {received:?}");
        };
        assert_eq!(
            *details,
            serde_json::json!({
                "order_id": ENTRY,
                "symbol": SYMBOL,
                "correlation_id": format!("correlation-{ENTRY}"),
                "parent_order_id": null,
                "last_known_filled_quantity": "0",
            }),
            "{case}"
        );

        let filled = order(ENTRY, OrderStatus::Filled, dec!(10));
        let received = f
            .after_reconnect(vec![(OrderEventType::OrderFilled, filled)])
            .await;
        let [WsMessage::Order { order, .. }] = received.as_slice() else {
            panic!("{case}: expected the fill, got {received:?}");
        };
        assert_eq!(order.filled_quantity, dec!(10), "{case}");
        assert_eq!(
            order.correlation_id,
            Some(format!("correlation-{ENTRY}")),
            "{case}"
        );
    }
}

/// The gateway gives up on the rest of its checks, but it did see the fill.
#[tokio::test]
async fn missed_events_are_sent_when_the_state_sync_fails() {
    let broker = MockTradingAdapter::new(PLATFORM)
        .with_order(order(ENTRY, OrderStatus::Filled, dec!(10)))
        .with_get_orders_error(GatewayError::ProviderUnavailable {
            message: "connection reset".to_string(),
        });
    let mut f = Fixture::new(broker, &[]).await;
    f.track(ENTRY).await;

    let received = f.reconnect().await;

    assert_eq!(
        order_events(&received),
        [(OrderEventType::OrderFilled, OrderStatus::Filled, dec!(10))]
    );
}

/// The new stream is open before the orders are looked up, so it can bring a change
/// that the lookup found as well.
#[tokio::test]
async fn an_event_found_by_the_lookup_is_not_repeated_from_the_new_stream() {
    use OrderEventType::{OrderCancelled, OrderFilled, OrderPartiallyFilled};
    let broker = MockTradingAdapter::new(PLATFORM)
        .with_order(order(ENTRY, OrderStatus::Cancelled, dec!(4)))
        .with_order(order("other", OrderStatus::PartiallyFilled, dec!(4)));
    let mut f = Fixture::new(broker, &[]).await;
    f.track(ENTRY).await;
    f.track("other").await;
    assert_eq!(f.reconnect().await.len(), 3);

    let partly = |id: &str, filled| order(id, OrderStatus::PartiallyFilled, filled);
    let received = f
        .after_reconnect(vec![
            (OrderPartiallyFilled, partly(ENTRY, dec!(3))),
            (OrderPartiallyFilled, partly(ENTRY, dec!(4))),
            (
                OrderCancelled,
                order(ENTRY, OrderStatus::Cancelled, dec!(0)),
            ),
            (OrderPartiallyFilled, partly("other", dec!(4))),
            (OrderPartiallyFilled, partly("other", dec!(7))),
            (OrderFilled, order("other", OrderStatus::Filled, dec!(10))),
        ])
        .await;

    assert_eq!(
        order_events(&received),
        [
            (OrderPartiallyFilled, OrderStatus::PartiallyFilled, dec!(7)),
            (OrderFilled, OrderStatus::Filled, dec!(10)),
        ]
    );
}

/// A strategy told of the fill can trade at once, and its new exits must not be taken
/// for those of the position that closed.
#[tokio::test]
async fn exits_of_a_closed_position_are_cancelled_before_its_fill_is_reported() {
    let closing = Order {
        side: Side::Sell,
        ..order("close-1", OrderStatus::Filled, dec!(10))
    };
    let broker = MockTradingAdapter::new(PLATFORM)
        .with_order(closing)
        .with_submit_order_response(accepted("stop-1"))
        .with_cancel_order_delay(QUIET);
    let mut f = Fixture::new(broker, &[]).await;
    f.register_stop();
    let filled = order(ENTRY, OrderStatus::Filled, dec!(10));
    f.router
        .handle_order_event(OrderEventType::OrderFilled, &filled, None)
        .await;
    f.track("close-1").await;
    f.stream = None;

    loop {
        let (message, _) = timeout(Duration::from_secs(5), f.strategy.recv())
            .await
            .expect("timed out before the fill")
            .expect("strategy channel closed");
        if matches!(message, WsMessage::Order { .. }) {
            break;
        }
    }

    assert_eq!(f.adapter.cancelled_orders(), ["stop-1"]);
}

/// The broker's stream says nothing of the order, not even that it was accepted.
#[tokio::test]
async fn an_order_placed_while_disconnected_is_reported_and_gets_its_stop() {
    // Some brokers already call a market order filled in their answer to the submit.
    for status in [OrderStatus::Open, OrderStatus::Filled] {
        let entry = OrderHandle {
            status,
            ..accepted(ENTRY).unwrap()
        };
        let broker = MockTradingAdapter::new(PLATFORM)
            .with_bracket_strategy(BracketStrategy::PendingSlTp)
            .with_order(order(ENTRY, OrderStatus::Filled, dec!(10)))
            .with_submit_order_response(Ok(entry))
            .with_submit_order_response(accepted("stop-1"));
        let mut f = Fixture::new(broker, &[]).await;
        f.submit().await;

        let received = f.reconnect().await;

        assert_eq!(
            order_events(&received),
            [(OrderEventType::OrderFilled, OrderStatus::Filled, dec!(10))],
            "{status:?}"
        );
        let submitted = f.adapter.submitted_orders();
        let [_, stop] = submitted.as_slice() else {
            panic!("{status:?}: expected the entry and its stop, got {submitted:?}");
        };
        assert_eq!(stop.side, Side::Sell);
        assert_eq!(stop.quantity, dec!(10));
        assert_eq!(stop.stop_price, Some(dec!(40000)));
    }
}

/// A broker can report a fill before it answers the submit.
#[tokio::test]
async fn a_fill_that_arrives_before_the_submit_returns_is_reported_once() {
    for (event, status, filled) in [
        (OrderEventType::OrderFilled, OrderStatus::Filled, dec!(10)),
        (
            OrderEventType::OrderPartiallyFilled,
            OrderStatus::PartiallyFilled,
            dec!(4),
        ),
    ] {
        let fill = order(ENTRY, status, filled);
        let broker = MockTradingAdapter::new(PLATFORM)
            .with_bracket_strategy(BracketStrategy::PendingSlTp)
            .with_order(fill.clone())
            .with_submit_order_response(accepted(ENTRY))
            .with_submit_order_response(accepted("stop-1"))
            .with_submit_order_delay(QUIET);
        let mut f = Fixture::new(broker, &[]).await;
        let submitting = tokio::spawn(submit(f.state.clone()));
        while f.adapter.submitted_orders().is_empty() {
            tokio::task::yield_now().await;
        }
        let message = WsMessage::Order {
            event,
            order: fill,
            parent_order_id: None,
            timestamp: Utc::now(),
        };
        let stream = f.stream.as_ref().expect("connected");
        stream.send(message.into()).expect("stream open");
        let (first, _) = timeout(Duration::from_secs(5), f.strategy.recv())
            .await
            .expect("timed out before the fill")
            .expect("strategy channel closed");
        assert_eq!(order_events(&[first]), [(event, status, filled)]);
        assert!(!submitting.is_finished(), "the fill came first");
        submitting.await.expect("submit");

        let received = f.reconnect().await;

        assert!(received.is_empty(), "{status:?}: {received:?}");
        assert_eq!(f.adapter.submitted_orders().len(), 2, "entry and one stop");
    }
}

/// Its fill was missed when the stream came up, and nothing tells of it until the next
/// reconnect. A stop placed then would open a position nobody asked for.
#[tokio::test]
async fn no_stop_is_placed_late_for_a_position_that_has_closed() {
    for before_first_connection in [true, false] {
        let held = Position {
            symbol: SYMBOL.to_string(),
            quantity: dec!(10),
            ..test_position()
        };
        let broker = MockTradingAdapter::new(PLATFORM)
            .with_bracket_strategy(BracketStrategy::PendingSlTp)
            .with_order(order(ENTRY, OrderStatus::Filled, dec!(10)))
            .with_position(held)
            .with_submit_order_response(accepted(ENTRY))
            .with_submit_order_response(accepted("stop-1"));
        let mut f = if before_first_connection {
            Fixture::start(broker, &[], true).await
        } else {
            let mut f = Fixture::new(broker.with_submit_order_delay(QUIET), &[]).await;
            let submitting = tokio::spawn(submit(f.state.clone()));
            while f.adapter.submitted_orders().is_empty() {
                tokio::task::yield_now().await;
            }
            f.reconnect().await;
            assert!(!submitting.is_finished(), "the lookup came first");
            submitting.await.expect("submit");
            f
        };

        let stream = f.stream.as_ref().unwrap_or(&f.next_stream);
        let close = Order {
            side: Side::Sell,
            ..order("close-1", OrderStatus::Filled, dec!(10))
        };
        let message = WsMessage::Order {
            event: OrderEventType::OrderFilled,
            order: close,
            parent_order_id: None,
            timestamp: Utc::now(),
        };
        stream.send(message.into()).expect("stream open");
        let (told, _) = timeout(Duration::from_secs(5), f.strategy.recv())
            .await
            .expect("timed out before the close")
            .expect("strategy channel closed");
        assert_eq!(order_events(&[told]).len(), 1);
        f.adapter.set_positions(vec![]);

        f.router.reconcile_after_reconnect().await;

        let submitted = f.adapter.submitted_orders();
        assert_eq!(
            submitted.len(),
            1,
            "before the first connection: {before_first_connection}, {submitted:?}"
        );
    }
}

/// A provider such as OANDA reconnects its own streams, so its event channel stays open.
impl Fixture {
    fn send(&self, event: impl Into<ProviderEvent>) {
        let stream = self.stream.as_ref().expect("stream open");
        stream.send(event.into()).expect("stream open");
    }

    fn report(&self, stream: ProviderStream, event: ConnectionEventType) {
        self.send(ProviderEvent::stream_change(PLATFORM, stream, event));
    }

    fn lose_transactions(&self) {
        self.report(Transactions, BrokerDisconnected);
    }

    fn restore_transactions(&self) {
        self.report(Transactions, BrokerReconnected);
    }

    /// What the strategy is told until nothing more comes, by name.
    async fn told(&mut self) -> Vec<String> {
        let mut told = Vec::new();
        while let Ok(Some((message, _))) = timeout(QUIET, self.strategy.recv()).await {
            told.push(match message {
                WsMessage::Connection { event, .. } => format!("{event:?}"),
                WsMessage::Order { event, order, .. } => format!("{event:?} {}", order.id),
                WsMessage::QuoteData { .. } => "Quote".to_string(),
                WsMessage::Error { details, .. } => {
                    format!("Unknown {}", details.unwrap()["order_id"].as_str().unwrap())
                }
                other => panic!("unexpected message {other:?}"),
            });
        }
        told
    }
}

use ConnectionEventType::{BrokerConnectionFailed, BrokerDisconnected, BrokerReconnected};
use ProviderStream::{Prices, Transactions};

fn order_message(event: OrderEventType, order: Order) -> WsMessage {
    WsMessage::Order {
        event,
        order,
        parent_order_id: None,
        timestamp: Utc::now(),
    }
}

/// A broker at which the entry filled during the gap.
fn entry_filled() -> MockTradingAdapter {
    MockTradingAdapter::new(PLATFORM)
        .with_order(order(ENTRY, OrderStatus::Filled, dec!(10)))
        .with_submit_order_response(accepted("stop-1"))
}

fn unavailable() -> GatewayError {
    GatewayError::ProviderUnavailable {
        message: "connection reset".to_string(),
    }
}

#[tokio::test]
async fn orders_that_ended_while_the_transaction_stream_was_down_are_looked_up() {
    let cancelled = order("other", OrderStatus::Cancelled, dec!(0));
    let mut f = Fixture::new(entry_filled().with_order(cancelled), &[]).await;
    f.restore_transactions();
    f.register_stop();
    f.track(ENTRY).await;
    f.track("other").await;
    assert!(f.told().await.is_empty(), "the first connect is no news");

    f.lose_transactions();
    f.restore_transactions();

    let mut told = f.told().await;
    told[1..3].sort();
    assert_eq!(
        told,
        [
            "BrokerDisconnected",
            "OrderCancelled other",
            "OrderFilled entry-1",
            "BrokerReconnected"
        ]
    );
    assert_eq!(f.adapter.submitted_orders().len(), 1, "the entry's stop");
    assert!(f.router.state_manager().get_order(ENTRY).is_none());
}

#[tokio::test]
async fn prices_pass_and_order_events_wait_while_missed_orders_are_looked_up() {
    let broker = entry_filled().with_get_order_delay(Duration::from_millis(100));
    let mut f = Fixture::new(broker, &[]).await;
    f.track(ENTRY).await;
    f.lose_transactions();

    f.restore_transactions();
    // The lookup finds this fill too.
    let filled = order(ENTRY, OrderStatus::Filled, dec!(10));
    f.send(order_message(OrderEventType::OrderFilled, filled));
    let new = order("new", OrderStatus::Open, dec!(0));
    f.send(order_message(OrderEventType::OrderCreated, new));
    f.send(WsMessage::quote(test_quote(SYMBOL)));

    assert_eq!(
        f.told().await,
        [
            "BrokerDisconnected",
            "Quote",
            "OrderFilled entry-1",
            "BrokerReconnected",
            "OrderCreated new"
        ]
    );
}

#[tokio::test]
async fn a_lookup_that_failed_is_tried_again_before_the_broker_is_called_back() {
    for broker in [
        entry_filled().with_get_orders_error(unavailable()),
        entry_filled().with_get_positions_error(unavailable()),
    ] {
        let mut f = Fixture::new(broker, &[]).await;
        f.track(ENTRY).await;
        assert!(f.told().await.is_empty(), "the first load is over");
        let listings = f.adapter.order_listings();

        f.lose_transactions();
        f.restore_transactions();

        assert_eq!(
            f.told().await,
            [
                "BrokerDisconnected",
                "OrderFilled entry-1",
                "BrokerReconnected"
            ]
        );
        assert_eq!(f.adapter.order_listings() - listings, 2);

        // The first try found this fill. The stream can bring it after the second.
        let filled = order(ENTRY, OrderStatus::Filled, dec!(10));
        f.send(order_message(OrderEventType::OrderFilled, filled));
        assert!(f.told().await.is_empty(), "the fill was reported");
    }
}

/// The stream may stop for good before the order can be looked up again, so the strategy
/// is told at once that its fate is unknown, but not at every try.
#[tokio::test]
async fn an_order_that_cannot_be_looked_up_is_reported_once_as_unknown() {
    let broker = entry_filled()
        .with_get_order_error(unavailable())
        .with_get_order_error(unavailable())
        .with_get_orders_error(unavailable())
        .with_get_positions_error(unavailable());
    let mut f = Fixture::new(broker, &[]).await;
    f.track(ENTRY).await;

    f.lose_transactions();
    f.restore_transactions();

    assert_eq!(
        f.told().await,
        [
            "BrokerDisconnected",
            "Unknown entry-1",
            "OrderFilled entry-1",
            "BrokerReconnected"
        ]
    );
}

/// OANDA fills part of an order and cancels the rest, and then reports the order as
/// cancelled without saying that any of it filled.
#[tokio::test]
async fn a_fill_that_the_lookup_did_not_find_is_not_taken_for_a_repeat() {
    let broker = MockTradingAdapter::new(PLATFORM)
        .with_order(order(ENTRY, OrderStatus::Cancelled, dec!(0)))
        .with_get_order_delay(Duration::from_millis(50));
    let mut f = Fixture::new(broker, &[]).await;
    f.track(ENTRY).await;

    f.lose_transactions();
    f.restore_transactions();
    let filled = order(ENTRY, OrderStatus::Filled, dec!(4));
    f.send(order_message(OrderEventType::OrderFilled, filled));
    let cancelled = order(ENTRY, OrderStatus::Cancelled, dec!(4));
    f.send(order_message(OrderEventType::OrderCancelled, cancelled));

    assert_eq!(
        f.told().await,
        [
            "BrokerDisconnected",
            "OrderCancelled entry-1",
            "BrokerReconnected",
            "OrderFilled entry-1"
        ]
    );
}

#[tokio::test]
async fn missed_events_are_sent_while_the_other_stream_is_still_down() {
    for price_loss in [BrokerDisconnected, BrokerConnectionFailed] {
        let mut f = Fixture::new(entry_filled(), &[]).await;
        f.track(ENTRY).await;
        f.lose_transactions();
        f.report(Prices, price_loss);
        f.told().await;

        f.restore_transactions();

        assert_eq!(f.told().await, ["OrderFilled entry-1"], "{price_loss:?}");
    }
}

/// Another drop during the lookup is the same outage: the strategy must not act as if the
/// broker were back before the orders of the second gap are looked up.
#[tokio::test]
async fn a_stream_lost_again_during_the_lookup_is_looked_up_again_before_its_return() {
    let broker = entry_filled().with_get_order_delay(Duration::from_millis(50));
    let mut f = Fixture::new(broker, &[]).await;
    f.track(ENTRY).await;
    assert!(f.told().await.is_empty(), "the first load is over");
    let listings = f.adapter.order_listings();

    f.lose_transactions();
    f.restore_transactions();
    let filled = order(ENTRY, OrderStatus::Filled, dec!(10));
    f.send(order_message(OrderEventType::OrderFilled, filled));
    f.lose_transactions();
    assert_eq!(
        f.told().await,
        ["BrokerDisconnected", "OrderFilled entry-1"]
    );

    f.restore_transactions();
    assert_eq!(f.told().await, ["BrokerReconnected"]);
    assert_eq!(f.adapter.order_listings() - listings, 2);
}

#[tokio::test]
async fn a_stream_lost_and_back_during_the_lookup_is_one_outage() {
    let broker = entry_filled().with_get_order_delay(Duration::from_millis(50));
    let mut f = Fixture::new(broker, &[]).await;
    f.track(ENTRY).await;
    assert!(f.told().await.is_empty(), "the first load is over");
    let listings = f.adapter.order_listings();

    f.lose_transactions();
    f.restore_transactions();
    let filled = order(ENTRY, OrderStatus::Filled, dec!(10));
    f.send(order_message(OrderEventType::OrderFilled, filled));
    f.lose_transactions();
    f.restore_transactions();

    assert_eq!(
        f.told().await,
        [
            "BrokerDisconnected",
            "OrderFilled entry-1",
            "BrokerReconnected"
        ]
    );
    assert_eq!(f.adapter.order_listings() - listings, 2);
}

#[tokio::test]
async fn an_event_from_before_what_the_lookup_found_is_not_sent_after_it() {
    let broker = entry_filled().with_get_order_delay(Duration::from_millis(50));
    let mut f = Fixture::new(broker, &[]).await;
    f.track(ENTRY).await;

    f.lose_transactions();
    f.restore_transactions();
    let created = order(ENTRY, OrderStatus::Open, dec!(0));
    f.send(order_message(OrderEventType::OrderCreated, created));

    assert_eq!(
        f.told().await,
        [
            "BrokerDisconnected",
            "OrderFilled entry-1",
            "BrokerReconnected"
        ]
    );
    assert!(f.router.state_manager().get_order(ENTRY).is_none());
}

#[tokio::test]
async fn a_provider_lost_during_the_lookup_is_reconnected_after_it() {
    let broker = entry_filled().with_get_order_delay(Duration::from_millis(50));
    let mut f = Fixture::new(broker, &[]).await;
    f.track(ENTRY).await;

    for _ in 0..2 {
        f.lose_transactions();
        f.restore_transactions();
    }
    let new = order("new", OrderStatus::Open, dec!(0));
    f.send(order_message(OrderEventType::OrderCreated, new));
    f.stream = None;

    assert_eq!(
        f.told().await,
        [
            "BrokerDisconnected",
            "OrderFilled entry-1",
            "OrderCreated new",
            "BrokerDisconnected",
            "Unknown new",
            "BrokerReconnected"
        ]
    );
}

#[tokio::test]
async fn a_provider_lost_during_the_lookup_is_not_called_back_until_it_is_reconnected() {
    let broker = entry_filled().with_get_order_delay(Duration::from_millis(50));
    let mut f = Fixture::new(broker, &[]).await;
    f.track(ENTRY).await;

    f.lose_transactions();
    f.restore_transactions();
    f.stream = None;

    assert_eq!(
        f.told().await,
        [
            "BrokerDisconnected",
            "OrderFilled entry-1",
            "BrokerDisconnected",
            "BrokerReconnected"
        ]
    );
}

/// Submitted once the lookup had listed the orders, and filled in a second gap.
#[tokio::test]
async fn an_order_submitted_during_the_lookup_is_found_by_the_next_one() {
    let gate = Arc::new(Semaphore::new(1));
    let broker = MockTradingAdapter::new(PLATFORM)
        .with_submit_order_response(accepted("new"))
        .with_position_gate(Arc::clone(&gate));
    let mut f = Fixture::new(broker, &[]).await;
    assert!(f.told().await.is_empty(), "the first load is over");

    let positions_held = gate.acquire().await.unwrap();
    f.lose_transactions();
    f.restore_transactions();
    f.lose_transactions();
    assert_eq!(f.told().await, ["BrokerDisconnected"]);
    f.submit().await;
    drop(positions_held);
    assert!(f.told().await.is_empty(), "the stream is still down");

    f.adapter
        .set_order(order("new", OrderStatus::Filled, dec!(10)));
    f.restore_transactions();
    assert_eq!(f.told().await, ["OrderFilled new", "BrokerReconnected"]);
}

/// The stream was up when it was submitted and still is, so its event is yet to come.
#[tokio::test]
async fn an_order_submitted_before_a_retry_and_accepted_after_it_is_tracked() {
    let broker = MockTradingAdapter::new(PLATFORM)
        .with_order(order(ENTRY, OrderStatus::Filled, dec!(10)))
        .with_get_order_delay(Duration::from_millis(50))
        .with_get_orders_error(unavailable())
        .with_submit_order_delay(QUIET)
        .with_submit_order_response(accepted("new"));
    let mut f = Fixture::new(broker, &[]).await;
    f.track(ENTRY).await;
    assert!(f.told().await.is_empty(), "the first load is over");
    let listings = f.adapter.order_listings();
    let connections = f.router.state_manager().connections();

    f.lose_transactions();
    f.restore_transactions();
    while f.router.state_manager().connections() == connections {
        tokio::task::yield_now().await;
    }
    f.submit().await;

    assert_eq!(f.adapter.order_listings() - listings, 2, "tried again");
    assert!(f.router.state_manager().get_order("new").is_some());
}

#[tokio::test]
async fn an_order_that_could_not_be_looked_up_is_looked_up_next_time() {
    let broker = entry_filled().with_get_order_error(unavailable());
    let mut f = Fixture::new(broker, &[]).await;
    f.track(ENTRY).await;

    let mut told = Vec::new();
    for _ in 0..2 {
        f.lose_transactions();
        f.restore_transactions();
        told.extend(f.told().await);
    }

    assert_eq!(
        told,
        [
            "BrokerDisconnected",
            "Unknown entry-1",
            "BrokerReconnected",
            "BrokerDisconnected",
            "OrderFilled entry-1",
            "BrokerReconnected"
        ]
    );
}

/// By the next lookup the position may have closed, and a stop would open a new one.
#[tokio::test]
async fn an_entry_that_could_not_be_looked_up_gets_no_stop_later() {
    let broker = entry_filled().with_get_order_error(unavailable());
    let mut f = Fixture::new(broker, &[]).await;
    f.register_stop();
    f.track(ENTRY).await;

    for _ in 0..2 {
        f.lose_transactions();
        f.restore_transactions();
        f.told().await;
    }

    assert!(f.adapter.submitted_orders().is_empty());
}

#[tokio::test]
async fn a_late_partial_fill_does_not_undo_a_larger_one_the_lookup_found() {
    let partial = |filled| order(ENTRY, OrderStatus::PartiallyFilled, filled);
    let broker = MockTradingAdapter::new(PLATFORM)
        .with_order(partial(dec!(6)))
        .with_get_order_delay(Duration::from_millis(50));
    let mut f = Fixture::new(broker, &[]).await;
    f.track(ENTRY).await;

    f.lose_transactions();
    f.restore_transactions();
    f.send(order_message(
        OrderEventType::OrderPartiallyFilled,
        partial(dec!(3)),
    ));
    f.told().await;

    let tracked = f.router.state_manager().get_order(ENTRY).unwrap();
    assert_eq!(tracked.filled_quantity, dec!(6));
}
