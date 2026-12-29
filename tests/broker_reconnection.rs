//! Integration tests for broker WebSocket disconnect and reconnection.
//!
//! Tests the full orchestration in `ProviderRegistry::spawn_provider_event_task()`:
//! disconnect detection → event emission → staleness marking → exponential
//! backoff → provider reconnect → reconciliation → resume streaming.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use tektii_gateway_core::config::ReconnectionConfig;
use tektii_gateway_core::correlation::CorrelationStore;
use tektii_gateway_core::models::TradingPlatform;
use tektii_gateway_core::subscription::filter::SubscriptionFilter;
use tektii_gateway_core::websocket::connection::{WsConnection, WsConnectionManager};
use tektii_gateway_core::websocket::error::WebSocketError;
use tektii_gateway_core::websocket::messages::{ConnectionEventType, OrderEventType, WsMessage};
use tektii_gateway_core::websocket::provider::{ProviderEvent, ProviderStream};
use tektii_gateway_core::websocket::registry::ProviderRegistry;
use tektii_gateway_test_support::mock_provider::MockWebSocketProvider;

const PLATFORM: TradingPlatform = TradingPlatform::AlpacaPaper;

/// Tiny backoff values for fast tests.
fn fast_reconnection_config() -> ReconnectionConfig {
    ReconnectionConfig {
        initial_backoff: Duration::from_millis(1),
        max_backoff: Duration::from_millis(10),
        max_retry_duration: Duration::from_millis(200),
    }
}

/// Create shared infrastructure for reconnection tests.
fn setup(
    config: ReconnectionConfig,
) -> (
    Arc<WsConnectionManager>,
    Arc<ProviderRegistry>,
    CancellationToken,
) {
    let ws_manager = Arc::new(WsConnectionManager::new());
    let cancel = CancellationToken::new();
    let correlation_store = Arc::new(CorrelationStore::new());
    let registry = Arc::new(ProviderRegistry::new(
        ws_manager.clone(),
        SubscriptionFilter::new(&[]),
        cancel.clone(),
        config,
        correlation_store,
    ));
    (ws_manager, registry, cancel)
}

/// Add a strategy connection and return the receiver for inspecting messages.
///
/// Registers with both `WsConnectionManager` (for broadcast) and
/// `ProviderRegistry` (for per-strategy `send_to` in the inner event loop).
async fn strategy_connection(
    manager: &WsConnectionManager,
    registry: &ProviderRegistry,
) -> mpsc::Receiver<(WsMessage, Option<String>)> {
    let (tx, rx) = mpsc::channel(1024);
    let addr = "127.0.0.1:9999".parse().unwrap();
    let conn = WsConnection::new(tx, addr);
    let id = conn.id;
    manager.add_connection(conn).await;
    registry.register_strategy_connection(id).await;
    rx
}

/// Receive the next connection event from the strategy receiver, with timeout.
async fn recv_connection_event(
    rx: &mut mpsc::Receiver<(WsMessage, Option<String>)>,
) -> (ConnectionEventType, Option<String>, Option<u64>) {
    let (msg, _) = timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for message")
        .expect("channel closed");

    match msg {
        WsMessage::Connection {
            event,
            broker,
            gap_duration_ms,
            ..
        } => (event, broker, gap_duration_ms),
        other => panic!("expected Connection event, got {other:?}"),
    }
}

#[tokio::test]
async fn disconnect_emits_broker_disconnected_to_strategies() {
    let (ws_manager, registry, _cancel) = setup(fast_reconnection_config());
    let mut rx = strategy_connection(&ws_manager, &registry).await;

    let provider = MockWebSocketProvider::new(true);

    // Push a successful reconnect so the task doesn't spin forever
    let (new_tx, new_stream) = MockWebSocketProvider::make_event_stream();
    provider.push_reconnect_result(Ok(new_stream));

    let (tx, stream) = MockWebSocketProvider::make_event_stream();
    registry
        .register_provider(PLATFORM, Box::new(provider), stream, vec![], vec![])
        .await
        .unwrap();

    // Drop sender to simulate broker disconnect
    drop(tx);

    let (event, broker, _) = recv_connection_event(&mut rx).await;
    assert_eq!(event, ConnectionEventType::BrokerDisconnected);
    assert_eq!(broker.as_deref(), Some("alpaca-paper"));

    // Clean up: drop new_tx to let the task finish
    drop(new_tx);
}

