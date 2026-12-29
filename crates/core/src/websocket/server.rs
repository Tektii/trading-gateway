//! WebSocket server handler for streaming trading events to strategies.
//!
//! This module provides the WebSocket handler mounted at `/v1/ws` on the
//! main Axum router. Unlike the original proxy which ran a separate WS server,
//! the gateway uses a single-port design.
//!
//! Strategies connect via WebSocket and immediately start receiving market
//! events from all registered providers. No handshake or configuration
//! message is required.

#![allow(clippy::missing_errors_doc)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket, close_code};
use axum::extract::{ConnectInfo, State, WebSocketUpgrade};
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::api::state::GatewayState;
use crate::models::TradingPlatform;
use crate::websocket::connection::{WsConnection, WsConnectionManager};
use crate::websocket::messages::{DataStalenessEventType, WsErrorCode, WsMessage};
use crate::websocket::registry::ProviderRegistry;

/// Per-client outbound message buffer capacity.
///
/// When full, the strategy is disconnected (slow consumer protection).
/// 1024 messages provides ~10 seconds of headroom at typical market data rates.
const WS_CLIENT_CHANNEL_CAPACITY: usize = 1024;

/// How long a slow consumer gets to read up to its close frame and answer it.
/// The frame waits behind everything already in the socket's buffers, so a
/// strategy that has stopped reading, or is still too slow to get through them
/// in time, has its socket dropped without seeing the frame.
const SLOW_CONSUMER_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// WebSocket upgrade handler.
///
/// Mounted at `/v1/ws` on the main gateway router. Accepts WebSocket
/// upgrade requests and delegates to [`handle_socket`].
pub fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<GatewayState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    info!("WebSocket connection request from {}", addr);

    let connection_manager = state.ws_connection_manager().clone();
    let provider_registry = state.provider_registry().clone();
    let platform = state.platform();

    ws.on_upgrade(move |socket| {
        handle_socket(
            socket,
            connection_manager,
            provider_registry,
            platform,
            addr,
        )
    })
}

/// Handle individual WebSocket connection.
///
/// Connection is immediately ready upon establishment - no handshake required.
/// Strategies should treat a successful WebSocket connection as "ready" and
/// immediately start receiving market events.
async fn handle_socket(
    socket: WebSocket,
    connection_manager: Arc<WsConnectionManager>,
    provider_registry: Arc<ProviderRegistry>,
    platform: TradingPlatform,
    addr: SocketAddr,
) {
    let conn_id = Uuid::new_v4();
    info!("New WebSocket connection from {} (ID: {})", addr, conn_id);

    let (ws_sender, ws_receiver) = socket.split();

    // Each outbound item is a `WsMessage` plus an optional engine `event_id`
    // injected into the frame at serialization.
    let (tx, rx) = mpsc::channel::<(WsMessage, Option<String>)>(WS_CLIENT_CHANNEL_CAPACITY);

    let slow_consumer = CancellationToken::new();
    let connection = WsConnection {
        id: conn_id,
        sender: tx,
        addr,
        last_activity: Arc::new(tokio::sync::RwLock::new(std::time::Instant::now())),
        connected_at: std::time::Instant::now(),
        slow_consumer: slow_consumer.clone(),
    };

    connection_manager.add_connection(connection).await;
    info!("Connection {} registered with manager", conn_id);

    provider_registry
        .register_strategy_connection(conn_id)
        .await;

    let platforms = provider_registry.connected_platforms().await;
    info!("Connection {} ready, providers = {:?}", conn_id, platforms);

    // Send current outage and staleness state so the strategy knows if data is stale
    for platform in &platforms {
        for msg in provider_registry.outage_so_far(*platform).await {
            let _ = connection_manager.send_to(&conn_id, msg, None).await;
        }
        if let Some(stale) = provider_registry.get_staleness_with_times(*platform).await
            && !stale.is_empty()
        {
            let symbols: Vec<String> = stale.iter().map(|(s, _)| s.clone()).collect();
            let earliest_stale = stale
                .iter()
                .map(|(_, t)| *t)
                .min()
                .expect("stale is non-empty");
            let msg = WsMessage::DataStaleness {
                event: DataStalenessEventType::Stale,
                symbols,
                stale_since: Some(earliest_stale),
                broker: Some(platform.to_string()),
                timestamp: chrono::Utc::now(),
            };
            let _ = connection_manager.send_to(&conn_id, msg, None).await;
        }
    }

    handle_connection(
        conn_id,
        ws_sender,
        ws_receiver,
        rx,
        slow_consumer,
        connection_manager,
        provider_registry,
        platform,
        addr,
    )
    .await;
}

