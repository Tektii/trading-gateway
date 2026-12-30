//! Saxo Bank WebSocket streaming provider.
//!
//! Connects to Saxo's proprietary binary WebSocket streaming API and translates
//! events into the standard [`WsMessage`] format. Follows Saxo's subscription
//! model: create subscriptions via REST, receive delta updates over WebSocket.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use futures_util::StreamExt;
use reqwest::header::AUTHORIZATION;
use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive;
use tokio::net::TcpStream;
use tokio::sync::{Mutex, Notify, RwLock, mpsc};
use tokio_tungstenite::tungstenite::http::Request;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use super::auth::EXPIRY_BUFFER;
use super::delta::SnapshotStore;
use super::error::SaxoError;
use super::http::SaxoHttpClient;
use super::instruments::SaxoInstrumentMap;
use super::streaming::parse_frame;
use super::types::{
    SaxoActivitySubscriptionArguments, SaxoActivitySubscriptionRequest, SaxoClientResponse,
    SaxoNetPositionSubscriptionArguments, SaxoNetPositionSubscriptionRequest, SaxoOrder,
    SaxoPortfolioSubscriptionArguments, SaxoPortfolioSubscriptionRequest,
    SaxoSubscriptionArguments, SaxoSubscriptionRequest, SaxoSubscriptionResponse,
};
use crate::adapter::{ASSET_TYPES, SaxoAdapter};
use crate::credentials::SaxoCredentials;
use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::limit_close;
use tektii_gateway_core::models::{Account, Order, OrderStatus, Quote, TradingPlatform};
use tektii_gateway_core::websocket::error::WebSocketError;
use tektii_gateway_core::websocket::messages::{
    AccountEventType, ConnectionEventType, EventAckMessage, InternalTradingEvent, OrderEventType,
    WsErrorCode, WsMessage,
};
use tektii_gateway_core::websocket::provider::{
    EventStream, ProviderConfig, ProviderEvent, WebSocketProvider,
};

const SAXO_SIM_WS_URL: &str = "wss://sim-streaming.saxobank.com/sim/oapi/streaming/ws";
const SAXO_LIVE_WS_URL: &str = "wss://live-streaming.saxobank.com/oapi/streaming/ws";

const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long before its token expires a stream is given a new one. Saxo's tokens last
/// 20 minutes.
const TOKEN_REAUTH_MARGIN: Duration = Duration::from_secs(300);

/// Least time between two attempts to give a stream a new token.
const TOKEN_REAUTH_PAUSE: Duration = Duration::from_secs(30);

const BALANCE_REFERENCE_ID: &str = "balance_account";
const ORDER_REFERENCE_ID: &str = "orders_account";
const NET_POSITION_REFERENCE_ID: &str = "net_positions";

/// Pause between two checks of the limit closes. A check takes up to 5 seconds
/// and 9 requests with one limit close waiting, 3 more for each other one, and
/// Saxo allows 120 requests a minute.
const LIMIT_CLOSE_CHECK_PAUSE: Duration = Duration::from_secs(5);

/// Margin utilisation threshold for warning (80%).
const MARGIN_WARNING_THRESHOLD: f64 = 80.0;

/// Margin utilisation threshold for critical warning (90%).
const MARGIN_CRITICAL_THRESHOLD: f64 = 90.0;

/// Margin utilisation threshold for margin call (100%).
const MARGIN_CALL_THRESHOLD: f64 = 100.0;

const MARGIN_DEBOUNCE: Duration = Duration::from_secs(60);

struct SubscriptionEntry {
    symbol: String,
    #[allow(dead_code)]
    uic: u32,
    #[allow(dead_code)]
    asset_type: String,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct HeartbeatEntry {
    reference_id: String,
    reason: String,
}

struct MarginMonitor {
    warning_80: Option<tokio::time::Instant>,
    warning_90: Option<tokio::time::Instant>,
    margin_call: Option<tokio::time::Instant>,
}

impl MarginMonitor {
    fn new() -> Self {
        Self {
            warning_80: None,
            warning_90: None,
            margin_call: None,
        }
    }

    fn check_utilisation(&mut self, utilisation_pct: f64) -> Vec<(AccountEventType, String)> {
        let now = tokio::time::Instant::now();
        let mut events = Vec::new();

        if utilisation_pct >= MARGIN_CALL_THRESHOLD {
            if Self::should_emit(self.margin_call, now) {
                self.margin_call = Some(now);
                events.push((
                    AccountEventType::MarginCall,
                    format!(
                        "Margin call: utilisation at {utilisation_pct:.1}% (>= {MARGIN_CALL_THRESHOLD}%)"
                    ),
                ));
            }
        } else if utilisation_pct >= MARGIN_CRITICAL_THRESHOLD {
            if Self::should_emit(self.warning_90, now) {
                self.warning_90 = Some(now);
                events.push((
                    AccountEventType::MarginWarning,
                    format!(
                        "Critical margin warning: utilisation at {utilisation_pct:.1}% (>= {MARGIN_CRITICAL_THRESHOLD}%)"
                    ),
                ));
            }
        } else if utilisation_pct >= MARGIN_WARNING_THRESHOLD
            && Self::should_emit(self.warning_80, now)
        {
            self.warning_80 = Some(now);
            events.push((
                AccountEventType::MarginWarning,
                format!(
                    "Margin warning: utilisation at {utilisation_pct:.1}% (>= {MARGIN_WARNING_THRESHOLD}%)"
                ),
            ));
        }

        events
    }

    fn should_emit(last_emitted: Option<tokio::time::Instant>, now: tokio::time::Instant) -> bool {
        match last_emitted {
            Some(last) => now.duration_since(last) >= MARGIN_DEBOUNCE,
            None => true,
        }
    }
}

/// Saxo Bank WebSocket streaming provider implementing [`WebSocketProvider`].
pub struct SaxoWebSocketProvider {
    platform: TradingPlatform,
    snapshot_store: Arc<SnapshotStore>,
    subscriptions: Arc<Mutex<HashMap<String, SubscriptionEntry>>>,
    /// Ends the tasks of the current connection. Each connection has its own.
    connection: parking_lot::Mutex<CancellationToken>,
    context_id: Arc<Mutex<Option<String>>>,
    event_tx: Arc<RwLock<Option<mpsc::UnboundedSender<ProviderEvent>>>>,
    http_client: Arc<SaxoHttpClient>,
    instrument_map: Arc<RwLock<Option<Arc<SaxoInstrumentMap>>>>,
    ws_url: String,
    account_key: String,
    stored_config: Arc<RwLock<Option<ProviderConfig>>>,
    /// Set to have limit closes checked whenever a position changes.
    adapter: Option<Arc<SaxoAdapter>>,
}

impl SaxoWebSocketProvider {
    /// Create a new Saxo WebSocket provider from credentials.
    pub fn new(
        credentials: &SaxoCredentials,
        platform: TradingPlatform,
    ) -> Result<Self, SaxoError> {
        let http_client = SaxoHttpClient::new(credentials, platform)?;

        let ws_url = credentials
            .ws_url
            .clone()
            .unwrap_or_else(|| match platform {
                TradingPlatform::SaxoLive => SAXO_LIVE_WS_URL.to_string(),
                _ => SAXO_SIM_WS_URL.to_string(),
            });

        Ok(Self {
            platform,
            snapshot_store: Arc::new(SnapshotStore::new()),
            subscriptions: Arc::new(Mutex::new(HashMap::new())),
            connection: parking_lot::Mutex::new(CancellationToken::new()),
            context_id: Arc::new(Mutex::new(None)),
            event_tx: Arc::new(RwLock::new(None)),
            http_client: Arc::new(http_client),
            instrument_map: Arc::new(RwLock::new(None)),
            ws_url,
            account_key: credentials.account_key.clone(),
            stored_config: Arc::new(RwLock::new(None)),
            adapter: None,
        })
    }

