//! Integration tests for strategy WebSocket disconnect cleanup (Story 6.3.3).
//!
//! Verifies that when a strategy's WebSocket connection drops, the gateway:
//! - Unregisters the connection from WsConnectionManager
//! - Unregisters the connection from ProviderRegistry
//! - Aborts the send task
//! - Does NOT touch broker state (orders/positions left intact)

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use axum::routing::get;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use tektii_gateway_core::api::routes::create_gateway_router;
use tektii_gateway_core::api::state::GatewayState;
use tektii_gateway_core::websocket::connection::WsConnectionManager;
use tektii_gateway_core::websocket::registry::ProviderRegistry;
use tektii_gateway_core::websocket::server::ws_handler;
use tektii_gateway_test_support::mock_state::test_gateway_state;

/// Spawn a minimal gateway server on a random port.
///
/// Returns the shared state (for inspecting connection counts), the bound
/// address, and the server task handle.
async fn spawn_gateway() -> (GatewayState, SocketAddr, JoinHandle<()>) {
    let state = test_gateway_state();

    let (router, _api) = create_gateway_router().split_for_parts();
    let app = router
        .route(
            "/v1/ws",
            get(
                |ws: axum::extract::WebSocketUpgrade,
                 state: axum::extract::State<GatewayState>,
                 conn: axum::extract::ConnectInfo<SocketAddr>| async move {
                    ws_handler(ws, state, conn)
                },
            ),
        )
        .with_state(state.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let handle = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    // Yield to let the server start accepting connections.
    tokio::task::yield_now().await;

    (state, addr, handle)
}

/// Connect a tokio-tungstenite WebSocket client to the gateway.
async fn ws_connect(
    addr: SocketAddr,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let url = format!("ws://{addr}/v1/ws");
    let (stream, _response) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("WebSocket connect failed");
    stream
}

/// Poll `connection_count()` until it reaches `expected`, or panic after `deadline`.
async fn wait_for_connection_count(
    manager: &WsConnectionManager,
    expected: usize,
    deadline: Duration,
) {
    let start = Instant::now();
    loop {
        let count = manager.connection_count().await;
        if count == expected {
            return;
        }
        assert!(
            start.elapsed() <= deadline,
            "Timed out after {deadline:?} waiting for connection_count == {expected} (actual: {count})"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Poll `connected_strategy_count()` until it reaches `expected`, or panic after `deadline`.
async fn wait_for_strategy_count(registry: &ProviderRegistry, expected: usize, deadline: Duration) {
    let start = Instant::now();
    loop {
        let count = registry.connected_strategy_count().await;
        if count == expected {
            return;
        }
        assert!(
            start.elapsed() <= deadline,
            "Timed out after {deadline:?} waiting for connected_strategy_count == {expected} (actual: {count})"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

const TIMEOUT: Duration = Duration::from_secs(2);

#[tokio::test]
async fn disconnect_unregisters_from_connection_manager() {
    let (state, addr, _server) = spawn_gateway().await;
    let manager = state.ws_connection_manager();

    let client = ws_connect(addr).await;
    wait_for_connection_count(manager, 1, TIMEOUT).await;

    drop(client);
    wait_for_connection_count(manager, 0, TIMEOUT).await;

    assert_eq!(manager.connection_count().await, 0);
}

#[tokio::test]
async fn disconnect_unregisters_from_provider_registry() {
    let (state, addr, _server) = spawn_gateway().await;
    let registry = state.provider_registry();

    let client = ws_connect(addr).await;
    wait_for_strategy_count(registry, 1, TIMEOUT).await;

    drop(client);
    wait_for_strategy_count(registry, 0, TIMEOUT).await;

    assert_eq!(registry.connected_strategy_count().await, 0);
}

#[tokio::test]
async fn disconnect_does_not_touch_broker_state() {
    // test_gateway_state() has no adapters registered.
    // If the disconnect path tried to call any broker API, it would
    // fail or panic — the test completing successfully proves broker
    // state is untouched.
    let (state, addr, _server) = spawn_gateway().await;
    let manager = state.ws_connection_manager();

    let client = ws_connect(addr).await;
    wait_for_connection_count(manager, 1, TIMEOUT).await;

    drop(client);
    wait_for_connection_count(manager, 0, TIMEOUT).await;
}

#[tokio::test]
async fn broadcast_after_disconnect_reaches_zero_clients() {
    use tektii_gateway_core::websocket::messages::WsMessage;
    use tektii_gateway_test_support::models::test_quote;

    let (state, addr, _server) = spawn_gateway().await;
    let manager = state.ws_connection_manager();

    let client = ws_connect(addr).await;
    wait_for_connection_count(manager, 1, TIMEOUT).await;

    drop(client);
    wait_for_connection_count(manager, 0, TIMEOUT).await;

    // Broadcasting to zero connections should not panic or error.
    manager
        .broadcast(WsMessage::quote(test_quote("AAPL")))
        .await;

    assert_eq!(manager.connection_count().await, 0);
}

#[tokio::test]
async fn multiple_strategies_disconnect_independently() {
    let (state, addr, _server) = spawn_gateway().await;
    let manager = state.ws_connection_manager();
    let registry = state.provider_registry();

    let client_a = ws_connect(addr).await;
    wait_for_connection_count(manager, 1, TIMEOUT).await;

    let client_b = ws_connect(addr).await;
    wait_for_connection_count(manager, 2, TIMEOUT).await;
    assert_eq!(registry.connected_strategy_count().await, 2);

    drop(client_a);
    wait_for_connection_count(manager, 1, TIMEOUT).await;
    assert_eq!(registry.connected_strategy_count().await, 1);

    drop(client_b);
    wait_for_connection_count(manager, 0, TIMEOUT).await;
    assert_eq!(registry.connected_strategy_count().await, 0);
}

/// Broadcast numbered quotes until the client's queue refuses one.
///
/// Returns the number of quotes that were queued.
async fn overflow_queue(manager: &WsConnectionManager) -> usize {
    use tektii_gateway_core::websocket::messages::WsMessage;
    use tektii_gateway_test_support::models::test_quote;

    for n in 0..100_000 {
        let quote = WsMessage::quote(test_quote(&format!("S{n}")));
        if manager.broadcast(quote).await == 0 {
            return n;
        }
    }
    panic!("the client's queue never filled");
}

#[tokio::test]
async fn slow_strategy_is_closed_with_1013_and_no_gap() {
    use futures_util::StreamExt;
    use tektii_gateway_core::metrics::MetricsHandle;
    use tektii_gateway_core::websocket::messages::WsMessage;
    use tokio_tungstenite::tungstenite::Message;

    // The recorder is process-global; nextest gives each test its own process.
    let metrics = MetricsHandle::try_init().expect("metrics recorder already installed");
    let (state, addr, _server) = spawn_gateway().await;
    let manager = state.ws_connection_manager();

    let mut client = ws_connect(addr).await;
    wait_for_connection_count(manager, 1, TIMEOUT).await;

    overflow_queue(manager).await;
    assert_eq!(manager.broadcast(WsMessage::ping()).await, 0);
    wait_for_connection_count(manager, 0, TIMEOUT).await;
    wait_for_strategy_count(state.provider_registry(), 0, TIMEOUT).await;

    // One disconnect, however many messages it refused.
    let output = metrics.render();
    assert!(
        output.contains("gateway_ws_slow_consumer_disconnects 1\n"),
        "{output}"
    );

    // The strategy resumes reading: an unbroken run of quotes, then the close frame.
    let mut next = 0;
    let close = loop {
        let message = tokio::time::timeout(TIMEOUT, client.next())
            .await
            .expect("connection left open")
            .expect("connection ended without a close frame")
            .expect("read failed");
        match message {
            Message::Text(text) => {
                let quote: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(quote["quote"]["symbol"], format!("S{next}"));
                next += 1;
            }
            Message::Close(frame) => break frame.expect("close frame has a code"),
            other => panic!("unexpected message: {other:?}"),
        }
    };
    assert_eq!(u16::from(close.code), 1013);
}

/// An alert was reported as delivered once it was queued. If the queue is then
/// discarded, the operator must still learn that no strategy received it.
#[tokio::test]
async fn alert_in_a_discarded_queue_counts_as_dropped() {
    use futures_util::StreamExt;
    use tektii_gateway_core::metrics::MetricsHandle;
    use tektii_gateway_core::websocket::messages::{WsErrorCode, WsMessage};
    use tokio_tungstenite::tungstenite::Message;

    let metrics = MetricsHandle::try_init().expect("metrics recorder already installed");
    let (state, addr, _server) = spawn_gateway().await;
    let manager = state.ws_connection_manager();

    let mut client = ws_connect(addr).await;
    wait_for_connection_count(manager, 1, TIMEOUT).await;

    // Unconstrained, so the writer cannot run and send the alert before the queue is full.
    tokio::task::unconstrained(async {
        let alert = WsMessage::error(WsErrorCode::PositionUnprotected, "exit failed");
        assert_eq!(manager.broadcast(alert).await, 1);
        // An ordinary error in the same queue is not a critical alert.
        let ordinary = WsMessage::error(WsErrorCode::InternalError, "ordinary");
        assert_eq!(manager.broadcast(ordinary).await, 1);
        overflow_queue(manager).await;
    })
    .await;

    let first = tokio::time::timeout(TIMEOUT, client.next())
        .await
        .expect("connection left open");
    assert!(
        matches!(first, Some(Ok(Message::Close(Some(_))))),
        "the alert was not discarded: {first:?}"
    );

    let output = metrics.render();
    let dropped: Vec<_> = output
        .lines()
        .filter(|line| line.starts_with("gateway_critical_notifications_dropped_total"))
        .collect();
    assert_eq!(
        dropped,
        [format!(
            "gateway_critical_notifications_dropped_total{{platform=\"{}\"}} 1",
            state.platform().header_value()
        )]
    );
}

/// A client that never reads again leaves the writer stuck on a full socket, so
/// the close frame cannot be written either. The connection must still end.
#[tokio::test]
async fn strategy_that_never_reads_is_disconnected() {
    use tektii_gateway_core::websocket::messages::{WsErrorCode, WsMessage};
    use tokio::io::AsyncReadExt;

    let (state, addr, _server) = spawn_gateway().await;
    let manager = state.ws_connection_manager();

    let client = ws_connect(addr).await;
    wait_for_connection_count(manager, 1, TIMEOUT).await;

    // Large frames, with a pause so the writer fills the socket's own buffers first.
    let large = WsMessage::error(WsErrorCode::InternalError, "x".repeat(1 << 20));
    for _ in 0..64 {
        manager.broadcast(large.clone()).await;
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    overflow_queue(manager).await;
    wait_for_connection_count(manager, 0, TIMEOUT).await;
    wait_for_strategy_count(state.provider_registry(), 0, TIMEOUT).await;

    // Past the gateway's close timeout, the socket itself must be closed: reading
    // what is buffered reaches the end instead of waiting for more.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let tokio_tungstenite::MaybeTlsStream::Plain(mut socket) = client.into_inner() else {
        panic!("expected a plain socket");
    };
    let mut buffer = vec![0; 1 << 20];
    let drained = async {
        // A reset also means the gateway closed the socket.
        while socket.read(&mut buffer).await.is_ok_and(|read| read > 0) {}
    };
    tokio::time::timeout(TIMEOUT, drained)
        .await
        .expect("the gateway left the socket open");
}