#[tokio::test]
async fn successful_reconnect_emits_broker_reconnected_with_gap() {
    let (ws_manager, registry, _cancel) = setup(fast_reconnection_config());
    let mut rx = strategy_connection(&ws_manager, &registry).await;

    let provider = MockWebSocketProvider::new(true);

    let (new_tx, new_stream) = MockWebSocketProvider::make_event_stream();
    provider.push_reconnect_result(Ok(new_stream));

    let (tx, stream) = MockWebSocketProvider::make_event_stream();
    registry
        .register_provider(PLATFORM, Box::new(provider), stream, vec![], vec![])
        .await
        .unwrap();

    drop(tx);

    let (event, _, _) = recv_connection_event(&mut rx).await;
    assert_eq!(event, ConnectionEventType::BrokerDisconnected);

    let (event, broker, gap_ms) = recv_connection_event(&mut rx).await;
    assert_eq!(event, ConnectionEventType::BrokerReconnected);
    assert_eq!(broker.as_deref(), Some("alpaca-paper"));
    assert!(
        gap_ms.is_some(),
        "BrokerReconnected should include gap_duration_ms"
    );

    drop(new_tx);
}

#[tokio::test]
async fn reconnect_resumes_event_streaming() {
    let (ws_manager, registry, _cancel) = setup(fast_reconnection_config());
    let mut rx = strategy_connection(&ws_manager, &registry).await;

    let provider = MockWebSocketProvider::new(true);

    let (new_tx, new_stream) = MockWebSocketProvider::make_event_stream();
    provider.push_reconnect_result(Ok(new_stream));

    let (tx, stream) = MockWebSocketProvider::make_event_stream();
    registry
        .register_provider(PLATFORM, Box::new(provider), stream, vec![], vec![])
        .await
        .unwrap();

    let quote = tektii_gateway_test_support::models::test_quote("AAPL");
    tx.send(WsMessage::quote(quote).into()).unwrap();

    let (msg, _) = timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout")
        .expect("closed");
    assert!(
        matches!(msg, WsMessage::QuoteData { .. }),
        "expected QuoteData, got {msg:?}"
    );

    drop(tx);

    let (event, _, _) = recv_connection_event(&mut rx).await;
    assert_eq!(event, ConnectionEventType::BrokerDisconnected);
    let (event, _, _) = recv_connection_event(&mut rx).await;
    assert_eq!(event, ConnectionEventType::BrokerReconnected);

    let quote2 = tektii_gateway_test_support::models::test_quote("BTCUSD");
    new_tx.send(WsMessage::quote(quote2).into()).unwrap();

    let (msg, _) = timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout")
        .expect("closed");
    assert!(
        matches!(msg, WsMessage::QuoteData { .. }),
        "expected QuoteData after reconnect, got {msg:?}"
    );

    drop(new_tx);
}

#[tokio::test]
async fn max_retry_exceeded_emits_broker_connection_failed() {
    let config = ReconnectionConfig {
        initial_backoff: Duration::from_millis(1),
        max_backoff: Duration::from_millis(1),
        max_retry_duration: Duration::from_millis(20),
    };
    let (ws_manager, registry, _cancel) = setup(config);
    let mut rx = strategy_connection(&ws_manager, &registry).await;

    // Provider with reconnection support but no successful reconnect results
    let provider = MockWebSocketProvider::new(true);

    let (tx, stream) = MockWebSocketProvider::make_event_stream();
    registry
        .register_provider(PLATFORM, Box::new(provider), stream, vec![], vec![])
        .await
        .unwrap();

    drop(tx);

    let (event, _, _) = recv_connection_event(&mut rx).await;
    assert_eq!(event, ConnectionEventType::BrokerDisconnected);

    // BrokerConnectionFailed (after max_retry_duration exceeded)
    let (event, _, _) = recv_connection_event(&mut rx).await;
    assert_eq!(event, ConnectionEventType::BrokerConnectionFailed);

    // No BrokerReconnected should follow
    let result = timeout(Duration::from_millis(100), rx.recv()).await;
    assert!(result.is_err(), "should not receive any more events");
}