    /// Cancel limit closes through `adapter` once their position has gone, and share
    /// its instruments and its access token.
    ///
    /// Saxo accepts a refresh token once, so of two copies only one could be renewed.
    #[must_use]
    pub fn with_adapter(mut self, adapter: Arc<SaxoAdapter>) -> Self {
        self.http_client = adapter.http_client();
        self.instrument_map = Arc::new(RwLock::new(Some(adapter.instrument_map())));
        self.adapter = Some(adapter);
        self
    }

    async fn create_price_subscription(
        &self,
        context_id: &str,
        reference_id: &str,
        uic: u32,
        asset_type: &str,
    ) -> Result<SaxoSubscriptionResponse, SaxoError> {
        let request = SaxoSubscriptionRequest {
            arguments: SaxoSubscriptionArguments {
                uic,
                asset_type: asset_type.to_string(),
            },
            context_id: context_id.to_string(),
            reference_id: reference_id.to_string(),
            refresh_rate: 0,
        };

        let response: SaxoSubscriptionResponse = self
            .http_client
            .post("/trade/v1/infoprices/subscriptions", &request)
            .await
            .map_err(|e| SaxoError::SubscriptionFailed {
                reference_id: reference_id.to_string(),
                message: e.to_string(),
            })?;

        Ok(response)
    }

    async fn delete_subscription(
        &self,
        context_id: &str,
        reference_id: &str,
    ) -> Result<(), SaxoError> {
        let path = format!("/trade/v1/infoprices/subscriptions/{context_id}/{reference_id}");
        self.http_client.delete(&path).await?;
        Ok(())
    }

    async fn subscribe_symbol(&self, symbol: &str, context_id: &str) -> Result<(), SaxoError> {
        let map_guard = self.instrument_map.read().await;
        let instrument_map = map_guard
            .as_ref()
            .ok_or_else(|| SaxoError::Config("Instrument map not loaded".to_string()))?;

        let info = instrument_map.resolve_symbol(symbol)?;
        let reference_id = reference_id_for_symbol(symbol);

        {
            let subs = self.subscriptions.lock().await;
            if subs.contains_key(&reference_id) {
                debug!(symbol = %symbol, "Already subscribed, skipping");
                return Ok(());
            }
        }

        let uic = info.uic;
        let asset_type = info.asset_type.clone();

        let response = self
            .create_price_subscription(context_id, &reference_id, uic, &asset_type)
            .await?;

        self.snapshot_store
            .set_snapshot(&reference_id, response.snapshot);

        {
            let mut subs = self.subscriptions.lock().await;
            subs.insert(
                reference_id.clone(),
                SubscriptionEntry {
                    symbol: symbol.to_string(),
                    uic,
                    asset_type,
                },
            );
        }

        debug!(
            symbol = %symbol,
            reference_id = %reference_id,
            uic = uic,
            "Saxo price subscription created"
        );

        Ok(())
    }

    async fn unsubscribe_symbol(&self, symbol: &str, context_id: &str) -> Result<(), SaxoError> {
        let reference_id = reference_id_for_symbol(symbol);

        let had_entry = {
            let mut subs = self.subscriptions.lock().await;
            subs.remove(&reference_id).is_some()
        };

        if !had_entry {
            debug!(symbol = %symbol, "Not subscribed, skipping unsubscribe");
            return Ok(());
        }

        self.snapshot_store.remove(&reference_id);

        if let Err(e) = self.delete_subscription(context_id, &reference_id).await {
            warn!(
                symbol = %symbol,
                error = %e,
                "Failed to delete Saxo subscription (will be cleaned up on disconnect)"
            );
        }

        debug!(symbol = %symbol, "Saxo price subscription removed");
        Ok(())
    }

    async fn subscribe_balance(&self, context_id: &str) -> Result<(), SaxoError> {
        let request = SaxoPortfolioSubscriptionRequest {
            arguments: SaxoPortfolioSubscriptionArguments {
                account_key: self.account_key.clone(),
            },
            context_id: context_id.to_string(),
            reference_id: BALANCE_REFERENCE_ID.to_string(),
            refresh_rate: 1000,
        };

        let response: SaxoSubscriptionResponse = self
            .http_client
            .post("/port/v1/balances/subscriptions", &request)
            .await
            .map_err(|e| SaxoError::SubscriptionFailed {
                reference_id: BALANCE_REFERENCE_ID.to_string(),
                message: e.to_string(),
            })?;

        self.snapshot_store
            .set_snapshot(BALANCE_REFERENCE_ID, response.snapshot);

        debug!("Saxo balance subscription created");
        Ok(())
    }

    /// Subscribe to order activities: one message for each thing that happens to
    /// an order, saying what it was.
    ///
    /// The list of open orders can be streamed too, but an order that ends only
    /// disappears from it, and one that fills at once is never on it.
    async fn subscribe_orders(&self, context_id: &str) -> Result<(), SaxoError> {
        let request = SaxoActivitySubscriptionRequest {
            arguments: SaxoActivitySubscriptionArguments {
                account_key: self.account_key.clone(),
                activities: vec!["Orders".to_string()],
            },
            context_id: context_id.to_string(),
            reference_id: ORDER_REFERENCE_ID.to_string(),
            refresh_rate: 0,
        };

        let _: serde_json::Value = self
            .http_client
            .post("/ens/v1/activities/subscriptions", &request)
            .await
            .map_err(|e| SaxoError::SubscriptionFailed {
                reference_id: ORDER_REFERENCE_ID.to_string(),
                message: e.to_string(),
            })?;

        debug!("Saxo order subscription created");
        Ok(())
    }

