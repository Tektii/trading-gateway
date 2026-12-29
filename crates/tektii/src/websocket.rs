//! WebSocket provider for the Tektii Engine.
//!
//! Connects to the engine's WebSocket endpoint and routes events through the `EventRouter`.
//!
//! **ACK rule**: every engine event that produces a downstream `WsMessage` registers
//! pending and waits for strategy ACK (engine paces simulation on every emitted
//! event). Engine messages that don't produce a downstream broadcast (`Error`,
//! `Pong`) are immediately ACK'd to the engine — registering them would block
//! simulation time on an event the strategy will never see. An order event held
//! back from the strategy is ACK'd by the registry once it has been routed.
//!
//! Filtering is upstream: the engine validates `SUBSCRIPTIONS` at startup
//! against its instrument catalog and only emits events for the resolved set, so
//! the gateway forwards every event it receives. `filters_events_upstream()`
//! returns `true` to tell the `ProviderRegistry` to skip its own filter. Order
//! events are the exception: the engine may send them for the gateway to place
//! exits with, so the registry forwards them only to a strategy that subscribed.
//!
//! This provider implements the [`WebSocketProvider`] trait, allowing it to be used
//! through the same `connect_from_config()` path as live providers (Alpaca, Binance).

use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive;
use tektii_protocol::rest::Trade;
use tektii_protocol::websocket::{ClientMessage, ServerMessage};
use tokio::sync::{RwLock, mpsc};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use tektii_gateway_core::events::router::{ClosedLot, EventRouter};
use tektii_gateway_core::models::{Bar, Timeframe, TradingPlatform};
use tektii_gateway_core::websocket::error::WebSocketError;
use tektii_gateway_core::websocket::messages::{
    AccountEventType, EventAckMessage, PositionEventType, TradeEventType, WsMessage,
};
use tektii_gateway_core::websocket::provider::{
    EventStream, ProviderConfig, ProviderEvent, WebSocketProvider,
};

use crate::ack_bridge::TektiiAckBridge;
use crate::conversions;

/// WebSocket provider for connecting to the Tektii Engine.
///
/// This provider:
/// 1. Connects to the engine's WebSocket endpoint
/// 2. Receives `ServerMessage` events (Order, Trade, Position, Account, Candle)
/// 3. Translates engine types to gateway types using `conversions`
/// 4. Routes events through `EventRouter` for state management and broadcasting
/// 5. **Implements proper ACK handling** for simulation time synchronization
pub struct TektiiWebSocketProvider {
    /// WebSocket URL for the engine (e.g., "<ws://localhost:8081>")
    ws_url: String,
    /// Event router for processing and broadcasting events
    event_router: Arc<EventRouter>,
    /// Platform identifier
    platform: TradingPlatform,
    /// ACK bridge for coordinating strategy ACKs with the engine.
    /// Created during `connect()` and used by `handle_ack()`.
    ack_bridge: Arc<RwLock<Option<Arc<TektiiAckBridge>>>>,
    /// Cancellation token for graceful shutdown of background tasks.
    cancel_token: CancellationToken,
    /// Owned by the binary; cloned into each ACK bridge, which cancels it
    /// when the strategy acknowledges engine events without their ids.
    idless_ack_token: CancellationToken,
}

impl TektiiWebSocketProvider {
    /// Create a new `TektiiWebSocketProvider`.
    ///
    /// `idless_ack_token` is handed to each ACK bridge the provider creates
    /// and is cancelled if the strategy acknowledges engine events without
    /// their ids; the caller ends the run on it.
    #[must_use]
    pub fn new(
        ws_url: String,
        event_router: Arc<EventRouter>,
        platform: TradingPlatform,
        idless_ack_token: CancellationToken,
    ) -> Self {
        Self {
            ws_url,
            event_router,
            platform,
            ack_bridge: Arc::new(RwLock::new(None)),
            cancel_token: CancellationToken::new(),
            idless_ack_token,
        }
    }

    /// Get the ACK bridge for this provider.
    ///
    /// Returns `None` if `connect()` has not been called yet.
    pub async fn ack_bridge(&self) -> Option<Arc<TektiiAckBridge>> {
        self.ack_bridge.read().await.clone()
    }
}

/// Parse a timeframe string to Timeframe.
///
/// Falls back to the default timeframe (1h) if parsing fails, with a warning log.
fn parse_timeframe(s: &str) -> Timeframe {
    if let Ok(tf) = s.parse() {
        tf
    } else {
        warn!(
            timeframe = %s,
            "Unknown timeframe from engine, defaulting to 1h"
        );
        Timeframe::default()
    }
}