#[tokio::test]
async fn permanent_auth_error_stops_retries_immediately() {
    let (ws_manager, registry, _cancel) = setup(fast_reconnection_config());
    let mut rx = strategy_connection(&ws_manager, &registry).await;

    let provider = MockWebSocketProvider::new(true);
    let handle = provider.handle();
    provider.push_reconnect_result(Err(WebSocketError::PermanentAuthError(
        "invalid API key".into(),
    )));

    let (tx, stream) = MockWebSocketProvider::make_event_stream();
    registry
        .register_provider(PLATFORM, Box::new(provider), stream, vec![], vec![])
        .await
        .unwrap();

    drop(tx);

    let (event, _, _) = recv_connection_event(&mut rx).await;
    assert_eq!(event, ConnectionEventType::BrokerDisconnected);

    // BrokerConnectionFailed (immediate, no further retries)
    let (event, _, _) = recv_connection_event(&mut rx).await;
    assert_eq!(event, ConnectionEventType::BrokerConnectionFailed);

    assert_eq!(handle.reconnect_call_count(), 1);
}

#[tokio::test]
async fn no_reconnection_support_emits_disconnected_and_exits() {
    let (ws_manager, registry, _cancel) = setup(fast_reconnection_config());
    let mut rx = strategy_connection(&ws_manager, &registry).await;

    let provider = MockWebSocketProvider::new(false);
    let handle = provider.handle();

    let (tx, stream) = MockWebSocketProvider::make_event_stream();
    registry
        .register_provider(PLATFORM, Box::new(provider), stream, vec![], vec![])
        .await
        .unwrap();

    drop(tx);

    // BrokerDisconnected (and task exits)
    let (event, _, _) = recv_connection_event(&mut rx).await;
    assert_eq!(event, ConnectionEventType::BrokerDisconnected);

    assert_eq!(handle.reconnect_call_count(), 0);

    let result = timeout(Duration::from_millis(100), rx.recv()).await;
    assert!(
        result.is_err(),
        "should not receive any more events after disconnect without reconnection support"
    );
}

/// A provider whose end-of-stream is a clean completion (the Tektii
/// backtest engine) must broadcast a distinct `BacktestComplete` terminal —
/// NOT `broker_disconnected` — when its stream ends, then exit without
/// attempting reconnection. This lets a connected strategy (e.g. the canary
/// capture) tell a finished backtest apart from a broker drop and flush its
/// dataset.
#[tokio::test]
async fn end_of_stream_completion_emits_backtest_complete_not_disconnected() {
    let (ws_manager, registry, _cancel) = setup(fast_reconnection_config());
    let mut rx = strategy_connection(&ws_manager, &registry).await;

    let provider = MockWebSocketProvider::new(false).with_end_of_stream_completion(true);
    let handle = provider.handle();

    let (tx, stream) = MockWebSocketProvider::make_event_stream();
    registry
        .register_provider(PLATFORM, Box::new(provider), stream, vec![], vec![])
        .await
        .unwrap();

    // Engine finishes the backtest and closes its stream.
    drop(tx);

    // The strategy receives a clean end-of-backtest terminal, not a disconnect.
    let (msg, _) = timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for terminal")
        .expect("channel closed");
    match msg {
        WsMessage::BacktestComplete { broker, .. } => {
            // `broker` is the registered PLATFORM (AlpacaPaper here), not literally
            // "tektii" — the mock decouples end-of-stream-completion behaviour from
            // the Tektii platform so this exercises the registry branch generically.
            assert_eq!(broker.as_deref(), Some("alpaca-paper"));
        }
        WsMessage::Connection {
            event: ConnectionEventType::BrokerDisconnected,
            ..
        } => panic!("regression: clean end-of-backtest surfaced as broker_disconnected"),
        other => panic!("expected BacktestComplete, got {other:?}"),
    }

    assert_eq!(handle.reconnect_call_count(), 0);

    // No further events — the task exits after the terminal.
    let result = timeout(Duration::from_millis(100), rx.recv()).await;
    assert!(
        result.is_err(),
        "should not receive any more events after the backtest-complete terminal"
    );
}