    /// Delete the order subscription of a connection that has ended. Saxo allows two,
    /// and counts this one for about a minute more.
    async fn delete_order_subscription(&self, context_id: &str) {
        let path = format!("/ens/v1/activities/subscriptions/{context_id}/{ORDER_REFERENCE_ID}");
        if let Err(e) = self.http_client.delete(&path).await {
            debug!(error = %e, "Failed to delete the last Saxo order subscription");
        }
    }

    /// Subscribe to net positions, without their prices: an update then means
    /// that a position changed, whatever changed it.
    async fn subscribe_net_positions(&self, context_id: &str) -> Result<(), SaxoError> {
        // Unlike the other subscriptions, Saxo requires the client key here.
        let client: SaxoClientResponse = self.http_client.get("/port/v1/clients/me").await?;
        let request = SaxoNetPositionSubscriptionRequest {
            arguments: SaxoNetPositionSubscriptionArguments {
                client_key: client.client_key,
                field_groups: vec!["NetPositionBase".to_string()],
            },
            context_id: context_id.to_string(),
            reference_id: NET_POSITION_REFERENCE_ID.to_string(),
            refresh_rate: 1000,
        };

        let _: serde_json::Value = self
            .http_client
            .post("/port/v1/netpositions/subscriptions", &request)
            .await
            .map_err(|e| SaxoError::SubscriptionFailed {
                reference_id: NET_POSITION_REFERENCE_ID.to_string(),
                message: e.to_string(),
            })?;

        debug!("Saxo net position subscription created");
        Ok(())
    }

    /// Check the limit closes now, and again whenever `positions_changed`.
    async fn watch_limit_closes(
        &self,
        context_id: &str,
        positions_changed: Arc<Notify>,
        connection: CancellationToken,
    ) {
        let Some(adapter) = self.adapter.clone() else {
            return;
        };
        if let Err(e) = self.subscribe_net_positions(context_id).await {
            error!(
                error = %e,
                "Failed to create Saxo net position subscription — a limit close may stay live after its position closed"
            );
        }
        // A position may have closed before the subscription began.
        positions_changed.notify_one();
        tokio::spawn(run_limit_close_checks(
            adapter,
            positions_changed,
            connection,
        ));
    }

    /// Returns an error if order events could not be subscribed to. Any other failure
    /// is only logged.
    async fn create_initial_subscriptions(
        &self,
        symbols: &[String],
        context_id: &str,
    ) -> Result<(), SaxoError> {
        for symbol in symbols {
            if let Err(e) = self.subscribe_symbol(symbol, context_id).await {
                warn!(
                    symbol = %symbol,
                    error = %e,
                    "Failed to create Saxo subscription, skipping"
                );
            }
        }

        let subscriptions = self.subscriptions.lock().await.len();
        info!(
            platform = %self.platform,
            subscriptions,
            "Saxo price subscriptions created"
        );

        if let Err(e) = self.subscribe_balance(context_id).await {
            warn!(
                error = %e,
                "Failed to create Saxo balance subscription — margin monitoring disabled"
            );
        }
        self.subscribe_orders(context_id).await
    }

    /// Open a connection and subscribe on it.
    async fn open_stream(
        &self,
        config: &ProviderConfig,
        reconnecting: bool,
    ) -> Result<EventStream, WebSocketError> {
        let connection = CancellationToken::new();
        std::mem::replace(&mut *self.connection.lock(), connection.clone()).cancel();
        // They went with the last connection.
        self.subscriptions.lock().await.clear();

        {
            let mut map = self.instrument_map.write().await;
            if map.is_none() {
                let loaded = SaxoInstrumentMap::load(&self.http_client, ASSET_TYPES)
                    .await
                    .map_err(|e| {
                        WebSocketError::ConfigError(format!("Failed to load Saxo instruments: {e}"))
                    })?;
                info!(count = loaded.len(), "Loaded Saxo instrument map");
                *map = Some(Arc::new(loaded));
            }
        }

        let (token, token_expires_at) = self
            .http_client
            .auth()
            .token_lasting(EXPIRY_BUFFER)
            .await
            .map_err(|e| WebSocketError::ConfigError(format!("Failed to get Saxo token: {e}")))?;

        let context_id = uuid::Uuid::new_v4().to_string();
        let last_context_id = self.context_id.lock().await.replace(context_id.clone());
        if let Some(last) = last_context_id {
            self.delete_order_subscription(&last).await;
        }

        let ws_connect_url = format!("{}/connect?contextId={}", self.ws_url, context_id);
        let request = Request::builder()
            .uri(&ws_connect_url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Host", extract_host(&ws_connect_url))
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header(
                "Sec-WebSocket-Key",
                tokio_tungstenite::tungstenite::handshake::client::generate_key(),
            )
            .body(())
            .map_err(|e| {
                WebSocketError::ConnectionFailed(format!("Failed to build WS request: {e}"))
            })?;

        let (ws_stream, _response) = connect_async(request).await.map_err(|e| {
            WebSocketError::ConnectionFailed(format!("Saxo WS connect failed: {e}"))
        })?;

        info!(
            platform = %self.platform,
            context_id = %context_id,
            "Saxo WebSocket connected"
        );

        let (tx, rx) = mpsc::unbounded_channel();
        *self.event_tx.write().await = Some(tx);

        if let Err(e) = self
            .create_initial_subscriptions(&config.symbols, &context_id)
            .await
        {
            if reconnecting {
                // Tried again: the strategy would think the broker is back, and miss its fills.
                return Err(WebSocketError::ConnectionFailed(e.to_string()));
            }
            error!(
                error = %e,
                "Failed to create Saxo order subscription — the strategy will not hear of fills or cancellations"
            );
        }

        let positions_changed = Arc::new(Notify::new());
        self.watch_limit_closes(
            &context_id,
            Arc::clone(&positions_changed),
            connection.clone(),
        )
        .await;

        let (ws_write, ws_read) = ws_stream.split();

        tokio::spawn(run_frame_reader(
            ws_read,
            FrameReaderContext {
                snapshot_store: self.snapshot_store.clone(),
                subscriptions: self.subscriptions.clone(),
                event_tx: self.event_tx.clone(),
                platform: self.platform,
                cancel_token: connection.clone(),
                heartbeat_timeout: HEARTBEAT_TIMEOUT,
                instrument_map: self.instrument_map.clone(),
                positions_changed,
            },
        ));

        tokio::spawn(run_token_reauth(
            self.http_client.clone(),
            reauth_url(&self.ws_url, &context_id),
            self.platform,
            connection,
            token_expires_at,
        ));

        drop(ws_write);

        info!(
            platform = %self.platform,
            "Saxo streaming fully initialized"
        );

        Ok(rx)
    }

    /// Start the internal trading stream for order events.
    ///
    /// Saxo order events flow through the main WebSocket stream via the order
    /// subscription (`/ens/v1/activities/subscriptions`). The registry automatically
    /// forwards `WsMessage::Order` events to the internal broadcast channel,
    /// so a separate internal stream is not needed.
    pub fn connect_internal_trading_stream(
        &self,
        _internal_tx: tokio::sync::broadcast::Sender<InternalTradingEvent>,
        _cancel_token: CancellationToken,
        platform: TradingPlatform,
    ) -> Result<(), WebSocketError> {
        debug!(
            platform = %platform,
            "Saxo order events flow through main stream — no separate internal stream needed"
        );
        Ok(())
    }
}

#[async_trait]
impl WebSocketProvider for SaxoWebSocketProvider {
    async fn connect(&self, config: ProviderConfig) -> Result<EventStream, WebSocketError> {
        *self.stored_config.write().await = Some(config.clone());

        self.open_stream(&config, false).await
    }