/// Disable Nagle on the engine socket so the gateway's ACK frames aren't held
/// by TCP delayed-ACK.
///
/// The engine paces simulation on `loop.wait_for_ack`. On the multi-symbol path
/// the gateway writes several small ACK frames back-to-back on this socket; with
/// Nagle on, the second frame stalls until the engine's delayed-ACK timer fires
/// (~40 ms), a fixed step independent of payload size. The gateway `AckBridge`
/// forwards ACKs synchronously, so it is not the source — the socket option is.
fn set_engine_socket_nodelay(stream: &tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>) {
    if let Err(e) = stream.get_ref().set_nodelay(true) {
        warn!(error = %e, "Failed to set TCP_NODELAY on engine socket");
    }
}

/// Connect to a Tektii Engine WebSocket endpoint with exponential backoff.
///
/// Retries connection-refused errors up to 60 times with delays from 100ms to 2s.
async fn connect_engine_with_backoff(
    ws_endpoint: &str,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    String,
> {
    const MAX_RETRIES: u32 = 60;
    const INITIAL_DELAY_MS: u64 = 100;
    const MAX_DELAY_MS: u64 = 2000;

    let mut attempt = 0;
    let mut delay_ms = INITIAL_DELAY_MS;

    loop {
        attempt += 1;
        match connect_async(ws_endpoint).await {
            Ok((stream, _response)) => {
                set_engine_socket_nodelay(stream.get_ref());
                if attempt > 1 {
                    info!(attempt, "Connected to engine after retry");
                }
                return Ok(stream);
            }
            Err(e) => {
                let is_connection_refused = e.to_string().contains("Connection refused")
                    || e.to_string().contains("ConnectionRefused");

                if attempt >= MAX_RETRIES || !is_connection_refused {
                    return Err(format!("Failed after {attempt} attempts: {e}"));
                }

                debug!(
                    attempt,
                    delay_ms, "Engine not ready, retrying connection..."
                );
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                delay_ms = (delay_ms * 2).min(MAX_DELAY_MS);
            }
        }
    }
}

/// Errors that can occur in the Tektii WebSocket provider.
#[derive(Debug, thiserror::Error)]
pub enum TektiiWsError {
    #[error("Failed to connect to engine: {0}")]
    ConnectionFailed(String),

    #[error("Connection error: {0}")]
    ConnectionError(String),

    #[error("Failed to send message: {0}")]
    SendFailed(String),
}

#[async_trait]
impl WebSocketProvider for TektiiWebSocketProvider {
    async fn connect(&self, _config: ProviderConfig) -> Result<EventStream, WebSocketError> {
        let (ack_bridge, engine_ack_rx) = TektiiAckBridge::create(self.idless_ack_token.clone());

        {
            let mut bridge_guard = self.ack_bridge.write().await;
            *bridge_guard = Some(ack_bridge.clone());
        }

        let ws_endpoint = format!("{}/ws", self.ws_url);
        info!(url = %ws_endpoint, "Connecting to Tektii Engine WebSocket");

        let ws_stream = connect_engine_with_backoff(&ws_endpoint)
            .await
            .map_err(WebSocketError::ConnectionFailed)?;

        info!("Connected to Tektii Engine WebSocket");

        let (mut write, read) = ws_stream.split();

        let (event_tx, event_rx) = mpsc::unbounded_channel();

        let engine_writer_task = {
            let mut engine_ack_rx = engine_ack_rx;
            tokio::spawn(async move {
                while let Some(event_ids) = engine_ack_rx.recv().await {
                    let ack = ClientMessage::event_ack(event_ids.clone());

                    let ack_json = match serde_json::to_string(&ack) {
                        Ok(json) => json,
                        Err(e) => {
                            error!(
                                error = %e,
                                "Failed to serialize EventAck - this indicates a bug"
                            );
                            continue;
                        }
                    };

                    if let Err(e) = write.send(Message::Text(ack_json.into())).await {
                        error!(error = %e, "Failed to send EventAck to engine");
                        break;
                    }
                    debug!(count = event_ids.len(), "Sent EventAck to engine");
                }
                info!("Engine ACK writer task completed");
            })
        };

        spawn_engine_message_processor(
            read,
            EngineMessageProcessorContext {
                event_tx,
                event_router: self.event_router.clone(),
                platform: self.platform,
                cancel_token: self.cancel_token.clone(),
                ack_bridge: ack_bridge.clone(),
                engine_writer_task,
            },
        );

        Ok(event_rx)
    }

    async fn subscribe(
        &self,
        _symbols: Vec<String>,
        _event_types: Vec<String>,
    ) -> Result<(), WebSocketError> {
        debug!("Tektii provider does not support dynamic subscriptions");
        Ok(())
    }

    async fn unsubscribe(&self, _symbols: Vec<String>) -> Result<(), WebSocketError> {
        debug!("Tektii provider does not support dynamic unsubscriptions");
        Ok(())
    }

    /// Handle incoming acknowledgment from strategy.
    ///
    /// **CRITICAL**: Unlike live providers where ACKs are informational only,
    /// Tektii ACKs are essential for engine time synchronization.
    async fn handle_ack(&self, ack: EventAckMessage) -> Result<(), WebSocketError> {
        let bridge = self.ack_bridge.read().await;

        if let Some(ref b) = *bridge {
            debug!(
                events_processed = ack.events_processed.len(),
                "Forwarding strategy ACK to engine"
            );
            b.handle_strategy_ack(&ack.events_processed).await;
        } else {
            warn!("handle_ack called before connect() - ACK bridge not initialized");
        }

        Ok(())
    }

    async fn disconnect(&self) -> Result<(), WebSocketError> {
        info!("Disconnecting Tektii WebSocket provider");
        self.cancel_token.cancel();

        {
            let mut bridge_guard = self.ack_bridge.write().await;
            *bridge_guard = None;
        }

        Ok(())
    }

    async fn reconnect(&self) -> Result<EventStream, WebSocketError> {
        Err(WebSocketError::ProviderError(
            "Tektii engine provider does not support reconnection".to_string(),
        ))
    }

    fn supports_reconnection(&self) -> bool {
        false
    }

    fn end_of_stream_is_completion(&self) -> bool {
        // The engine closes its stream when a backtest finishes replaying. The
        // gateway must surface that as a clean `backtest_complete` terminal, not
        // a broker drop, so connected strategies (e.g. the canary capture) can
        // finalize and flush their dataset.
        true
    }

    fn filters_events_upstream(&self) -> bool {
        // Engine validates `SUBSCRIPTIONS` at startup and only emits events for
        // the resolved instrument/timeframe set; the gateway must forward every
        // event without re-applying its own (weaker-pattern-semantics) filter.
        // The registry still holds back order events nobody subscribed to.
        true
    }
}

/// Context for the engine message processor background task.
struct EngineMessageProcessorContext {
    event_tx: mpsc::UnboundedSender<ProviderEvent>,
    event_router: Arc<EventRouter>,
    platform: TradingPlatform,
    cancel_token: CancellationToken,
    ack_bridge: Arc<TektiiAckBridge>,
    engine_writer_task: tokio::task::JoinHandle<()>,
}

/// Spawn the background task that reads engine WebSocket messages, routes them
/// through the `EventRouter`, and forwards them to the strategy event stream.
fn spawn_engine_message_processor(
    mut read: futures_util::stream::SplitStream<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    >,
    ctx: EngineMessageProcessorContext,
) {
    let EngineMessageProcessorContext {
        event_tx,
        event_router,
        platform,
        cancel_token,
        ack_bridge,
        engine_writer_task,
    } = ctx;

    tokio::spawn(async move {
        let mut last_trade = None;
        loop {
            tokio::select! {
                () = cancel_token.cancelled() => {
                    info!("Tektii WebSocket provider cancelled");
                    break;
                }
                msg_result = read.next() => {
                    match msg_result {
                        Some(Ok(Message::Text(text))) => {
                            match serde_json::from_str::<ServerMessage>(&text) {
                                Ok(server_msg) => {
                                    let event_id = server_msg.event_id().map(String::from);
                                    let ws_msg = server_message_to_ws_message(&server_msg, platform);

                                    if let Some(id) = &event_id {
                                        // Events that produce a downstream broadcast pace
                                        // simulation on strategy ACK. Events that do not
                                        // (Error, Pong-with-event_id) must be ACK'd
                                        // immediately — the strategy will never see them
                                        // and registering pending would deadlock the
                                        // engine.
                                        if ws_msg.is_some() {
                                            ack_bridge.register_pending(id.clone()).await;
                                            debug!(event_id = %id, "Event registered pending, waiting for strategy ACK");
                                        } else {
                                            ack_bridge.immediate_ack(id.clone());
                                            debug!(event_id = %id, "Event has no downstream broadcast, immediate ACK");
                                        }
                                    }

                                    handle_server_message(&server_msg, &event_router);
                                    note_liquidated_lot(&server_msg, last_trade.as_ref(), &event_router);
                                    if let ServerMessage::Trade { trade, .. } = server_msg {
                                        last_trade = Some(trade);
                                    }

                                    // The envelope carries the engine event_id so the
                                    // registry can call `AckBridge::mark_sent` after
                                    // `connection_manager.send_to` returns Ok — closing the race
                                    // where a strategy ACK arrives between WS-read and broadcast.
                                    if let Some(ws_msg) = ws_msg {
                                        let envelope = match event_id {
                                            Some(id) => ProviderEvent::engine(ws_msg, id),
                                            None => ProviderEvent::live(ws_msg),
                                        };
                                        if event_tx.send(envelope).is_err() {
                                            warn!("Event stream closed, stopping message processor");
                                            break;
                                        }
                                    }
                                },
                                Err(e) => {
                                    warn!(error = %e, text = %text, "Failed to parse ServerMessage");
                                },
                            }
                        },
                        Some(Ok(Message::Ping(data))) => {
                            debug!(
                                len = data.len(),
                                "Received ping from engine"
                            );
                        },
                        Some(Ok(Message::Pong(_))) => {
                            debug!("Received pong from engine");
                        },
                        Some(Ok(Message::Close(frame))) => {
                            info!(frame = ?frame, "Engine WebSocket closed");
                            break;
                        },
                        Some(Ok(Message::Binary(data))) => {
                            warn!(len = data.len(), "Unexpected binary message from engine");
                        },
                        Some(Ok(Message::Frame(_))) => {},
                        Some(Err(e)) => {
                            error!(error = %e, "WebSocket error");
                            break;
                        },
                        None => {
                            warn!("Engine WebSocket stream ended");
                            break;
                        }
                    }
                }
            }
        }

        engine_writer_task.abort();
        info!("Tektii WebSocket provider message processor stopped");
    });
}

/// Convert a `ServerMessage` to `WsMessage` for subscription filter checking and broadcasting.
fn server_message_to_ws_message(
    msg: &ServerMessage,
    platform: TradingPlatform,
) -> Option<WsMessage> {
    match msg {
        ServerMessage::Order { event, order, .. } => {
            let api_order = conversions::engine_order_to_api(order);
            let api_event = conversions::engine_order_event_type_to_api(*event);
            Some(WsMessage::Order {
                event: api_event,
                order: api_order,
                parent_order_id: None,
                timestamp: Utc::now(),
            })
        }
        ServerMessage::Trade { trade, .. } => {
            let api_trade = conversions::engine_trade_to_api(trade);
            Some(WsMessage::Trade {
                event: TradeEventType::TradeFilled,
                trade: api_trade,
                timestamp: Utc::now(),
            })
        }
        ServerMessage::Position { position, .. } => {
            let api_position = conversions::engine_position_to_api(position);
            Some(WsMessage::Position {
                event: PositionEventType::PositionModified,
                position: api_position,
                timestamp: Utc::now(),
            })
        }
        ServerMessage::Account { account, .. } => {
            let api_account = conversions::engine_account_to_api(account);
            Some(WsMessage::Account {
                event: AccountEventType::BalanceUpdated,
                account: api_account,
                timestamp: Utc::now(),
            })
        }
        ServerMessage::Candle {
            symbol,
            timeframe,
            timestamp,
            open,
            high,
            low,
            close,
            volume,
            ..
        } => {
            let tf = parse_timeframe(timeframe);
            let bar = Bar {
                symbol: symbol.clone(),
                provider: "tektii".to_string(),
                timeframe: tf,
                timestamp: conversions::unix_ms_to_datetime(*timestamp),
                open: *open,
                high: *high,
                low: *low,
                close: *close,
                volume: Decimal::from_f64(*volume).unwrap_or_default(),
            };
            Some(WsMessage::Candle {
                bar,
                timestamp: Utc::now(),
            })
        }
        ServerMessage::BacktestComplete { .. } => {
            // Relay the engine's positive end-of-backtest terminal to strategies.
            // Producing a downstream `WsMessage` means the message processor
            // registers its `event_id` pending and the registry broadcasts it;
            // the strategy's resulting ACK is then auto-correlated by the
            // `TektiiAckBridge` and relayed back to the engine as the flush-ack
            // — the engine blocks teardown on that ack so a capture sidecar can
            // flush its dataset before the run is torn down.
            Some(WsMessage::backtest_complete(platform))
        }
        ServerMessage::Error { .. } | ServerMessage::Pong => None,
    }
}

/// Tell the router which order opened a liquidated lot of a netted position.
///
/// The engine sends the closed trade and then a position event that carries the trade's
/// id, although the position goes by another.
fn note_liquidated_lot(
    msg: &ServerMessage,
    last_trade: Option<&Trade>,
    event_router: &EventRouter,
) {
    if let ServerMessage::Position { position, .. } = msg
        && position.quantity.is_zero()
        && let Some(trade) = last_trade
        && trade.id == position.id
        && trade.position_id.as_ref().is_some_and(|id| *id != trade.id)
    {
        event_router.note_closed_lot(ClosedLot {
            symbol: trade.symbol.clone(),
            order_id: trade.order_id.clone(),
            quantity: trade.quantity,
        });
    }
}

/// Handle a `ServerMessage` from the engine by routing through `EventRouter`.
fn handle_server_message(msg: &ServerMessage, event_router: &Arc<EventRouter>) {
    match msg {
        ServerMessage::Order {
            event_id,
            event,
            order,
        } => {
            debug!(
                event_id = %event_id,
                order_id = %order.id,
                event = ?event,
                "Received Order event from engine"
            );

            let api_order = conversions::engine_order_to_api(order);
            let api_event = conversions::engine_order_event_type_to_api(*event);

            let router = event_router.clone();
            tokio::spawn(async move {
                router.handle_order_event(api_event, &api_order, None).await;
            });
        }

        ServerMessage::Trade { event_id, trade } => {
            debug!(
                event_id = %event_id,
                trade_id = %trade.id,
                "Received Trade event from engine"
            );
            // Trade events are broadcast directly via EventStream
        }

        ServerMessage::Position { event_id, position } => {
            debug!(
                event_id = %event_id,
                position_id = %position.id,
                "Received Position event from engine"
            );
            // Left to the registry, which routes events in order. A position that is
            // reported closed must not be looked at before the fill that closed it.
        }

        ServerMessage::Account {
            event_id,
            event,
            account,
        } => {
            debug!(
                event_id = %event_id,
                event = ?event,
                balance = %account.balance,
                "Received Account event from engine"
            );
            // Account events are broadcast directly via EventStream
        }

        ServerMessage::Candle {
            event_id,
            symbol,
            timeframe,
            ..
        } => {
            debug!(
                event_id = %event_id,
                symbol = %symbol,
                timeframe = %timeframe,
                "Received Candle event from engine"
            );
            // Candle events are broadcast directly via EventStream
        }

        ServerMessage::Error {
            event_id,
            code,
            message,
        } => {
            error!(
                event_id = %event_id,
                code = %code,
                message = %message,
                "Received Error event from engine"
            );
        }

        ServerMessage::Pong => {
            debug!("Received Pong from engine");
        }

        ServerMessage::BacktestComplete { event_id } => {
            // No router state to update — the terminal is broadcast directly via
            // EventStream (like Trade/Account/Candle). The strategy's flush-ack
            // is relayed back to the engine through the normal ACK path.
            debug!(
                event_id = %event_id,
                "Received end-of-backtest terminal from engine"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::connect_engine_with_backoff;

    /// After connecting, the engine socket must have TCP_NODELAY enabled so the
    /// gateway's ACK frames aren't held ~40ms by TCP delayed-ACK on the
    /// multi-symbol path. Drives the real connect path against a loopback
    /// WebSocket server and asserts the option on the returned socket — this
    /// covers the wiring in `connect_engine_with_backoff`, not just the helper.
    #[tokio::test]
    async fn connect_enables_tcp_nodelay_on_engine_socket() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("local addr");

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            tokio_tungstenite::accept_async(tcp)
                .await
                .expect("server handshake")
        });

        let endpoint = format!("ws://{addr}");
        let stream = connect_engine_with_backoff(&endpoint)
            .await
            .expect("connect to loopback engine");

        assert!(
            stream.get_ref().get_ref().nodelay().expect("read nodelay"),
            "connect must enable TCP_NODELAY on the engine socket so ACK frames \
             are not held by delayed-ACK"
        );

        let _ = server.await;
    }
}