/// When the provider relays a real, in-band `BacktestComplete` terminal before
/// its stream closes (the tektii end-of-backtest handshake), the stream-close
/// path must NOT synthesize a second terminal. The strategy must see exactly
/// one `BacktestComplete` — relaying the real one then synthesizing a fallback
/// would double-fire the terminal.
#[tokio::test]
async fn in_band_backtest_complete_suppresses_synthesized_terminal() {
    let (ws_manager, registry, _cancel) = setup(fast_reconnection_config());
    let mut rx = strategy_connection(&ws_manager, &registry).await;

    let provider = MockWebSocketProvider::new(false).with_end_of_stream_completion(true);

    let (tx, stream) = MockWebSocketProvider::make_event_stream();
    registry
        .register_provider(PLATFORM, Box::new(provider), stream, vec![], vec![])
        .await
        .unwrap();

    // Engine emits its in-band terminal, then closes the stream after the
    // flush-ack handshake.
    tx.send(WsMessage::backtest_complete(PLATFORM).into())
        .unwrap();
    drop(tx);

    // Exactly one terminal — the relayed in-band one.
    let (msg, _) = timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for terminal")
        .expect("channel closed");
    assert!(
        matches!(msg, WsMessage::BacktestComplete { .. }),
        "expected the relayed BacktestComplete, got {msg:?}"
    );

    // No second (synthesized) terminal on stream-close.
    let second = timeout(Duration::from_millis(200), rx.recv()).await;
    assert!(
        second.is_err(),
        "stream-close must not synthesize a second terminal after an in-band one"
    );
}

#[tokio::test]
async fn instruments_marked_stale_on_disconnect_cleared_on_fresh_tick() {
    let (ws_manager, registry, _cancel) = setup(fast_reconnection_config());
    let _rx = strategy_connection(&ws_manager, &registry).await;

    let provider = MockWebSocketProvider::new(true);

    let symbols = vec!["AAPL".to_string(), "BTCUSD".to_string()];

    let (new_tx, new_stream) = MockWebSocketProvider::make_event_stream();
    provider.push_reconnect_result(Ok(new_stream));

    let (tx, stream) = MockWebSocketProvider::make_event_stream();
    registry
        .register_provider(PLATFORM, Box::new(provider), stream, symbols, vec![])
        .await
        .unwrap();

    drop(tx);

    // Wait for reconnect to complete (BrokerReconnected means staleness is marked and reconnect done)
    tokio::time::sleep(Duration::from_millis(50)).await;

    let stale = registry.get_staleness(PLATFORM).await.unwrap();
    assert!(
        stale.contains(&"AAPL".to_string()),
        "AAPL should be stale before tick"
    );
    assert!(
        stale.contains(&"BTCUSD".to_string()),
        "BTCUSD should be stale before tick"
    );

    let quote = tektii_gateway_test_support::models::test_quote("AAPL");
    new_tx.send(WsMessage::quote(quote).into()).unwrap();

    // Allow the event to be processed
    tokio::time::sleep(Duration::from_millis(50)).await;

    let stale = registry.get_staleness(PLATFORM).await.unwrap();
    assert!(
        !stale.contains(&"AAPL".to_string()),
        "AAPL should be fresh after quote tick"
    );
    assert!(
        stale.contains(&"BTCUSD".to_string()),
        "BTCUSD should still be stale (no tick yet)"
    );

    drop(new_tx);
}