    async fn subscribe(
        &self,
        symbols: Vec<String>,
        _event_types: Vec<String>,
    ) -> Result<(), WebSocketError> {
        // Kept for a reconnect, whatever becomes of the request.
        if let Some(config) = self.stored_config.write().await.as_mut() {
            for symbol in &symbols {
                if !config.symbols.contains(symbol) {
                    config.symbols.push(symbol.clone());
                }
            }
        }

        let context_id = {
            let ctx = self.context_id.lock().await;
            ctx.clone().ok_or_else(|| {
                WebSocketError::ConfigError("Not connected — call connect() first".to_string())
            })?
        };

        for symbol in &symbols {
            self.subscribe_symbol(symbol, &context_id)
                .await
                .map_err(|e| WebSocketError::ProviderError(e.to_string()))?;
        }

        debug!(
            platform = %self.platform,
            ?symbols,
            "Saxo subscribe complete"
        );
        Ok(())
    }

    async fn unsubscribe(&self, symbols: Vec<String>) -> Result<(), WebSocketError> {
        if let Some(config) = self.stored_config.write().await.as_mut() {
            config.symbols.retain(|symbol| !symbols.contains(symbol));
        }

        let context_id = {
            let ctx = self.context_id.lock().await;
            ctx.clone().ok_or_else(|| {
                WebSocketError::ConfigError("Not connected — call connect() first".to_string())
            })?
        };

        for symbol in &symbols {
            self.unsubscribe_symbol(symbol, &context_id)
                .await
                .map_err(|e| WebSocketError::ProviderError(e.to_string()))?;
        }

        debug!(
            platform = %self.platform,
            ?symbols,
            "Saxo unsubscribe complete"
        );
        Ok(())
    }

    async fn handle_ack(&self, _ack: EventAckMessage) -> Result<(), WebSocketError> {
        Ok(())
    }

    async fn disconnect(&self) -> Result<(), WebSocketError> {
        self.connection.lock().cancel();
        info!(
            platform = %self.platform,
            "Saxo streaming disconnected"
        );
        Ok(())
    }

