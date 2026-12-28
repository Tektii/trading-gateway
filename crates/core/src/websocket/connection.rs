//! WebSocket connection utilities
//!
//! This module provides core connection management primitives that can be used
//! by both the Tektii engine and live trading proxy implementations.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{RwLock, mpsc};
use uuid::Uuid;

use super::messages::WsMessage;

/// Represents a single WebSocket connection
///
/// This struct contains the essential information for managing a WebSocket connection:
/// - Unique identifier
/// - Message sender channel
/// - Client address
/// - Last activity timestamp for heartbeat monitoring
#[derive(Debug)]
pub struct WsConnection {
    /// Connection unique identifier
    pub id: Uuid,

    /// Message sender channel: the outbound `WsMessage` plus an optional engine
    /// `event_id` (see [`WsConnection::send`]).
    pub sender: mpsc::Sender<(WsMessage, Option<String>)>,

    /// Client socket address
    pub addr: SocketAddr,

    /// Last activity timestamp for heartbeat monitoring
    pub last_activity: Arc<RwLock<Instant>>,

    /// Monotonic timestamp of when the connection was established
    pub connected_at: Instant,
}

impl WsConnection {
    /// Create a new WebSocket connection
    pub fn new(sender: mpsc::Sender<(WsMessage, Option<String>)>, addr: SocketAddr) -> Self {
        Self {
            id: Uuid::new_v4(),
            sender,
            addr,
            last_activity: Arc::new(RwLock::new(Instant::now())),
            connected_at: Instant::now(),
        }
    }

    /// Update last activity timestamp
    pub async fn update_activity(&self) {
        let mut last_activity = self.last_activity.write().await;
        *last_activity = Instant::now();
    }

    /// Check if connection is stale (no activity for timeout duration)
    pub async fn is_stale(&self, timeout: Duration) -> bool {
        let last_activity = self.last_activity.read().await;
        last_activity.elapsed() > timeout
    }

    /// Send a message to this connection, tagged with an optional engine
    /// `event_id` (`None` for live providers and gateway-local events).
    ///
    /// Uses `try_send` on the bounded channel. If the channel is full, the
    /// strategy is too slow to keep up and will be disconnected — returning
    /// `Err` signals the caller to clean up this connection. This is the
    /// industry-standard approach for trading feeds (silent message drops
    /// would leave the strategy trading on a stale world model).
    pub fn send(&self, message: WsMessage, event_id: Option<String>) -> Result<(), String> {
        match self.sender.try_send((message, event_id)) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                metrics::counter!("gateway_ws_slow_consumer_disconnects").increment(1);
                tracing::warn!(
                    connection_id = %self.id,
                    "Client channel full — disconnecting slow consumer"
                );
                Err(format!(
                    "Connection {} channel full — slow consumer",
                    self.id
                ))
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                Err(format!("Connection {} channel closed", self.id))
            }
        }
    }
}

/// Basic WebSocket connection manager
///
/// This provides core connection management functionality that can be used
/// by both the Tektii engine and live trading proxy implementations.
#[derive(Debug, Clone)]
pub struct WsConnectionManager {
    connections: Arc<RwLock<HashMap<Uuid, Arc<WsConnection>>>>,
}