#[tokio::test]
async fn shutdown_during_reconnection_backoff_exits_cleanly() {
    let config = ReconnectionConfig {
        initial_backoff: Duration::from_secs(60), // Long backoff — shutdown should interrupt
        max_backoff: Duration::from_secs(60),
        max_retry_duration: Duration::from_secs(300),
    };
    let (ws_manager, registry, cancel) = setup(config);
    let mut rx = strategy_connection(&ws_manager, &registry).await;

    let provider = MockWebSocketProvider::new(true);
    // No reconnect results — it will try to backoff with a 60s sleep

    let (tx, stream) = MockWebSocketProvider::make_event_stream();
    registry
        .register_provider(PLATFORM, Box::new(provider), stream, vec![], vec![])
        .await
        .unwrap();

    drop(tx);

    let (event, _, _) = recv_connection_event(&mut rx).await;
    assert_eq!(event, ConnectionEventType::BrokerDisconnected);

    // Cancel during backoff sleep
    tokio::time::sleep(Duration::from_millis(10)).await;
    cancel.cancel();

    // Should NOT receive BrokerConnectionFailed (shutdown takes priority)
    // The channel may close when the task exits
    let result = timeout(Duration::from_secs(2), rx.recv()).await;
    match result {
        Ok(Some((msg, _))) => {
            if let WsMessage::Connection { event, .. } = &msg {
                assert_ne!(
                    *event,
                    ConnectionEventType::BrokerConnectionFailed,
                    "should not emit BrokerConnectionFailed on shutdown"
                );
            }
        }
        Ok(None) => {} // Channel closed — task exited cleanly
        Err(_) => {}   // Timeout — task exited without sending more messages
    }
}

#[tokio::test]
async fn reconnect_triggers_reconciliation() {
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use tektii_gateway_core::events::router::EventRouter;
    use tektii_gateway_core::exit_management::ExitHandler;
    use tektii_gateway_core::models::OrderStatus;
    use tektii_gateway_core::state::StateManager;
    use tektii_gateway_test_support::mock_adapter::MockTradingAdapter;
    use tektii_gateway_test_support::models::test_order;

    let (ws_manager, registry, _cancel) = setup(fast_reconnection_config());
    let mut rx = strategy_connection(&ws_manager, &registry).await;

    let state_manager = Arc::new(StateManager::new());
    let exit_handler: Arc<dyn tektii_gateway_core::exit_management::ExitHandling> =
        Arc::new(ExitHandler::with_defaults(PLATFORM));
    let (broadcast_tx, _broadcast_rx) = tokio::sync::broadcast::channel(64);
    let router = Arc::new(EventRouter::new(
        Arc::clone(&state_manager),
        exit_handler,
        broadcast_tx,
        PLATFORM,
    ));

    let open_order = tektii_gateway_core::models::Order {
        id: "order-1".into(),
        status: OrderStatus::Open,
        filled_quantity: Decimal::ZERO,
        ..test_order()
    };
    state_manager.upsert_order(&open_order);

    // MockTradingAdapter returns the same order as Filled
    let filled_order = tektii_gateway_core::models::Order {
        id: "order-1".into(),
        status: OrderStatus::Filled,
        filled_quantity: dec!(1),
        remaining_quantity: Decimal::ZERO,
        average_fill_price: Some(dec!(50000)),
        ..test_order()
    };
    let mock_adapter = Arc::new(MockTradingAdapter::new(PLATFORM).with_order(filled_order));

    // Register event router (must happen before provider registration so it's
    // available when the spawned task runs reconciliation)
    registry
        .register_event_router(
            PLATFORM,
            router,
            mock_adapter as Arc<dyn tektii_gateway_core::adapter::TradingAdapter>,
        )
        .await
        .unwrap();

    let provider = MockWebSocketProvider::new(true);
    let (new_tx, new_stream) = MockWebSocketProvider::make_event_stream();
    provider.push_reconnect_result(Ok(new_stream));

    let (tx, stream) = MockWebSocketProvider::make_event_stream();
    registry
        .register_provider(PLATFORM, Box::new(provider), stream, vec![], vec![])
        .await
        .unwrap();

    drop(tx);

    let (event, _, _) = recv_connection_event(&mut rx).await;
    assert_eq!(event, ConnectionEventType::BrokerDisconnected);

    let (missed, _) = timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout")
        .expect("closed");
    assert!(
        matches!(&missed, WsMessage::Order { event: OrderEventType::OrderFilled, order, .. } if order.id == "order-1"),
        "expected the missed fill, got {missed:?}"
    );

    let (event, _, _) = recv_connection_event(&mut rx).await;
    assert_eq!(event, ConnectionEventType::BrokerReconnected);

    // Verify reconciliation actually ran: the order should have been detected
    // as filled and removed from open orders in state manager (sync_from_provider
    // only keeps Open/PartiallyFilled/Pending).
    // Give a moment for async reconciliation to complete
    tokio::time::sleep(Duration::from_millis(50)).await;

    // After reconciliation + sync, the filled order should not be in state manager
    // (sync_from_provider replaces with only open orders from provider)
    let cached_order = state_manager.get_order("order-1");
    assert!(
        cached_order.is_none(),
        "Filled order should be removed from StateManager after reconciliation"
    );

    drop(new_tx);
}