    async fn reconnect(&self) -> Result<EventStream, WebSocketError> {
        let config = self.stored_config.read().await.clone().ok_or_else(|| {
            WebSocketError::ConnectionClosed("Cannot reconnect: no stored config".to_string())
        })?;

        self.open_stream(&config, true).await
    }
}

/// Look for limit closes that outlived their position each time one changes.
///
/// One check at a time, with a pause between: changes meanwhile lead to one more
/// after it, so that an order filling in many parts does not use up Saxo's
/// request limit.
async fn run_limit_close_checks(
    adapter: Arc<dyn TradingAdapter>,
    positions_changed: Arc<Notify>,
    cancel_token: CancellationToken,
) {
    loop {
        tokio::select! {
            () = cancel_token.cancelled() => return,
            () = positions_changed.notified() => {}
        }
        limit_close::cancel_orphans(adapter.as_ref()).await;
        tokio::time::sleep(LIMIT_CLOSE_CHECK_PAUSE).await;
    }
}

struct FrameReaderContext {
    snapshot_store: Arc<SnapshotStore>,
    subscriptions: Arc<Mutex<HashMap<String, SubscriptionEntry>>>,
    event_tx: Arc<RwLock<Option<mpsc::UnboundedSender<ProviderEvent>>>>,
    platform: TradingPlatform,
    cancel_token: CancellationToken,
    heartbeat_timeout: Duration,
    instrument_map: Arc<RwLock<Option<Arc<SaxoInstrumentMap>>>>,
    positions_changed: Arc<Notify>,
}

async fn run_frame_reader(
    mut ws_read: futures_util::stream::SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>,
    ctx: FrameReaderContext,
) {
    let mut heartbeat_deadline = tokio::time::Instant::now() + ctx.heartbeat_timeout;
    let mut margin_monitor = MarginMonitor::new();
    let mut disconnect_error: Option<String> = None;

    'connection: loop {
        tokio::select! {
            () = ctx.cancel_token.cancelled() => {
                info!(platform = %ctx.platform, "Saxo frame reader cancelled");
                break;
            }
            () = tokio::time::sleep_until(heartbeat_deadline) => {
                warn!(platform = %ctx.platform, "Saxo heartbeat timeout — connection may be dead");
                disconnect_error = Some("Heartbeat timeout — connection may be dead".to_string());
                break;
            }
            msg = ws_read.next() => {
                match msg {
                    Some(Ok(Message::Binary(data))) => {
                        heartbeat_deadline = tokio::time::Instant::now() + ctx.heartbeat_timeout;

                        match parse_frame(&data) {
                            Ok(messages) => {
                                for message in messages {
                                    if message.reference_id == NET_POSITION_REFERENCE_ID {
                                        ctx.positions_changed.notify_one();
                                        continue;
                                    }
                                    let ended = process_message(
                                        &message,
                                        &ctx.snapshot_store,
                                        &ctx.subscriptions,
                                        &ctx.event_tx,
                                        ctx.platform,
                                        &mut margin_monitor,
                                        &ctx.instrument_map,
                                    )
                                    .await;
                                    if ended.is_some() {
                                        disconnect_error = ended;
                                        break 'connection;
                                    }
                                }
                            }
                            Err(e) => {
                                warn!(
                                    platform = %ctx.platform,
                                    error = %e,
                                    "Failed to parse Saxo frame, skipping"
                                );
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        info!(platform = %ctx.platform, "Saxo WebSocket closed");
                        break;
                    }
                    Some(Ok(_)) => {}
                    Some(Err(e)) => {
                        error!(
                            platform = %ctx.platform,
                            error = %e,
                            "Saxo WebSocket read error"
                        );
                        disconnect_error = Some(format!("WebSocket read error: {e}"));
                        break;
                    }
                }
            }
        }
    }

    {
        let tx_guard = ctx.event_tx.read().await;
        if let Some(tx) = tx_guard.as_ref() {
            let msg = WsMessage::Connection {
                event: ConnectionEventType::Disconnecting,
                error: disconnect_error,
                broker: None,
                gap_duration_ms: None,
                timestamp: Utc::now(),
            };
            if tx.send(msg.into()).is_err() {
                debug!(platform = %ctx.platform, "Disconnect signal not sent (receiver already dropped)");
            }
        }
    }

    *ctx.event_tx.write().await = None;
    ctx.cancel_token.cancel();
}

/// Returns why the connection must be replaced, if Saxo asks for that.
async fn process_message(
    message: &super::streaming::SaxoMessage,
    snapshot_store: &SnapshotStore,
    subscriptions: &Mutex<HashMap<String, SubscriptionEntry>>,
    event_tx: &RwLock<Option<mpsc::UnboundedSender<ProviderEvent>>>,
    platform: TradingPlatform,
    margin_monitor: &mut MarginMonitor,
    instrument_map: &RwLock<Option<Arc<SaxoInstrumentMap>>>,
) -> Option<String> {
    if message.is_control() {
        return handle_control_message(message, platform);
    }

    let payload: serde_json::Value = match message.deserialize_json() {
        Ok(v) => v,
        Err(e) => {
            warn!(
                reference_id = %message.reference_id,
                error = %e,
                "Failed to deserialize Saxo data payload"
            );
            return None;
        }
    };

    match message.reference_id.as_str() {
        BALANCE_REFERENCE_ID => {
            process_balance_update(&payload, snapshot_store, event_tx, platform, margin_monitor)
                .await;
        }
        ORDER_REFERENCE_ID => {
            process_order_activities(&payload, event_tx, platform, instrument_map).await;
        }
        _ => {
            process_price_update(
                message,
                &payload,
                snapshot_store,
                subscriptions,
                event_tx,
                platform,
            )
            .await;
        }
    }
    None
}

async fn process_price_update(
    message: &super::streaming::SaxoMessage,
    payload: &serde_json::Value,
    snapshot_store: &SnapshotStore,
    subscriptions: &Mutex<HashMap<String, SubscriptionEntry>>,
    event_tx: &RwLock<Option<mpsc::UnboundedSender<ProviderEvent>>>,
    platform: TradingPlatform,
) {
    let symbol = {
        let subs = subscriptions.lock().await;
        if let Some(entry) = subs.get(&message.reference_id) {
            entry.symbol.clone()
        } else {
            debug!(
                reference_id = %message.reference_id,
                "Unknown reference ID, skipping"
            );
            return;
        }
    };

    let merged = match snapshot_store.apply_delta(&message.reference_id, payload) {
        Ok(v) => v,
        Err(e) => {
            warn!(
                reference_id = %message.reference_id,
                error = %e,
                "Failed to apply Saxo delta"
            );
            return;
        }
    };

    if let Some(quote) = snapshot_to_quote(&merged, &symbol) {
        let ws_msg = WsMessage::quote(quote);
        let tx_guard = event_tx.read().await;
        if let Some(tx) = tx_guard.as_ref()
            && tx.send(ws_msg.into()).is_err()
        {
            debug!(platform = %platform, "Event channel closed");
        }
    }
}

fn build_account_from_snapshot(merged: &serde_json::Value) -> Account {
    fn decimal_field(value: &serde_json::Value, key: &str) -> Decimal {
        Decimal::from_f64(
            value
                .get(key)
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0),
        )
        .unwrap_or_default()
    }

    Account {
        balance: decimal_field(merged, "CashBalance"),
        equity: decimal_field(merged, "TotalValue"),
        margin_used: decimal_field(merged, "MarginUsedByCurrentPositions"),
        margin_available: decimal_field(merged, "MarginAvailable"),
        unrealized_pnl: decimal_field(merged, "UnrealizedPositionsValue"),
        currency: merged
            .get("Currency")
            .and_then(|v| v.as_str())
            .unwrap_or("USD")
            .to_string(),
    }
}

async fn process_balance_update(
    payload: &serde_json::Value,
    snapshot_store: &SnapshotStore,
    event_tx: &RwLock<Option<mpsc::UnboundedSender<ProviderEvent>>>,
    platform: TradingPlatform,
    margin_monitor: &mut MarginMonitor,
) {
    let merged = match snapshot_store.apply_delta(BALANCE_REFERENCE_ID, payload) {
        Ok(v) => v,
        Err(e) => {
            warn!(error = %e, "Failed to apply Saxo balance delta");
            return;
        }
    };

    let utilisation_pct = if let Some(pct) = merged
        .get("MarginUtilizationPct")
        .and_then(serde_json::Value::as_f64)
    {
        pct
    } else {
        let margin_used = merged
            .get("MarginUsedByCurrentPositions")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0);
        let margin_available = merged
            .get("MarginAvailable")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0);
        let total = margin_used + margin_available;
        if total > 0.0 {
            (margin_used / total) * 100.0
        } else {
            0.0
        }
    };

    let events = margin_monitor.check_utilisation(utilisation_pct);
    if events.is_empty() {
        return;
    }

    let account = build_account_from_snapshot(&merged);

    let tx_guard = event_tx.read().await;
    if let Some(tx) = tx_guard.as_ref() {
        for (event_type, msg) in events {
            match event_type {
                AccountEventType::MarginCall => {
                    error!(platform = %platform, %msg);
                }
                AccountEventType::MarginWarning if utilisation_pct >= MARGIN_CRITICAL_THRESHOLD => {
                    error!(platform = %platform, %msg);
                }
                _ => {
                    warn!(platform = %platform, %msg);
                }
            }

            let ws_msg = WsMessage::Account {
                event: event_type,
                account: account.clone(),
                timestamp: Utc::now(),
            };
            if tx.send(ws_msg.into()).is_err() {
                debug!(platform = %platform, "Event channel closed");
                break;
            }
        }
    }
}