/// Serialize an outbound frame, injecting the engine `event_id` when present.
///
/// The id is added as a top-level field alongside the internally-tagged `type`
/// so the backtest SDK's `BaseEvent.event_id` reads it and echoes it back in
/// `events_processed`, distinguishing engine-paced ACKs from gateway-local ones.
fn serialize_frame(msg: &WsMessage, event_id: Option<&str>) -> Result<String, serde_json::Error> {
    let Some(id) = event_id else {
        return serde_json::to_string(msg);
    };
    let mut value = serde_json::to_value(msg)?;
    if let serde_json::Value::Object(map) = &mut value {
        map.insert(
            "event_id".to_owned(),
            serde_json::Value::String(id.to_owned()),
        );
    }
    serde_json::to_string(&value)
}

/// Write queued messages to the socket until the queue closes, a `Close` is
/// written or a write fails.
async fn write_messages(
    conn_id: Uuid,
    ws_sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    rx: &mut mpsc::Receiver<(WsMessage, Option<String>)>,
    connection_manager: &WsConnectionManager,
) {
    while let Some((msg, event_id)) = rx.recv().await {
        // Intercept Close variant — send WebSocket close frame, not JSON
        if let WsMessage::Close { code, reason } = msg {
            debug!("Sending close frame to {} (code={})", conn_id, code);
            let close_frame = CloseFrame {
                code,
                reason: reason.into(),
            };
            let _ = ws_sender.send(Message::Close(Some(close_frame))).await;
            break;
        }

        match serialize_frame(&msg, event_id.as_deref()) {
            Ok(json) => {
                debug!("Sending message to {}: {:?}", conn_id, msg);
                if let Err(e) = ws_sender.send(Message::Text(json.into())).await {
                    error!("Failed to send message to {}: {}", conn_id, e);
                    break;
                }

                connection_manager.update_activity(&conn_id).await;
            }
            Err(e) => {
                error!("Failed to serialize message: {}", e);
            }
        }
    }
}

/// Discard what is queued for a slow consumer, reporting each critical alert in it.
///
/// Queueing an alert counted as delivering it, so nothing else reports the loss.
async fn discard_queue(
    conn_id: Uuid,
    rx: &mut mpsc::Receiver<(WsMessage, Option<String>)>,
    platform: TradingPlatform,
) {
    rx.close();
    while let Some((msg, _)) = rx.recv().await {
        if let WsMessage::Error {
            code:
                code @ (WsErrorCode::PositionUnprotected
                | WsErrorCode::Liquidation
                | WsErrorCode::OcoDoubleExit),
            message,
            details,
            ..
        } = msg
        {
            metrics::counter!(
                "gateway_critical_notifications_dropped_total",
                "platform" => platform.header_value()
            )
            .increment(1);
            error!(
                connection_id = %conn_id,
                ?code,
                message,
                ?details,
                "CRITICAL: notification dropped — it was still queued when its slow strategy was disconnected"
            );
        }
    }
}