/// A provider that reconnects its own streams, subscribed to AAPL.
async fn self_reconnecting_provider(
    registry: &ProviderRegistry,
) -> mpsc::UnboundedSender<ProviderEvent> {
    let (tx, stream) = MockWebSocketProvider::make_event_stream();
    registry
        .register_provider(
            PLATFORM,
            Box::new(MockWebSocketProvider::new(true)),
            stream,
            vec!["AAPL".to_string()],
            vec![],
        )
        .await
        .unwrap();
    tx
}

fn report(
    tx: &mpsc::UnboundedSender<ProviderEvent>,
    stream: ProviderStream,
    event: ConnectionEventType,
) {
    tx.send(ProviderEvent::stream_change(PLATFORM, stream, event))
        .unwrap();
}

/// Everything the strategy is told until nothing more comes, by event name.
async fn told(rx: &mut mpsc::Receiver<(WsMessage, Option<String>)>) -> Vec<String> {
    let mut told = Vec::new();
    while let Ok(Some((message, _))) = timeout(Duration::from_millis(100), rx.recv()).await {
        told.push(match message {
            WsMessage::Connection { event, .. } => format!("{event:?}"),
            WsMessage::DataStaleness { event, .. } => format!("{event:?}"),
            WsMessage::Candle { .. } => "Candle".to_string(),
            WsMessage::QuoteData { .. } => "Quote".to_string(),
            other => panic!("unexpected message {other:?}"),
        });
    }
    told
}

#[tokio::test]
async fn two_streams_lost_together_are_one_outage() {
    use ConnectionEventType::{BrokerDisconnected, BrokerReconnected};
    use ProviderStream::{Prices, Transactions};

    let (ws_manager, registry, _cancel) = setup(fast_reconnection_config());
    let mut rx = strategy_connection(&ws_manager, &registry).await;
    let tx = self_reconnecting_provider(&registry).await;

    // Both connect at startup, which is no news to the strategy.
    report(&tx, Prices, BrokerReconnected);
    report(&tx, Transactions, BrokerReconnected);
    assert!(told(&mut rx).await.is_empty());

    // The second report for prices is a failed retry.
    report(&tx, Transactions, BrokerDisconnected);
    report(&tx, Prices, BrokerDisconnected);
    report(&tx, Prices, BrokerDisconnected);
    assert_eq!(told(&mut rx).await, ["BrokerDisconnected", "Stale"]);

    report(&tx, Prices, BrokerReconnected);
    assert!(
        told(&mut rx).await.is_empty(),
        "the broker is not back while the transaction stream is down"
    );

    report(&tx, Transactions, BrokerReconnected);
    assert_eq!(told(&mut rx).await, ["BrokerReconnected"]);
}