/// What a Saxo order activity means: the event to emit, and the order's status
/// after it.
///
/// Returns `None` for an activity that changed nothing: a request Saxo has not
/// answered yet, or a change or cancellation it refused.
fn order_event(
    status: &str,
    sub_status: &str,
    filled_quantity: Decimal,
) -> Option<(OrderEventType, OrderStatus)> {
    match (status, sub_status) {
        ("Placed", "Rejected") => Some((OrderEventType::OrderRejected, OrderStatus::Rejected)),
        (_, "Requested" | "Rejected") => None,
        // It waits for a trigger before it is sent to the market.
        ("Placed", "WaitCondition") => Some((OrderEventType::OrderCreated, OrderStatus::Pending)),
        ("Placed", _) => Some((OrderEventType::OrderCreated, OrderStatus::Open)),
        ("Changed" | "TrailingStopOrderMove", _) => {
            let status = if filled_quantity.is_zero() {
                OrderStatus::Open
            } else {
                OrderStatus::PartiallyFilled
            };
            Some((OrderEventType::OrderModified, status))
        }
        ("Fill", _) => Some((
            OrderEventType::OrderPartiallyFilled,
            OrderStatus::PartiallyFilled,
        )),
        ("FinalFill", _) => Some((OrderEventType::OrderFilled, OrderStatus::Filled)),
        ("Cancelled", _) => Some((OrderEventType::OrderCancelled, OrderStatus::Cancelled)),
        ("Expired", _) => Some((OrderEventType::OrderExpired, OrderStatus::Expired)),
        _ => None,
    }
}

/// Translate a Saxo order activity (JSON) into the event to emit and the gateway
/// [`Order`] it is about.
///
/// Returns `None` if nothing happened to the order, or if it cannot be translated
/// (e.g. unknown UIC, or missing required fields).
fn translate_order_activity(
    activity: &serde_json::Value,
    instrument_map: &SaxoInstrumentMap,
) -> Option<(OrderEventType, Order)> {
    let saxo_order: SaxoOrder = match serde_json::from_value(activity.clone()) {
        Ok(o) => o,
        Err(e) => {
            warn!(error = %e, "Failed to deserialize Saxo order activity, skipping");
            return None;
        }
    };

    let sub_status = activity
        .get("SubStatus")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let filled_quantity = Decimal::from_f64(saxo_order.filled_amount).unwrap_or_default();
    let Some((event, status)) = order_event(&saxo_order.status, sub_status, filled_quantity) else {
        debug!(
            order_id = %saxo_order.order_id,
            status = %saxo_order.status,
            sub_status = %sub_status,
            "Saxo order activity needs no event"
        );
        return None;
    };

    let (Ok(symbol), Ok(side), Ok(order_type)) = (
        instrument_map.resolve_uic(saxo_order.uic, &saxo_order.asset_type),
        SaxoAdapter::from_saxo_buy_sell(&saxo_order.buy_sell),
        SaxoAdapter::from_saxo_order_type(&saxo_order.order_type),
    ) else {
        warn!(
            order_id = %saxo_order.order_id,
            status = %saxo_order.status,
            order_type = %saxo_order.order_type,
            uic = saxo_order.uic,
            asset_type = %saxo_order.asset_type,
            "Cannot read Saxo order activity — the strategy will not hear of it"
        );
        return None;
    };
    let symbol = symbol.to_string();

    let tif = saxo_order
        .duration
        .as_ref()
        .and_then(|d| SaxoAdapter::from_saxo_duration(d).ok())
        .unwrap_or(tektii_gateway_core::models::TimeInForce::Gtc);

    let quantity = Decimal::from_f64(saxo_order.amount).unwrap_or_default();
    let remaining = quantity - filled_quantity;

    let (limit_price, stop_price) = match order_type {
        tektii_gateway_core::models::OrderType::Limit => {
            (saxo_order.price.and_then(Decimal::from_f64), None)
        }
        tektii_gateway_core::models::OrderType::Stop => {
            (None, saxo_order.price.and_then(Decimal::from_f64))
        }
        tektii_gateway_core::models::OrderType::StopLimit => (
            saxo_order.stop_price.and_then(Decimal::from_f64),
            saxo_order.price.and_then(Decimal::from_f64),
        ),
        _ => (None, None),
    };

    let trailing_distance = saxo_order
        .trailing_stop_distance_to_market
        .and_then(Decimal::from_f64);

    let now = Utc::now();

    let order = Order {
        id: saxo_order.order_id,
        client_order_id: saxo_order.external_reference,
        symbol,
        side,
        order_type,
        time_in_force: tif,
        quantity,
        filled_quantity,
        remaining_quantity: remaining,
        limit_price,
        stop_price,
        average_fill_price: saxo_order.average_fill_price.and_then(Decimal::from_f64),
        status,
        stop_loss: None,
        take_profit: None,
        trailing_distance,
        trailing_type: None,
        reject_reason: None,
        position_id: None,
        parent_order_id: None,
        reduce_only: None,
        post_only: None,
        hidden: None,
        display_quantity: None,
        oco_group_id: None,
        correlation_id: None,
        created_at: now,
        updated_at: now,
    };
    Some((event, order))
}

/// The alert for an order that Saxo placed to close a position short of margin, once
/// it has filled.
///
/// `MarketStopOut` is in Saxo's documentation; no liquidation has been seen to confirm
/// it. Read off the activity itself, so that the alert is sent for any instrument.
fn liquidation_alert(activity: &serde_json::Value) -> Option<WsMessage> {
    if activity["OrderType"] != "MarketStopOut" || activity["Status"] != "FinalFill" {
        return None;
    }
    let order_id = activity["OrderId"].as_str().unwrap_or("unknown");
    let uic = activity["Uic"].as_u64().unwrap_or(0);
    error!(order_id = %order_id, uic, "Saxo closed a position short of margin");

    Some(WsMessage::error_with_details(
        WsErrorCode::Liquidation,
        format!("Forced liquidation detected: order {order_id} (UIC {uic})"),
        serde_json::json!({"order_id": order_id, "uic": uic, "payload": activity}),
    ))
}

async fn process_order_activities(
    payload: &serde_json::Value,
    event_tx: &RwLock<Option<mpsc::UnboundedSender<ProviderEvent>>>,
    platform: TradingPlatform,
    instrument_map: &RwLock<Option<Arc<SaxoInstrumentMap>>>,
) {
    let Some(activities) = payload.as_array() else {
        warn!(platform = %platform, "Saxo order activities are not a list, skipping");
        return;
    };

    let map_guard = instrument_map.read().await;
    let Some(map) = map_guard.as_ref() else {
        return; // Instruments not loaded yet
    };

    let tx_guard = event_tx.read().await;
    let Some(tx) = tx_guard.as_ref() else {
        return;
    };

    for activity in activities {
        if let Some(alert) = liquidation_alert(activity)
            && tx.send(alert.into()).is_err()
        {
            debug!(platform = %platform, "Event channel closed");
            return;
        }

        let Some((event, order)) = translate_order_activity(activity, map) else {
            continue;
        };

        let order_id = order.id.clone();
        let ws_msg = WsMessage::Order {
            event,
            order,
            parent_order_id: None,
            timestamp: Utc::now(),
        };
        if tx.send(ws_msg.into()).is_err() {
            debug!(platform = %platform, "Event channel closed");
            return;
        }
        debug!(
            platform = %platform,
            order_id = %order_id,
            event = ?event,
            "Emitted Saxo order event"
        );
    }
}