/// Handle an established WebSocket connection.
///
/// Manages bidirectional message flow between the strategy and providers.
#[allow(clippy::too_many_arguments)]
async fn handle_connection(
    conn_id: Uuid,
    mut ws_sender: futures_util::stream::SplitSink<WebSocket, Message>,
    mut ws_receiver: futures_util::stream::SplitStream<WebSocket>,
    mut rx: mpsc::Receiver<(WsMessage, Option<String>)>,
    slow_consumer: CancellationToken,
    connection_manager: Arc<WsConnectionManager>,
    provider_registry: Arc<ProviderRegistry>,
    platform: TradingPlatform,
    addr: SocketAddr,
) {
    debug!(
        "Starting message handling for configured connection {}",
        conn_id
    );

    let manager_clone = connection_manager.clone();
    let writer_slow_consumer = slow_consumer.clone();
    let mut send_task = tokio::spawn(async move {
        tokio::select! {
            biased;
            // What is still queued is discarded: the strategy has a gap either way,
            // and the close frame is what tells it so.
            () = writer_slow_consumer.cancelled() => {
                discard_queue(conn_id, &mut rx, platform).await;
                let close_frame = CloseFrame {
                    code: close_code::AGAIN,
                    reason: "Slow consumer".into(),
                };
                let _ = ws_sender.send(Message::Close(Some(close_frame))).await;
            }
            () = write_messages(conn_id, &mut ws_sender, &mut rx, &manager_clone) => {}
        }
        debug!("Send task for connection {} completed", conn_id);
    });

    let manager_clone = connection_manager.clone();
    let registry_clone = provider_registry.clone();
    loop {
        let result = tokio::select! {
            biased;
            () = slow_consumer.cancelled() => {
                metrics::counter!("gateway_ws_slow_consumer_disconnects").increment(1);
                warn!(
                    connection_id = %conn_id,
                    "Client channel full — disconnecting slow consumer"
                );
                break;
            }
            result = ws_receiver.next() => result,
        };
        match result {
            Some(Ok(msg)) => {
                if let Err(e) =
                    handle_client_message(msg, &conn_id, &manager_clone, &registry_clone).await
                {
                    warn!("Error handling message from {}: {}", conn_id, e);
                }

                manager_clone.update_activity(&conn_id).await;
            }
            Some(Err(e)) => {
                warn!("WebSocket error from {}: {}", conn_id, e);
                break;
            }
            None => break,
        }
    }

    // Strategy disconnect cleanup.
    //
    // Broker-side state (open positions, pending orders) is intentionally left
    // untouched. The gateway is transport infrastructure, not a risk manager.
    // Strategies are responsible for managing their own positions across
    // reconnections.

    // Compute duration before removing the connection (removal drops the object)
    let connection_duration_secs = manager_clone
        .get_connection_duration(&conn_id)
        .await
        .map(|d| d.as_secs());

    registry_clone.unregister_strategy_connection(conn_id).await;
    let remaining_strategies = registry_clone.connected_strategy_count().await;
    manager_clone.remove_connection(&conn_id).await;

    if slow_consumer.is_cancelled() {
        // Keep reading until the strategy answers the close frame: dropping a
        // socket with unread input resets it, which can lose the frame.
        let drain = async { while let Some(Ok(_)) = ws_receiver.next().await {} };
        let _ = tokio::time::timeout(SLOW_CONSUMER_CLOSE_TIMEOUT, async {
            tokio::join!(&mut send_task, drain)
        })
        .await;
    }
    send_task.abort();

    info!(
        conn_id = %conn_id,
        remote_addr = %addr,
        duration_secs = ?connection_duration_secs,
        remaining_strategies = remaining_strategies,
        broker_state = "untouched",
        "Strategy disconnected"
    );
}

/// Handle incoming messages from client (strategy).
async fn handle_client_message(
    msg: Message,
    conn_id: &Uuid,
    _manager: &Arc<WsConnectionManager>,
    registry: &Arc<ProviderRegistry>,
) -> Result<(), String> {
    match msg {
        Message::Text(text) => {
            debug!("Received text message from {}: {}", conn_id, text);

            match serde_json::from_str::<WsMessage>(&text) {
                Ok(ws_msg) => {
                    handle_ws_message(ws_msg, conn_id, registry).await?;
                }
                Err(e) => {
                    warn!("Failed to parse message from {}: {}", conn_id, e);
                    return Err(format!("Invalid message format: {e}"));
                }
            }
        }
        Message::Binary(data) => {
            debug!(
                "Received binary message from {} ({} bytes)",
                conn_id,
                data.len()
            );
            warn!("Binary messages not supported, ignoring");
        }
        Message::Ping(_data) => {
            debug!("Received Ping from {}", conn_id);
            // Axum automatically responds to Ping with Pong
        }
        Message::Pong(_) => {
            debug!("Received Pong from {}", conn_id);
        }
        Message::Close(frame) => {
            info!("Received Close frame from {}: {:?}", conn_id, frame);
        }
    }

    Ok(())
}

/// Handle parsed WebSocket message.
async fn handle_ws_message(
    msg: WsMessage,
    conn_id: &Uuid,
    registry: &Arc<ProviderRegistry>,
) -> Result<(), String> {
    if let WsMessage::EventAck {
        events_processed, ..
    } = msg
    {
        debug!(
            events_processed = events_processed.len(),
            "Received EventAck from strategy {}", conn_id
        );
        registry.handle_strategy_ack(&events_processed).await;
    } else {
        warn!("Unexpected message type from client {}: {:?}", conn_id, msg);
    }
    Ok(())
}