#[tokio::test]
async fn only_live_prices_end_the_staleness_of_a_lost_price_stream() {
    let (ws_manager, registry, _cancel) = setup(fast_reconnection_config());
    let mut rx = strategy_connection(&ws_manager, &registry).await;
    let tx = self_reconnecting_provider(&registry).await;
    let candle = tektii_gateway_test_support::models::test_bar("AAPL");
    let quote = tektii_gateway_test_support::models::test_quote("AAPL");

    report(
        &tx,
        ProviderStream::Prices,
        ConnectionEventType::BrokerDisconnected,
    );
    tx.send(WsMessage::candle(candle).into()).unwrap();
    assert_eq!(
        told(&mut rx).await,
        ["BrokerDisconnected", "Stale", "Candle"]
    );
    assert_eq!(registry.get_staleness(PLATFORM).await.unwrap(), ["AAPL"]);

    report(
        &tx,
        ProviderStream::Prices,
        ConnectionEventType::BrokerReconnected,
    );
    tx.send(WsMessage::quote(quote).into()).unwrap();
    assert_eq!(told(&mut rx).await, ["BrokerReconnected", "Fresh", "Quote"]);
    assert!(registry.get_staleness(PLATFORM).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_stream_that_stopped_for_good_does_not_hide_the_loss_of_the_other() {
    use ConnectionEventType::{BrokerConnectionFailed, BrokerDisconnected};
    use ProviderStream::{Prices, Transactions};

    let (ws_manager, registry, _cancel) = setup(fast_reconnection_config());
    let mut rx = strategy_connection(&ws_manager, &registry).await;
    let tx = self_reconnecting_provider(&registry).await;

    report(&tx, Prices, BrokerConnectionFailed);
    assert_eq!(
        told(&mut rx).await,
        ["BrokerDisconnected", "BrokerConnectionFailed", "Stale"]
    );

    report(&tx, Transactions, BrokerDisconnected);
    assert_eq!(told(&mut rx).await, ["BrokerDisconnected"]);

    report(&tx, Transactions, BrokerConnectionFailed);
    assert_eq!(told(&mut rx).await, ["BrokerConnectionFailed"]);
}

#[tokio::test]
async fn a_strategy_that_connects_during_the_outage_is_told_of_it() {
    use tektii_gateway_test_support::harness::{
        StrategyClient, spawn_test_gateway_without_provider,
    };
    use tektii_gateway_test_support::mock_adapter::MockTradingAdapter;

    let gw = spawn_test_gateway_without_provider(Arc::new(MockTradingAdapter::new(PLATFORM))).await;
    let registry = gw.state.provider_registry();
    let tx = self_reconnecting_provider(registry).await;

    // At startup the provider connects before any strategy does.
    report(
        &tx,
        ProviderStream::Prices,
        ConnectionEventType::BrokerConnectionFailed,
    );
    while registry.get_staleness(PLATFORM).await.unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let mut strategy = StrategyClient::connect(&gw).await;
    let mut told = Vec::new();
    for _ in 0..3 {
        let Some(message) = strategy.recv_raw(Duration::from_secs(2)).await else {
            break;
        };
        let message: serde_json::Value = serde_json::from_str(&message).unwrap();
        told.push(message["event"].as_str().unwrap().to_string());
    }
    assert_eq!(
        told,
        ["BROKER_DISCONNECTED", "BROKER_CONNECTION_FAILED", "STALE"]
    );

    let health: serde_json::Value = reqwest::get(format!("{}/health", gw.root_url()))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], "degraded");
    assert_eq!(
        health["providers"][0]["stale_instruments"],
        serde_json::json!(["AAPL"])
    );
}