/// Returns why the connection must be replaced, if Saxo asks for that.
fn handle_control_message(
    message: &super::streaming::SaxoMessage,
    platform: TradingPlatform,
) -> Option<String> {
    match message.reference_id.as_str() {
        "_heartbeat" => {
            let entries: Vec<HeartbeatEntry> = match message.deserialize_json() {
                Ok(v) => v,
                Err(e) => {
                    debug!(error = %e, "Failed to parse heartbeat payload");
                    return None;
                }
            };

            for entry in &entries {
                match entry.reason.as_str() {
                    "NoNewData" => {}
                    "SubscriptionTemporarilyDisabled" => {
                        warn!(
                            platform = %platform,
                            reference_id = %entry.reference_id,
                            "Saxo subscription temporarily disabled by server"
                        );
                    }
                    other => {
                        debug!(
                            platform = %platform,
                            reference_id = %entry.reference_id,
                            reason = %other,
                            "Saxo heartbeat"
                        );
                    }
                }
            }
        }
        // Saxo sends nothing more on the subscriptions it names. A new connection
        // replaces them all.
        "_resetsubscriptions" => {
            warn!(platform = %platform, "Saxo asked for a subscription reset — reconnecting");
            return Some("Saxo asked for a subscription reset".to_string());
        }
        "_disconnect" => {
            warn!(platform = %platform, "Saxo asked for a disconnect — reconnecting");
            return Some("Saxo asked for a disconnect".to_string());
        }
        other => {
            debug!(
                platform = %platform,
                control_id = %other,
                "Unknown Saxo control message"
            );
        }
    }
    None
}

/// Where a stream's new token is sent: its own address, over HTTP.
fn reauth_url(ws_url: &str, context_id: &str) -> String {
    let url = ws_url.replacen("ws", "http", 1);
    format!("{url}/authorize?contextId={context_id}")
}

/// Give the stream a new token before the one it has expires: Saxo ends a stream whose
/// token has expired.
async fn run_token_reauth(
    http_client: Arc<SaxoHttpClient>,
    url: String,
    platform: TradingPlatform,
    connection: CancellationToken,
    expires_at: tokio::time::Instant,
) {
    let until_due = |expires_at: tokio::time::Instant| {
        expires_at
            .duration_since(tokio::time::Instant::now())
            .saturating_sub(TOKEN_REAUTH_MARGIN)
    };
    let mut wait = until_due(expires_at);
    loop {
        tokio::select! {
            () = connection.cancelled() => {
                debug!(platform = %platform, "Token re-auth task cancelled");
                return;
            }
            () = tokio::time::sleep(wait) => {}
        }
        wait = match reauthorize(&http_client, &url).await {
            Ok(expires_at) => {
                debug!(platform = %platform, "Saxo streaming token re-authorized");
                until_due(expires_at).max(TOKEN_REAUTH_PAUSE)
            }
            Err(SaxoError::TokenExpired) => {
                warn!(
                    platform = %platform,
                    "No Saxo refresh token — the stream ends when its access token expires, and cannot come back"
                );
                return;
            }
            Err(e) => {
                warn!(platform = %platform, error = %e, "Saxo streaming re-auth failed, will retry");
                TOKEN_REAUTH_PAUSE
            }
        };
    }
}

/// Send the stream at `url` a token with time left on it. Returns when that expires.
async fn reauthorize(
    http_client: &SaxoHttpClient,
    url: &str,
) -> Result<tokio::time::Instant, SaxoError> {
    let (token, expires_at) = http_client
        .auth()
        .token_lasting(TOKEN_REAUTH_MARGIN)
        .await?;
    reqwest::Client::new()
        .put(url)
        .timeout(TOKEN_REAUTH_PAUSE)
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .send()
        .await?
        .error_for_status()?;
    Ok(expires_at)
}

/// Generate a reference ID from a symbol (e.g., "EURUSD:FxSpot" -> "price_eurusd_fxspot").
fn reference_id_for_symbol(symbol: &str) -> String {
    format!("price_{}", symbol.to_lowercase().replace(':', "_"))
}

fn extract_host(url: &str) -> String {
    url.split("://")
        .nth(1)
        .unwrap_or(url)
        .split('/')
        .next()
        .unwrap_or_default()
        .to_string()
}