impl WsConnectionManager {
    /// Create a new connection manager
    pub fn new() -> Self {
        Self {
            connections: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Add a new connection
    ///
    /// # Returns
    ///
    /// The UUID of the added connection
    pub async fn add_connection(&self, conn: WsConnection) -> Uuid {
        let id = conn.id;
        {
            let mut connections = self.connections.write().await;
            connections.insert(id, Arc::new(conn));
        }
        metrics::gauge!("gateway_ws_connections_active").increment(1.0);
        tracing::info!(connection_id = %id, "WebSocket connection added");
        id
    }

    /// Remove a connection
    pub async fn remove_connection(&self, id: &Uuid) {
        let mut connections = self.connections.write().await;
        if connections.remove(id).is_some() {
            metrics::gauge!("gateway_ws_connections_active").decrement(1.0);
            tracing::info!(connection_id = %id, "WebSocket connection removed");
        }
    }

    /// Broadcast a message to all connected clients
    ///
    /// # Returns
    ///
    /// The number of clients the message was queued for
    pub async fn broadcast(&self, message: WsMessage) -> usize {
        let connections = self.connections.read().await;
        let mut count = connections.len();

        for (id, conn) in &*connections {
            if let Err(e) = conn.send(message.clone(), None) {
                count -= 1;
                tracing::warn!(
                    connection_id = %id,
                    error = %e,
                    "Failed to send message to connection"
                );
            }
        }

        drop(connections);

        tracing::debug!(
            connection_count = count,
            "Broadcast message to all connections"
        );
        count
    }

    /// Send a message to a specific connection, tagged with an optional engine
    /// `event_id` echoed in the outbound frame (see [`WsConnection::send`]).
    ///
    /// # Returns
    ///
    /// `Ok(())` if message was sent successfully, `Err` if connection not found or send failed
    pub async fn send_to(
        &self,
        id: &Uuid,
        message: WsMessage,
        event_id: Option<String>,
    ) -> Result<(), String> {
        let connections = self.connections.read().await;
        connections.get(id).map_or_else(
            || Err(format!("Connection {id} not found")),
            |conn| {
                conn.send(message, event_id)
                    .map_err(|e| format!("Failed to send message: {e}"))
            },
        )
    }

    /// Get the number of active connections
    pub async fn connection_count(&self) -> usize {
        let connections = self.connections.read().await;
        connections.len()
    }

    /// Update last activity time for a connection
    pub async fn update_activity(&self, id: &Uuid) {
        let connections = self.connections.read().await;
        if let Some(conn) = connections.get(id) {
            conn.update_activity().await;
        }
    }

    /// Get the duration since a connection was established.
    pub async fn get_connection_duration(&self, id: &Uuid) -> Option<Duration> {
        let connections = self.connections.read().await;
        connections.get(id).map(|conn| conn.connected_at.elapsed())
    }

    /// Broadcast a graceful shutdown to all connected strategies.
    ///
    /// Sends a `Disconnecting` event, waits briefly for TCP delivery, then
    /// sends a WebSocket close frame (1001 Going Away) and waits, for at most
    /// one second, until every connection's writer has written it
    /// or the connection is gone. Without that wait the process can end with
    /// the close frame still queued.
    pub async fn broadcast_shutdown(&self) {
        use super::messages::ConnectionEventType;
        use chrono::Utc;

        let count = self.connection_count().await;
        if count == 0 {
            tracing::info!("No connected strategies — skipping shutdown broadcast");
            return;
        }

        tracing::info!(count, "Broadcasting shutdown to connected strategies");

        self.broadcast(WsMessage::Connection {
            event: ConnectionEventType::Disconnecting,
            error: None,
            broker: None,
            gap_duration_ms: None,
            timestamp: Utc::now(),
        })
        .await;

        // Brief pause so the Disconnecting event reaches the client before the close frame.
        tokio::time::sleep(Duration::from_millis(500)).await;

        self.broadcast(WsMessage::Close {
            code: 1001,
            reason: "Gateway shutting down".to_string(),
        })
        .await;

        // A connection's writer drops its receiver once it has written the
        // close frame, or when the connection ends, which resolves `closed()`.
        let senders: Vec<_> = self
            .connections
            .read()
            .await
            .values()
            .map(|conn| conn.sender.clone())
            .collect();
        let written = futures_util::future::join_all(senders.iter().map(mpsc::Sender::closed));
        if tokio::time::timeout(CLOSE_WRITE_TIMEOUT, written)
            .await
            .is_err()
        {
            tracing::warn!(
                timeout_ms = CLOSE_WRITE_TIMEOUT.as_millis(),
                "Close frame not written to every strategy before the timeout"
            );
        }
    }
}

/// Upper bound on how long [`WsConnectionManager::broadcast_shutdown`] waits
/// for close frames to be written, so a slow or dead client cannot hold up
/// shutdown.
const CLOSE_WRITE_TIMEOUT: Duration = Duration::from_secs(1);

impl Default for WsConnectionManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Create a connection and return its receiver for inspecting sent messages.
    fn test_connection(addr: &str) -> (WsConnection, mpsc::Receiver<(WsMessage, Option<String>)>) {
        let (tx, rx) = mpsc::channel(1024);
        let conn = WsConnection {
            id: Uuid::new_v4(),
            sender: tx,
            addr: addr.parse().unwrap(),
            last_activity: Arc::new(tokio::sync::RwLock::new(std::time::Instant::now())),
            connected_at: Instant::now(),
        };
        (conn, rx)
    }

    #[tokio::test(start_paused = true)]
    async fn broadcast_shutdown_sends_disconnecting_then_close() {
        let mgr = WsConnectionManager::new();

        let (conn1, mut rx1) = test_connection("127.0.0.1:1001");
        let (conn2, mut rx2) = test_connection("127.0.0.1:1002");
        mgr.add_connection(conn1).await;
        mgr.add_connection(conn2).await;

        mgr.broadcast_shutdown().await;

        for rx in [&mut rx1, &mut rx2] {
            let (msg1, _) = rx.recv().await.expect("should receive Disconnecting");
            assert!(
                matches!(
                    msg1,
                    WsMessage::Connection {
                        event: super::super::messages::ConnectionEventType::Disconnecting,
                        ..
                    }
                ),
                "expected Disconnecting, got {msg1:?}"
            );

            let (msg2, _) = rx.recv().await.expect("should receive Close");
            assert!(
                matches!(msg2, WsMessage::Close { code: 1001, .. }),
                "expected Close 1001, got {msg2:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn broadcast_shutdown_waits_for_close_frame_to_be_written() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let mgr = WsConnectionManager::new();
        let (conn, mut rx) = test_connection("127.0.0.1:1003");
        mgr.add_connection(conn).await;

        // Stand-in for the connection's writer: it takes a while to write the
        // close frame, then drops its receiver as the real writer does.
        let written = Arc::new(AtomicBool::new(false));
        let writer_written = written.clone();
        let writer = tokio::spawn(async move {
            while let Some((msg, _)) = rx.recv().await {
                if matches!(msg, WsMessage::Close { .. }) {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    writer_written.store(true, Ordering::SeqCst);
                    break;
                }
            }
        });

        mgr.broadcast_shutdown().await;

        assert!(
            written.load(Ordering::SeqCst),
            "broadcast_shutdown returned before the close frame was written"
        );
        writer.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn broadcast_shutdown_is_bounded_when_close_is_never_written() {
        let mgr = WsConnectionManager::new();
        // The receiver is held and never read: a writer that never finishes.
        let (conn, _rx) = test_connection("127.0.0.1:1004");
        mgr.add_connection(conn).await;

        let started = tokio::time::Instant::now();
        mgr.broadcast_shutdown().await;

        assert_eq!(
            started.elapsed(),
            Duration::from_millis(500) + CLOSE_WRITE_TIMEOUT,
            "broadcast_shutdown must give up after the close-write timeout"
        );
    }

    #[tokio::test]
    async fn broadcast_shutdown_with_no_connections_is_noop() {
        let mgr = WsConnectionManager::new();
        // Should not panic or error
        mgr.broadcast_shutdown().await;
        assert_eq!(mgr.connection_count().await, 0);
    }

    #[tokio::test]
    async fn get_connection_duration_returns_elapsed_time() {
        let mgr = WsConnectionManager::new();
        let (conn, _rx) = test_connection("127.0.0.1:5001");
        let id = conn.id;
        mgr.add_connection(conn).await;

        tokio::time::sleep(Duration::from_millis(10)).await;

        let duration = mgr.get_connection_duration(&id).await;
        assert!(duration.is_some(), "expected Some(duration)");
        assert!(
            duration.unwrap() >= Duration::from_millis(10),
            "expected at least 10ms, got {:?}",
            duration.unwrap()
        );
    }

    #[tokio::test]
    async fn get_connection_duration_returns_none_after_removal() {
        let mgr = WsConnectionManager::new();
        let (conn, _rx) = test_connection("127.0.0.1:5002");
        let id = conn.id;
        mgr.add_connection(conn).await;
        mgr.remove_connection(&id).await;

        assert!(mgr.get_connection_duration(&id).await.is_none());
    }

    #[tokio::test]
    async fn send_returns_error_when_channel_full() {
        let (tx, _rx) = mpsc::channel(2);
        let conn = WsConnection {
            id: Uuid::new_v4(),
            sender: tx,
            addr: "127.0.0.1:9999".parse().unwrap(),
            last_activity: Arc::new(RwLock::new(Instant::now())),
            connected_at: Instant::now(),
        };

        assert!(conn.send(WsMessage::ping(), None).is_ok());
        assert!(conn.send(WsMessage::ping(), None).is_ok());

        // Third send should fail — channel full, slow consumer disconnect
        let result = conn.send(WsMessage::ping(), None);
        assert!(result.is_err());
        assert!(
            result.unwrap_err().contains("slow consumer"),
            "error should indicate slow consumer"
        );
    }

    #[tokio::test]
    async fn send_returns_error_when_channel_closed() {
        let (tx, rx) = mpsc::channel(2);
        drop(rx);
        let conn = WsConnection {
            id: Uuid::new_v4(),
            sender: tx,
            addr: "127.0.0.1:9999".parse().unwrap(),
            last_activity: Arc::new(RwLock::new(Instant::now())),
            connected_at: Instant::now(),
        };

        let result = conn.send(WsMessage::ping(), None);
        assert!(result.is_err());
        assert!(
            result.unwrap_err().contains("closed"),
            "error should indicate channel closed"
        );
    }
}