fn snapshot_to_quote(snapshot: &serde_json::Value, symbol: &str) -> Option<Quote> {
    let quote = snapshot.get("Quote")?;
    let bid = quote.get("Bid").and_then(serde_json::Value::as_f64)?;
    let ask = quote.get("Ask").and_then(serde_json::Value::as_f64)?;
    let mid = quote
        .get("Mid")
        .and_then(serde_json::Value::as_f64)
        .unwrap_or((bid + ask) / 2.0);

    Some(Quote {
        symbol: symbol.to_string(),
        provider: "saxo".to_string(),
        bid: Decimal::from_f64(bid).unwrap_or_default(),
        bid_size: None,
        ask: Decimal::from_f64(ask).unwrap_or_default(),
        ask_size: None,
        last: Decimal::from_f64(mid).unwrap_or_default(),
        volume: None,
        timestamp: Utc::now(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use secrecy::SecretBox;
    use tektii_gateway_core::models::{Position, Side};
    use tektii_gateway_test_support::mock_adapter::MockTradingAdapter;
    use tektii_gateway_test_support::models::{test_order, test_position};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn reference_id_generation() {
        assert_eq!(
            reference_id_for_symbol("EURUSD:FxSpot"),
            "price_eurusd_fxspot"
        );
        assert_eq!(
            reference_id_for_symbol("US500:CfdOnIndex"),
            "price_us500_cfdonindex"
        );
    }

    #[test]
    fn extract_host_from_wss_url() {
        assert_eq!(extract_host(SAXO_SIM_WS_URL), "sim-streaming.saxobank.com");
    }

    #[test]
    fn snapshot_to_quote_extracts_bid_ask_mid() {
        let snapshot = serde_json::json!({
            "Quote": {
                "Bid": 1.08500,
                "Ask": 1.08520,
                "Mid": 1.08510
            }
        });
        let quote = snapshot_to_quote(&snapshot, "EURUSD:FxSpot").unwrap();
        assert_eq!(quote.symbol, "EURUSD:FxSpot");
        assert_eq!(quote.provider, "saxo");
    }

    #[test]
    fn snapshot_to_quote_returns_none_without_quote() {
        let snapshot = serde_json::json!({"price": 1.23});
        assert!(snapshot_to_quote(&snapshot, "EURUSD:FxSpot").is_none());
    }

    #[test]
    fn an_order_activity_that_changed_nothing_has_no_event() {
        for (status, sub_status) in [
            ("Placed", "Requested"),
            ("Changed", "Rejected"),
            ("Cancelled", "Requested"),
            ("Cancelled", "Rejected"),
            ("DoneForDay", "Confirmed"),
            ("Parked", "Confirmed"),
            ("SomethingUnknown", "Confirmed"),
        ] {
            let event = order_event(status, sub_status, Decimal::ZERO);
            assert_eq!(event, None, "{status} {sub_status}");
        }
    }

    #[test]
    fn a_changed_order_keeps_its_fills() {
        assert_eq!(
            order_event("Changed", "Confirmed", Decimal::ZERO),
            Some((OrderEventType::OrderModified, OrderStatus::Open))
        );
        assert_eq!(
            order_event("Changed", "Confirmed", Decimal::ONE),
            Some((OrderEventType::OrderModified, OrderStatus::PartiallyFilled))
        );
    }

    fn test_instrument_map() -> SaxoInstrumentMap {
        use std::collections::HashMap;
        let mut uic_to_symbol = HashMap::new();
        uic_to_symbol.insert((21, "FxSpot".to_string()), "EURUSD:FxSpot".to_string());
        SaxoInstrumentMap {
            symbol_to_saxo: HashMap::new(),
            uic_to_symbol,
        }
    }

    #[test]
    fn translate_order_activity_valid() {
        let map = test_instrument_map();
        let snapshot = serde_json::json!({
            "OrderId": "ORD-123",
            "Uic": 21,
            "AssetType": "FxSpot",
            "BuySell": "Buy",
            "OrderType": "Limit",
            "Amount": 10000.0,
            "FilledAmount": 0.0,
            "Price": 1.0850,
            "Status": "Placed",
            "SubStatus": "Confirmed",
            "ExternalReference": "my-ref-1"
        });

        let (event, order) = translate_order_activity(&snapshot, &map).unwrap();
        assert_eq!(event, OrderEventType::OrderCreated);
        assert_eq!(order.id, "ORD-123");
        assert_eq!(order.symbol, "EURUSD:FxSpot");
        assert_eq!(order.side, tektii_gateway_core::models::Side::Buy);
        assert_eq!(
            order.order_type,
            tektii_gateway_core::models::OrderType::Limit
        );
        assert_eq!(order.client_order_id, Some("my-ref-1".to_string()));
        assert_eq!(order.status, tektii_gateway_core::models::OrderStatus::Open);
    }

    #[test]
    fn translate_order_activity_missing_fields_returns_none() {
        let map = test_instrument_map();
        // Missing required fields like OrderType, BuySell
        let snapshot = serde_json::json!({
            "OrderId": "ORD-123",
            "Uic": 21
        });
        assert!(translate_order_activity(&snapshot, &map).is_none());
    }

    #[test]
    fn translate_order_activity_unknown_uic_returns_none() {
        let map = test_instrument_map();
        let snapshot = serde_json::json!({
            "OrderId": "ORD-456",
            "Uic": 999,
            "AssetType": "FxSpot",
            "BuySell": "Sell",
            "OrderType": "Market",
            "Amount": 5000.0,
            "FilledAmount": 0.0,
            "Status": "Placed"
        });
        assert!(translate_order_activity(&snapshot, &map).is_none());
    }

    /// Saxo ends a stream whose token has expired.
    #[tokio::test]
    async fn a_stream_is_given_a_new_token_before_its_own_expires() {
        let saxo = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/connect/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "new-token", "refresh_token": "new-refresh-token",
                "token_type": "Bearer", "expires_in": 1200
            })))
            .mount(&saxo)
            .await;
        let (sent, mut received) = mpsc::unbounded_channel();
        Mock::given(method("PUT"))
            .respond_with(move |request: &wiremock::Request| {
                sent.send(request.clone()).unwrap();
                ResponseTemplate::new(202)
            })
            .mount(&saxo)
            .await;
        let secret = |s: &str| SecretBox::new(Box::new(s.to_string()));
        let credentials = SaxoCredentials {
            client_id: "id".to_string(),
            client_secret: secret("secret"),
            account_key: "account".to_string(),
            access_token: Some(secret("old-token")),
            refresh_token: Some(secret("old-refresh-token")),
            rest_url: None,
            auth_url: Some(saxo.uri()),
            ws_url: None,
            precheck_orders: None,
        };
        let http_client = SaxoHttpClient::new(&credentials, TradingPlatform::SaxoSim).unwrap();
        http_client.auth().expire_in(TOKEN_REAUTH_MARGIN).await;
        let connection = CancellationToken::new();

        tokio::spawn(run_token_reauth(
            Arc::new(http_client),
            reauth_url(&saxo.uri().replacen("http", "ws", 1), "context-1"),
            TradingPlatform::SaxoSim,
            connection.clone(),
            tokio::time::Instant::now() + TOKEN_REAUTH_MARGIN,
        ));

        let request = tokio::time::timeout(Duration::from_secs(3), received.recv())
            .await
            .expect("the stream was given no new token")
            .unwrap();
        assert_eq!(request.url.path(), "/authorize");
        assert_eq!(request.url.query(), Some("contextId=context-1"));
        assert_eq!(request.headers["Authorization"], "Bearer new-token");
        assert_eq!(
            reauth_url(SAXO_SIM_WS_URL, "1"),
            "https://sim-streaming.saxobank.com/sim/oapi/streaming/ws/authorize?contextId=1"
        );
        connection.cancel();
    }

    /// Saxo allows 120 requests a minute, which the strategy needs a share of.
    #[tokio::test(start_paused = true)]
    async fn limit_close_checks_leave_room_when_positions_keep_changing() {
        let waiting = Order {
            client_order_id: Some(limit_close::new_client_order_id()),
            symbol: "EURUSD".to_string(),
            side: Side::Sell,
            status: OrderStatus::Open,
            ..test_order()
        };
        let held = Position {
            symbol: "EURUSD".to_string(),
            quantity: waiting.remaining_quantity,
            ..test_position()
        };
        let adapter = Arc::new(
            MockTradingAdapter::new(TradingPlatform::SaxoSim)
                .with_limit_close()
                .with_order(waiting)
                .with_position(held),
        );
        let positions_changed = Arc::new(Notify::new());
        let cancel_token = CancellationToken::new();
        tokio::spawn(run_limit_close_checks(
            Arc::clone(&adapter) as Arc<dyn TradingAdapter>,
            Arc::clone(&positions_changed),
            cancel_token.clone(),
        ));

        for _ in 0..60 {
            positions_changed.notify_one();
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        cancel_token.cancel();

        assert!(adapter.cancelled_orders().is_empty());
        // Each look lists the orders, the positions, and reads the one order.
        let requests = adapter.order_listings() * 3;
        assert!(
            (1..90).contains(&requests),
            "{requests} requests in a minute"
        );
    }
}
