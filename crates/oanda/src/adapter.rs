//! Oanda adapter for forex and CFD trading via the v20 REST API.
//!
//! This module implements the `TradingAdapter` trait for Oanda's v20 API,
//! providing access to forex, metals, indices, and commodity CFD markets.

use super::types::{
    OandaAccountResponse, OandaCandlesResponse, OandaClientExtensions, OandaClosePositionRequest,
    OandaCreateOrderResponse, OandaOrder, OandaOrderRequest, OandaOrderRequestWrapper,
    OandaOrdersResponse, OandaPosition, OandaPositionResponse, OandaPositionsResponse,
    OandaPricingResponse, OandaStopLossOnFill, OandaTakeProfitOnFill, OandaTrade,
    OandaTradeCloseRequest, OandaTradeRef, OandaTradeResponse, OandaTradesResponse,
    OandaTransaction,
};

use async_trait::async_trait;
use chrono::Utc;
use reqwest::Client;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret, SecretBox};
use serde::Deserialize;
use std::collections::HashSet;
use std::slice;
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::{OnceCell, RwLock, broadcast, mpsc};
use tracing::{debug, error, instrument, warn};

use tektii_gateway_core::circuit_breaker::{
    AdapterCircuitBreaker, CircuitBreakerSnapshot, is_outage_error, without_counting_failures,
};
use tektii_gateway_core::error::{GatewayError, GatewayResult, reject_codes};
use tektii_gateway_core::events::router::EventRouter;
use tektii_gateway_core::exit_management::{
    ExitHandler, ExitHandlerConfig, ExitHandling, ExitLegType,
};
use tektii_gateway_core::limit_close;
use tektii_gateway_core::state::StateManager;
use tektii_gateway_core::websocket::messages::{AccountEventType, OrderEventType, WsMessage};
use tektii_gateway_core::websocket::provider::ProviderEvent;

use crate::capabilities::OandaCapabilities;
use crate::credentials::OandaCredentials;
use crate::dedupe::PUBLISHED_TRANSACTIONS;
use crate::streaming::{ACCOUNT_FETCH_TIMEOUT, AccountFetcher, parse_transaction_time};

use tektii_gateway_core::adapter::{ProviderCapabilities, TradingAdapter};
use tektii_gateway_core::models::{
    Account, Bar, BarParams, CancelAllResult, CancelOrderResult, Capabilities,
    ClosePositionRequest, ConnectionStatus, ModifyOrderRequest, ModifyOrderResult, Order,
    OrderHandle, OrderQueryParams, OrderRequest, OrderStatus, Position, PositionSide, Quote, Side,
    Timeframe, Trade, TradeQueryParams, TradingPlatform, join_order_lists,
};

/// Base URL for Oanda practice (demo) accounts.
const OANDA_PRACTICE_REST_URL: &str = "https://api-fxpractice.oanda.com";
/// Base URL for Oanda live (real money) accounts.
const OANDA_LIVE_REST_URL: &str = "https://api-fxtrade.oanda.com";

/// `positionFill` that forbids opening: the fill may only reduce an existing
/// position. Omitting the field means DEFAULT, which on a hedging account
/// opens an opposing trade instead of closing the one an exit leg protects.
const REDUCE_ONLY_POSITION_FILL: &str = "REDUCE_ONLY";

/// Oanda `units` value meaning "the whole thing" on a close request.
const ALL_UNITS: &str = "ALL";

/// The most orders or trades Oanda lists in one response.
const MAX_LISTED: u32 = 500;

/// How long to wait for the trades that say what attached exits close. A reconnect
/// gives the whole lookup of an order 5 seconds.
const ATTACHED_EXIT_TIMEOUT: Duration = Duration::from_secs(2);

/// How long after a limit close was placed the same close still counts as a
/// retry of it, once it has filled.
const RETRY_WINDOW: Duration = Duration::from_secs(600);

/// What the gateway copies from a replaced order to its replacement: the exits
/// OANDA attaches when it fills, and the labels for the trade it opens.
///
/// Not `clientExtensions`: OANDA's documented replace hands those on when the
/// request leaves them out, and it can refuse the client order id of a live order.
const FIELDS_KEPT_ON_REPLACE: [&str; 5] = [
    "stopLossOnFill",
    "guaranteedStopLossOnFill",
    "takeProfitOnFill",
    "trailingStopLossOnFill",
    "tradeClientExtensions",
];

/// The only `Trade.state` a caller can still act on.
const OPEN_TRADE_STATE: &str = "OPEN";

/// Oanda REST API adapter implementing `TradingAdapter`.
pub struct OandaAdapter {
    /// HTTP client with connection pooling.
    client: Client,
    /// Base URL for REST API endpoints.
    base_url: String,
    /// Oanda account ID (included in every request URL).
    account_id: String,
    /// Bearer API token.
    api_token: Arc<SecretBox<String>>,
    /// Provider capabilities (defaults to netting until hedging detection runs).
    capabilities: OandaCapabilities,
    /// Lazily detected hedging mode from the account API.
    hedging_mode: OnceCell<bool>,

    /// State Manager for caching orders and positions.
    state_manager: Arc<StateManager>,
    /// Exit Handler for managing stop-loss and take-profit orders.
    exit_handler: Arc<ExitHandler>,
    event_router: Arc<EventRouter>,
    platform: TradingPlatform,
    /// Circuit breaker for detecting provider outages.
    circuit_breaker: Arc<RwLock<AdapterCircuitBreaker>>,
    /// Shared handle to the `WebSocketProvider`'s outbound event sender.
    ///
    /// Populated by the provider's `connect` (the two share this `Arc`). Lets
    /// the REST order path publish fill events onto the same stream strategies
    /// receive from — Oanda's transaction stream omits `ORDER_FILL`, so the
    /// synchronous REST fill is the only fill signal.
    provider_event_tx: Arc<RwLock<Option<mpsc::UnboundedSender<ProviderEvent>>>>,

    /// Limit closes whose submit failed without Oanda saying whether it placed
    /// them. Repeating the same close looks the earlier order up first.
    unresolved_limit_closes: Mutex<Vec<OrderRequest>>,
}

impl OandaAdapter {
    /// Create a new Oanda adapter with full event infrastructure.
    ///
    /// # Arguments
    ///
    /// * `credentials` - Oanda API credentials (token, account ID, optional URL overrides)
    /// * `broadcaster` - Broadcast channel for sending events to strategies
    /// * `platform` - Platform identifier (`OandaPractice` or `OandaLive`)
    ///
    /// # Base URL Resolution
    ///
    /// Priority order:
    /// 1. `credentials.rest_url` if set (for testing with mock servers)
    /// 2. `https://api-fxtrade.oanda.com` for `OandaLive`
    /// 3. `https://api-fxpractice.oanda.com` for `OandaPractice` and other variants
    /// # Errors
    ///
    /// Returns `reqwest::Error` if the HTTP client fails to build.
    pub fn new(
        credentials: &OandaCredentials,
        broadcaster: broadcast::Sender<WsMessage>,
        platform: TradingPlatform,
    ) -> Result<Self, reqwest::Error> {
        let base_url = credentials
            .rest_url
            .clone()
            .unwrap_or_else(|| match platform {
                TradingPlatform::OandaLive => OANDA_LIVE_REST_URL.to_string(),
                _ => OANDA_PRACTICE_REST_URL.to_string(),
            });

        let client = Client::builder()
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(10)
            .tcp_keepalive(Duration::from_secs(60))
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .build()?;

        let state_manager = Arc::new(StateManager::new());

        let exit_handler = Arc::new(ExitHandler::with_defaults(platform));

        let event_router = Arc::new(EventRouter::new(
            Arc::clone(&state_manager),
            Arc::clone(&exit_handler) as Arc<dyn ExitHandling>,
            broadcaster,
            platform,
        ));

        let circuit_breaker = Arc::new(RwLock::new(AdapterCircuitBreaker::new(
            3,
            Duration::from_secs(300),
            "oanda",
        )));

        Ok(Self {
            client,
            base_url,
            account_id: credentials.account_id.clone(),
            api_token: tektii_gateway_core::arc_secret(&credentials.api_token),
            capabilities: OandaCapabilities::new(),
            hedging_mode: OnceCell::new(),
            state_manager,
            exit_handler,
            event_router,
            platform,
            circuit_breaker,
            provider_event_tx: Arc::new(RwLock::new(None)),
            unresolved_limit_closes: Mutex::new(Vec::new()),
        })
    }

    /// Shared handle to the provider's outbound `ProviderEvent` sender, so the
    /// matching `OandaWebSocketProvider` can adopt the same `Arc` (via
    /// `with_event_tx`) and the REST order path can publish fills onto it.
    #[must_use]
    pub fn provider_event_tx_handle(
        &self,
    ) -> Arc<RwLock<Option<mpsc::UnboundedSender<ProviderEvent>>>> {
        Arc::clone(&self.provider_event_tx)
    }

    /// Publish the fill frames from the synchronous REST order response onto
    /// the provider's outbound event stream (if connected), preserving the
    /// caller's `client_order_id`. A `filled_quantity` short of the requested
    /// quantity (a partially filled IOC) is published as
    /// `OrderPartiallyFilled` with the real remaining quantity.
    ///
    /// Emits the same frame set as the stream conversion
    /// (`streaming::transaction_fill_to_messages`), so strategies receive one
    /// shape regardless of which path wins the fill's dedupe claim:
    /// 1. `Order` -- the order state change.
    /// 2. `Trade { TradeFilled }` -- carries the per-fill `commission`.
    /// 3. `Financing` -- only when the fill settles non-zero carry.
    ///
    /// The transaction stream delivers the same fill; the caller must have
    /// claimed the fill's transaction id (see `place_order`) before this is
    /// called, so the stream copy is suppressed.
    async fn emit_rest_fill(
        &self,
        request: &tektii_gateway_core::models::OrderRequest,
        fill: &OandaTransaction,
        filled_quantity: Decimal,
    ) {
        let guard = self.provider_event_tx.read().await;
        let Some(tx) = guard.as_ref() else {
            debug!("provider event sender not connected; REST fill not published");
            return;
        };

        let (event, status) = if filled_quantity < request.quantity {
            (
                OrderEventType::OrderPartiallyFilled,
                OrderStatus::PartiallyFilled,
            )
        } else {
            (OrderEventType::OrderFilled, OrderStatus::Filled)
        };
        let average_fill_price = parse_price(fill.price.as_deref());
        let order_id = fill.order_id.clone().unwrap_or_else(|| fill.id.clone());
        let position_id = Self::fill_position_id(
            fill.instrument.as_deref().unwrap_or(&request.symbol),
            request.side,
            fill.trade_opened.as_ref(),
            &fill.trades_closed,
            fill.trade_reduced.as_ref(),
        );
        let order = Order {
            id: order_id.clone(),
            client_order_id: request.client_order_id.clone(),
            symbol: request.symbol.clone(),
            side: request.side,
            order_type: request.order_type,
            quantity: request.quantity,
            filled_quantity,
            remaining_quantity: request.quantity - filled_quantity,
            limit_price: request.limit_price,
            stop_price: request.stop_price,
            stop_loss: None,
            take_profit: None,
            trailing_distance: None,
            trailing_type: None,
            average_fill_price,
            status,
            reject_reason: None,
            position_id,
            parent_order_id: None,
            reduce_only: None,
            post_only: None,
            hidden: None,
            display_quantity: None,
            oco_group_id: None,
            correlation_id: None,
            time_in_force: request.time_in_force,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };

        let commission = fill
            .commission
            .as_deref()
            .and_then(|c| Decimal::from_str(c).ok())
            .unwrap_or(Decimal::ZERO);
        let timestamp = parse_transaction_time(fill.time.as_deref());
        let trade = Trade {
            // The fill transaction id identifies the execution, matching the
            // stream conversion.
            id: fill.id.clone(),
            order_id,
            symbol: request.symbol.clone(),
            side: request.side,
            quantity: filled_quantity,
            price: average_fill_price.unwrap_or(Decimal::ZERO),
            commission,
            // Home currency is not carried on the transaction (see the stream
            // conversion's docs).
            commission_currency: String::new(),
            is_maker: None,
            timestamp,
        };

        let mut messages = vec![
            WsMessage::Order {
                event,
                order,
                parent_order_id: None,
                timestamp: Utc::now(),
            },
            WsMessage::trade(trade),
        ];
        if let Some(amount) = fill
            .financing
            .as_deref()
            .and_then(|f| Decimal::from_str(f).ok())
            && !amount.is_zero()
        {
            messages.push(WsMessage::Financing {
                symbol: request.symbol.clone(),
                amount,
                timestamp,
            });
        }

        for msg in messages {
            if tx.send(ProviderEvent::live(msg)).is_err() {
                debug!("no provider event receiver; REST fill dropped");
                return;
            }
        }
    }

    /// Publish one `WsMessage::Account` snapshot after a synchronous REST fill,
    /// ordered after the fill's own frames so consumers (the canary) can
    /// attribute snapshot->fill. Balance comes from the fill's
    /// `accountBalance`; equity/margin/unrealized from a bounded account-summary
    /// fetch. Skipped entirely -- never zeros -- on any fetch/parse failure.
    ///
    /// Only called when this REST path won the fill's dedupe claim; when the
    /// transaction stream publishes the fill instead, the stream-side hook in
    /// `streaming::process_transaction_buffer` emits the snapshot.
    async fn emit_rest_fill_account_snapshot(&self, fill: &OandaTransaction) {
        // Clone the sender and release the lock before the summary fetch: the
        // provider's `connect` takes the write side on every (re)connect, and
        // tokio's write-preferring RwLock would queue all other readers behind
        // it for the duration of the fetch.
        let tx = {
            let guard = self.provider_event_tx.read().await;
            let Some(tx) = guard.as_ref() else {
                debug!("provider event sender not connected; account snapshot not published");
                return;
            };
            tx.clone()
        };

        let fetcher = AccountFetcher {
            client: &self.client,
            rest_url: &self.base_url,
            api_token: self.api_token.expose_secret(),
            account_id: &self.account_id,
            platform: self.platform,
            timeout: ACCOUNT_FETCH_TIMEOUT,
        };
        let Some(account) = fetcher
            .account_snapshot_for_fill(fill.account_balance.as_deref())
            .await
        else {
            return;
        };

        if tx
            .send(ProviderEvent::live(WsMessage::Account {
                event: AccountEventType::BalanceUpdated,
                account,
                timestamp: parse_transaction_time(fill.time.as_deref()),
            }))
            .is_err()
        {
            debug!("no provider event receiver; account snapshot dropped");
        }
    }

    /// Publish a synchronous-cancel `Order` event from the REST order
    /// response onto the provider's outbound event stream (if connected),
    /// preserving the caller's `client_order_id`. Oanda cancels a missed
    /// IOC/FOK order inside the create request itself, so the REST response
    /// is the synchronous cancel signal. The transaction stream delivers the
    /// same `ORDER_CANCEL`; the caller must have claimed the cancel's
    /// transaction id (see `place_order`) before this is called, so the
    /// stream copy is suppressed. A non-zero `filled_quantity` (a partially
    /// filled IOC whose remainder was cancelled) carries the order's final
    /// fill state on the terminal event.
    async fn emit_rest_cancel(
        &self,
        request: &tektii_gateway_core::models::OrderRequest,
        order_id: &str,
        filled_quantity: Decimal,
        average_fill_price: Option<Decimal>,
    ) {
        let guard = self.provider_event_tx.read().await;
        let Some(tx) = guard.as_ref() else {
            debug!("provider event sender not connected; REST cancel not published");
            return;
        };

        let order = Order {
            id: order_id.to_string(),
            client_order_id: request.client_order_id.clone(),
            symbol: request.symbol.clone(),
            side: request.side,
            order_type: request.order_type,
            quantity: request.quantity,
            filled_quantity,
            remaining_quantity: request.quantity - filled_quantity,
            limit_price: request.limit_price,
            stop_price: request.stop_price,
            stop_loss: None,
            take_profit: None,
            trailing_distance: None,
            trailing_type: None,
            average_fill_price,
            status: OrderStatus::Cancelled,
            reject_reason: None,
            position_id: None,
            parent_order_id: None,
            reduce_only: None,
            post_only: None,
            hidden: None,
            display_quantity: None,
            oco_group_id: None,
            correlation_id: None,
            time_in_force: request.time_in_force,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };

        if tx
            .send(ProviderEvent::live(WsMessage::Order {
                event: OrderEventType::OrderCancelled,
                order,
                parent_order_id: None,
                timestamp: Utc::now(),
            }))
            .is_err()
        {
            debug!("no provider event receiver; REST cancel dropped");
        }
    }

    /// Enable custom `ExitHandler` configuration.
    #[must_use]
    #[allow(dead_code)]
    pub fn with_exit_handler(mut self, config: ExitHandlerConfig) -> Self {
        let exit_handler = Arc::new(ExitHandler::new(self.platform, config));
        self.exit_handler = exit_handler;
        self
    }

    #[must_use]
    #[allow(dead_code)]
    pub fn state_manager(&self) -> Arc<StateManager> {
        Arc::clone(&self.state_manager)
    }

    #[must_use]
    pub fn exit_handler(&self) -> Arc<ExitHandler> {
        Arc::clone(&self.exit_handler)
    }

    #[must_use]
    pub fn event_router(&self) -> Arc<EventRouter> {
        Arc::clone(&self.event_router)
    }

    #[must_use]
    #[allow(dead_code)]
    pub fn platform_id(&self) -> TradingPlatform {
        self.platform
    }

    async fn check_circuit_breaker(&self) -> GatewayResult<()> {
        let breaker = self.circuit_breaker.read().await;
        if breaker.is_open() {
            return Err(breaker.open_error());
        }
        Ok(())
    }

    async fn record_if_outage(&self, error: &GatewayError) {
        if is_outage_error(error) {
            let mut breaker = self.circuit_breaker.write().await;
            breaker.record_failure();
        }
    }

    /// Build an account-scoped URL: `{base}/v3/accounts/{id}{path}`.
    fn account_url(&self, path: &str) -> String {
        format!("{}/v3/accounts/{}{}", self.base_url, self.account_id, path)
    }

    /// Build an instrument URL: `{base}/v3/instruments/{instrument}{path}`.
    fn instrument_url(&self, instrument: &str, path: &str) -> String {
        format!("{}/v3/instruments/{}{}", self.base_url, instrument, path)
    }

    /// Returns the `Authorization: Bearer <token>` header value.
    fn auth_header(&self) -> String {
        format!("Bearer {}", self.api_token.expose_secret())
    }

    /// Convert gateway `Side` + `Decimal` quantity to Oanda signed units string.
    fn to_oanda_units(side: Side, quantity: Decimal) -> String {
        match side {
            Side::Buy => quantity.to_string(),
            Side::Sell => format!("-{quantity}"),
        }
    }

    /// Parse Oanda signed units string into `(Side, Decimal)`.
    pub(crate) fn from_oanda_units(units: &str) -> GatewayResult<(Side, Decimal)> {
        let d = Decimal::from_str(units).map_err(|_| GatewayError::InvalidValue {
            field: "units".to_string(),
            provided: Some(units.to_string()),
            message: format!("Cannot parse Oanda units '{units}' as decimal"),
        })?;

        if d.is_sign_negative() {
            Ok((Side::Sell, d.abs()))
        } else {
            Ok((Side::Buy, d))
        }
    }

    /// Convert gateway `OrderType` to Oanda order type string.
    fn to_oanda_order_type(
        order_type: tektii_gateway_core::models::OrderType,
    ) -> GatewayResult<&'static str> {
        match order_type {
            tektii_gateway_core::models::OrderType::Market => Ok("MARKET"),
            tektii_gateway_core::models::OrderType::Limit => Ok("LIMIT"),
            tektii_gateway_core::models::OrderType::Stop => Ok("STOP"),
            tektii_gateway_core::models::OrderType::StopLimit => Ok("MARKET_IF_TOUCHED"),
            tektii_gateway_core::models::OrderType::TrailingStop => {
                Err(GatewayError::UnsupportedOperation {
                    operation: "standalone trailing stop order".to_string(),
                    provider: "oanda".to_string(),
                })
            }
        }
    }

    /// Parse Oanda order type string to gateway `OrderType`.
    pub(crate) fn from_oanda_order_type(
        oanda_type: &str,
    ) -> GatewayResult<tektii_gateway_core::models::OrderType> {
        match oanda_type {
            "MARKET" => Ok(tektii_gateway_core::models::OrderType::Market),
            "LIMIT" | "TAKE_PROFIT" => Ok(tektii_gateway_core::models::OrderType::Limit),
            "STOP" | "STOP_LOSS" | "GUARANTEED_STOP_LOSS" => {
                Ok(tektii_gateway_core::models::OrderType::Stop)
            }
            "MARKET_IF_TOUCHED" => Ok(tektii_gateway_core::models::OrderType::StopLimit),
            "TRAILING_STOP_LOSS" => Ok(tektii_gateway_core::models::OrderType::TrailingStop),
            other => Err(GatewayError::InvalidValue {
                field: "order_type".to_string(),
                provided: Some(other.to_string()),
                message: format!("Unknown order type from Oanda: {other}"),
            }),
        }
    }

    /// Each SL/TP leg carries the synthesized-exit id convention
    /// (`{parent_client_order_id}-{sl|tp}`) so the server-side dependent order's
    /// fill is pairable by client id, matching the id the client-side exit path
    /// would have minted for the same leg.
    fn leg_client_extensions(
        parent_client_order_id: Option<&str>,
        leg: ExitLegType,
    ) -> Option<OandaClientExtensions> {
        parent_client_order_id
            .filter(|id| !id.is_empty())
            .map(|id| OandaClientExtensions {
                id: Some(format!("{id}-{suffix}", suffix = leg.client_order_suffix())),
                tag: None,
                comment: None,
            })
    }

    /// Fetch an order as OANDA sends it.
    async fn get_raw_order(&self, order_id: &str) -> GatewayResult<serde_json::Value> {
        // Oanda wraps single order in {"order": {...}}
        #[derive(Deserialize)]
        struct SingleOrderResponse {
            order: serde_json::Value,
        }

        let url = self.account_url(&format!("/orders/{order_id}"));
        let result: GatewayResult<SingleOrderResponse> = self.get_json(&url).await;

        if let Err(ref error) = result {
            self.record_if_outage(error).await;
            if matches!(error, GatewayError::ProviderError { message, .. } if message.contains("404"))
            {
                return Err(GatewayError::OrderNotFound {
                    id: order_id.to_string(),
                });
            }
        }

        Ok(result?.order)
    }

    /// Add to a filled order what the transaction that filled it says.
    ///
    /// The order is left with nothing filled if OANDA does not answer.
    async fn add_fill(&self, order: &mut Order, transaction_id: &str) {
        #[derive(Deserialize)]
        struct SingleTransactionResponse {
            transaction: OandaTransaction,
        }

        let url = self.account_url(&format!("/transactions/{transaction_id}"));
        let fill = match self.get_json::<SingleTransactionResponse>(&url).await {
            Ok(response) => response.transaction,
            Err(error) => {
                self.record_if_outage(&error).await;
                warn!(
                    order_id = %order.id,
                    transaction_id,
                    error = %error,
                    "Could not read the fill of an order"
                );
                return;
            }
        };
        Self::apply_fill(order, fill);
    }

    fn apply_fill(order: &mut Order, fill: OandaTransaction) {
        let Some((side, filled)) = fill
            .units
            .as_deref()
            .and_then(|units| Self::from_oanda_units(units).ok())
        else {
            warn!(order_id = %order.id, transaction_id = %fill.id, "Fill of an order has no units");
            return;
        };

        // An exit leg names neither its instrument nor its units, only its trade.
        if let Some(instrument) = fill.instrument {
            order.symbol = instrument;
        }
        order.side = side;
        order.quantity = order.quantity.max(filled);
        order.filled_quantity = filled;
        order.remaining_quantity = order.quantity - filled;
        order.average_fill_price = parse_price(fill.price.as_deref());
        order.position_id = Self::fill_position_id(
            &order.symbol,
            side,
            fill.trade_opened.as_ref(),
            &fill.trades_closed,
            fill.trade_reduced.as_ref(),
        );
    }

    /// The order that replaces a stop-loss or take-profit attached to a trade, at its
    /// new price.
    ///
    /// Oanda gives these no instrument or units: each closes the trade it names.
    fn moved_exit(
        exit: &serde_json::Value,
        request: &ModifyOrderRequest,
    ) -> GatewayResult<serde_json::Value> {
        let (field, price, other_price) = if exit["type"] == "STOP_LOSS" {
            ("stop_price", request.stop_price, request.limit_price)
        } else {
            ("limit_price", request.limit_price, request.stop_price)
        };
        let asks_for_more = [
            other_price,
            request.quantity,
            request.stop_loss,
            request.take_profit,
        ]
        .iter()
        .any(Option::is_some);
        let Some(price) = price.filter(|_| !asks_for_more) else {
            return Err(GatewayError::InvalidRequest {
                message: format!("Only {field} can change on an exit attached to an Oanda trade"),
                field: Some(field.to_string()),
            });
        };

        let mut replacement = serde_json::json!({
            "type": exit["type"],
            "tradeID": exit["tradeID"],
            "price": price.to_string(),
        });
        for kept in ["timeInForce", "gtdTime", "triggerCondition"] {
            if !exit[kept].is_null() {
                replacement[kept] = exit[kept].clone();
            }
        }
        Ok(replacement)
    }

    /// Send the order that takes the place of `original`, and read it back.
    async fn replace_order(
        &self,
        order_id: &str,
        original: &serde_json::Value,
        replacement: &serde_json::Value,
    ) -> GatewayResult<ModifyOrderResult> {
        let url = self.account_url(&format!("/orders/{order_id}"));
        let downstream_start = Instant::now();

        let response = self
            .client
            .put(&url)
            .header("Authorization", self.auth_header())
            .header("Content-Type", "application/json")
            .json(&serde_json::json!({ "order": replacement }))
            .send()
            .await
            .map_err(|e| GatewayError::ProviderError {
                message: format!("Request failed: {e}"),
                provider: Some("oanda".to_string()),
                source: None,
            })?;

        let downstream_time = downstream_start.elapsed();
        debug!(
            downstream_ms = downstream_time.as_secs_f64() * 1000.0,
            "Oanda PUT /orders/{} completed", order_id
        );

        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(GatewayError::OrderNotFound {
                id: order_id.to_string(),
            });
        }
        if !status.is_success() {
            let body = response
                .json::<serde_json::Value>()
                .await
                .unwrap_or_else(|_| serde_json::json!({"errorMessage": "Unknown error"}));
            let error = Self::map_http_error(status, &body);
            self.record_if_outage(&error).await;
            return Err(error);
        }

        // After successful modification, Oanda returns a new order (the replacement).
        // The old order is cancelled. Fetch the replacement.
        // The response contains orderCancelTransaction and replacementOrderCreateTransaction.
        let resp_body: serde_json::Value = response
            .json()
            .await
            .map_err(|e| GatewayError::internal(format!("Failed to parse modify response: {e}")))?;

        let order = if let Some(create_tx) = resp_body.get("orderCreateTransaction") {
            if let Some(new_id) = create_tx.get("id").and_then(|v| v.as_str()) {
                match self.get_order(new_id).await {
                    Ok(order) => order,
                    Err(error) => {
                        warn!(order_id, new_id, %error, "Modify went through, but the new order could not be read");
                        // An error would hide the id of an order that is live.
                        Self::accepted_replacement(original, replacement, &resp_body)
                            .map_err(|_| error)?
                    }
                }
            } else {
                self.get_order(order_id).await?
            }
        } else {
            self.get_order(order_id).await?
        };

        Ok(ModifyOrderResult {
            order,
            previous_order_id: Some(order_id.to_string()),
        })
    }

    /// The new order as OANDA's answer to the replacement describes it.
    fn accepted_replacement(
        original: &serde_json::Value,
        replacement: &serde_json::Value,
        response: &serde_json::Value,
    ) -> GatewayResult<Order> {
        let fill = OandaTransaction::deserialize(&response["orderFillTransaction"]).ok();
        let state = if fill.is_some() {
            "FILLED"
        } else if response["replacingOrderCancelTransaction"].is_object() {
            "CANCELLED"
        } else {
            "PENDING"
        };

        let mut raw = original.clone();
        for (field, value) in replacement.as_object().into_iter().flatten() {
            raw[field] = value.clone();
        }
        let created = &response["orderCreateTransaction"];
        raw["id"] = created["id"].clone();
        raw["createTime"] = created["time"].as_str().unwrap_or_default().into();
        raw["state"] = state.into();

        let mut order = Self::translate_raw_order(&raw)?;
        if let Some(fill) = fill {
            Self::apply_fill(&mut order, fill);
        }
        Ok(order)
    }

    /// Translate an order as OANDA sends it to a gateway `Order`.
    fn translate_raw_order(raw: &serde_json::Value) -> GatewayResult<Order> {
        Self::translate_oanda_order(Self::parse_raw_order(raw)?)
    }

    fn parse_raw_order(raw: &serde_json::Value) -> GatewayResult<OandaOrder> {
        OandaOrder::deserialize(raw)
            .map_err(|e| GatewayError::internal(format!("Failed to parse Oanda response: {e}")))
    }

    /// Convert gateway `TimeInForce` to Oanda string.
    fn to_oanda_tif(tif: tektii_gateway_core::models::TimeInForce) -> &'static str {
        match tif {
            tektii_gateway_core::models::TimeInForce::Gtc => "GTC",
            tektii_gateway_core::models::TimeInForce::Day => "GFD",
            tektii_gateway_core::models::TimeInForce::Ioc => "IOC",
            tektii_gateway_core::models::TimeInForce::Fok => "FOK",
        }
    }

    /// Parse Oanda time-in-force string to gateway `TimeInForce`.
    fn from_oanda_tif(tif: &str) -> GatewayResult<tektii_gateway_core::models::TimeInForce> {
        match tif {
            "GTC" | "GTD" => Ok(tektii_gateway_core::models::TimeInForce::Gtc),
            "GFD" => Ok(tektii_gateway_core::models::TimeInForce::Day),
            "IOC" => Ok(tektii_gateway_core::models::TimeInForce::Ioc),
            "FOK" => Ok(tektii_gateway_core::models::TimeInForce::Fok),
            other => Err(GatewayError::InvalidValue {
                field: "time_in_force".to_string(),
                provided: Some(other.to_string()),
                message: format!("Unknown time in force from Oanda: {other}"),
            }),
        }
    }

    /// Parse Oanda order state to gateway `OrderStatus`.
    pub(crate) fn from_oanda_order_state(
        state: &str,
    ) -> GatewayResult<tektii_gateway_core::models::OrderStatus> {
        match state {
            "PENDING" => Ok(tektii_gateway_core::models::OrderStatus::Open),
            "FILLED" | "TRIGGERED" => Ok(tektii_gateway_core::models::OrderStatus::Filled),
            "CANCELLED" => Ok(tektii_gateway_core::models::OrderStatus::Cancelled),
            other => Err(GatewayError::InvalidValue {
                field: "state".to_string(),
                provided: Some(other.to_string()),
                message: format!("Unknown order state from Oanda: {other}"),
            }),
        }
    }

    /// Translate an `OandaOrder` to a gateway `Order`.
    fn translate_oanda_order(oanda_order: OandaOrder) -> GatewayResult<Order> {
        let (side, quantity) = if let Some(ref units) = oanda_order.units {
            Self::from_oanda_units(units)?
        } else {
            (Side::Buy, Decimal::ZERO)
        };

        let price = oanda_order
            .price
            .as_ref()
            .and_then(|s| Decimal::from_str(s).ok());

        let order_type = Self::from_oanda_order_type(&oanda_order.order_type)?;

        // For limit orders, the price is the limit price
        // For stop orders, the price is the stop price
        let (limit_price, stop_price) = match order_type {
            tektii_gateway_core::models::OrderType::Limit => (price, None),
            tektii_gateway_core::models::OrderType::Stop => (None, price),
            tektii_gateway_core::models::OrderType::StopLimit => (price, price),
            _ => (None, None),
        };

        let tif = oanda_order
            .time_in_force
            .as_deref()
            .map(Self::from_oanda_tif)
            .transpose()?
            .unwrap_or(tektii_gateway_core::models::TimeInForce::Gtc);

        let status = Self::from_oanda_order_state(&oanda_order.state)?;

        let client_extensions = oanda_order.client_extensions.unwrap_or_default();
        // Only a limit close is tagged by the gateway; any other tag is the
        // caller's own.
        let position_id = client_extensions
            .tag
            .filter(|_| is_limit_close_id(client_extensions.id.as_deref()));

        let symbol = oanda_order
            .instrument
            .as_deref()
            .unwrap_or_default()
            .to_string();

        let created_at = chrono::DateTime::parse_from_rfc3339(&oanda_order.create_time)
            .map_or_else(|_| chrono::Utc::now(), |dt| dt.with_timezone(&chrono::Utc));

        Ok(Order {
            id: oanda_order.id,
            client_order_id: client_extensions.id,
            symbol,
            side,
            order_type,
            time_in_force: tif,
            quantity,
            filled_quantity: Decimal::ZERO, // Oanda doesn't expose partial fill qty on orders
            remaining_quantity: quantity,
            limit_price,
            stop_price,
            average_fill_price: None,
            status,
            stop_loss: oanda_order
                .stop_loss_on_fill
                .as_ref()
                .and_then(|sl| parse_price(sl.price.as_deref())),
            take_profit: oanda_order
                .take_profit_on_fill
                .as_ref()
                .and_then(|tp| Decimal::from_str(&tp.price).ok()),
            trailing_distance: oanda_order
                .trailing_stop_loss_on_fill
                .as_ref()
                .and_then(|ts| Decimal::from_str(&ts.distance).ok()),
            trailing_type: None,
            reject_reason: None,
            position_id,
            parent_order_id: None,
            reduce_only: oanda_order
                .position_fill
                .as_deref()
                .map(|fill| fill == REDUCE_ONLY_POSITION_FILL),
            post_only: None,
            hidden: None,
            display_quantity: None,
            oco_group_id: None,
            correlation_id: None,
            created_at,
            updated_at: created_at, // Oanda doesn't have a separate updated_at
        })
    }

    /// Translate an `OandaPosition` into zero, one, or two gateway `Position`s.
    fn translate_oanda_position(oanda_pos: &OandaPosition) -> Vec<Position> {
        let mut positions = Vec::new();
        let symbol = oanda_pos.instrument.clone();

        if oanda_pos.long.units != "0" {
            let quantity = Decimal::from_str(&oanda_pos.long.units).unwrap_or_default();
            let avg_price = oanda_pos
                .long
                .average_price
                .as_deref()
                .and_then(|s| Decimal::from_str(s).ok())
                .unwrap_or_default();
            let unrealized_pnl = oanda_pos
                .long
                .unrealized_pl
                .as_deref()
                .and_then(|s| Decimal::from_str(s).ok())
                .unwrap_or_default();

            positions.push(Position {
                id: format!("{}_LONG", oanda_pos.instrument),
                symbol: symbol.clone(),
                side: PositionSide::Long,
                quantity: quantity.abs(),
                average_entry_price: Some(avg_price),
                current_price: Some(Decimal::ZERO),
                unrealized_pnl: Some(unrealized_pnl),
                realized_pnl: Decimal::ZERO,
                margin_mode: None,
                leverage: None,
                liquidation_price: None,
                opened_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            });
        }

        if oanda_pos.short.units != "0" {
            let quantity = Decimal::from_str(&oanda_pos.short.units).unwrap_or_default();
            let avg_price = oanda_pos
                .short
                .average_price
                .as_deref()
                .and_then(|s| Decimal::from_str(s).ok())
                .unwrap_or_default();
            let unrealized_pnl = oanda_pos
                .short
                .unrealized_pl
                .as_deref()
                .and_then(|s| Decimal::from_str(s).ok())
                .unwrap_or_default();

            positions.push(Position {
                id: format!("{}_SHORT", oanda_pos.instrument),
                symbol,
                side: PositionSide::Short,
                quantity: quantity.abs(),
                average_entry_price: Some(avg_price),
                current_price: Some(Decimal::ZERO),
                unrealized_pnl: Some(unrealized_pnl),
                realized_pnl: Decimal::ZERO,
                margin_mode: None,
                leverage: None,
                liquidation_price: None,
                opened_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            });
        }

        positions
    }

    /// Map Oanda trade to gateway `Trade`.
    fn translate_oanda_trade(oanda_trade: &OandaTrade) -> GatewayResult<Trade> {
        let (side, quantity) = Self::from_oanda_units(&oanda_trade.current_units)?;
        let price = Decimal::from_str(&oanda_trade.price).unwrap_or_default();
        let symbol = oanda_trade.instrument.clone();

        let timestamp = chrono::DateTime::parse_from_rfc3339(&oanda_trade.open_time)
            .map_or_else(|_| chrono::Utc::now(), |dt| dt.with_timezone(&chrono::Utc));

        Ok(Trade {
            id: oanda_trade.id.clone(),
            order_id: String::new(), // Oanda trades don't directly expose the originating order ID
            symbol,
            side,
            quantity,
            price,
            // Commission is a per-fill *transaction* field on OANDA, not exposed on the
            // REST Trade object, so it cannot be sourced here regardless of pricing model.
            // Verified against a practice account: spread-bet/practice fills report
            // commission 0 anyway (spread-only). Per-fill commission, when an account
            // charges it, reaches strategies via the WS Trade event on ORDER_FILL.
            commission: Decimal::ZERO,
            commission_currency: String::new(),
            is_maker: None,
            timestamp,
        })
    }

    /// Represent one Oanda trade as a gateway position.
    ///
    /// On a hedging account a trade *is* the unit a caller reduces, so it is
    /// reported under its own trade id rather than the side-level id
    /// `translate_oanda_position` mints.
    fn translate_oanda_trade_to_position(trade: &OandaTrade) -> GatewayResult<Position> {
        let (side, quantity) = Self::from_oanda_units(&trade.current_units)?;
        let opened_at = chrono::DateTime::parse_from_rfc3339(&trade.open_time)
            .map_or_else(|_| Utc::now(), |dt| dt.with_timezone(&Utc));

        Ok(Position {
            id: trade.id.clone(),
            symbol: trade.instrument.clone(),
            side: match side {
                Side::Buy => PositionSide::Long,
                Side::Sell => PositionSide::Short,
            },
            quantity,
            average_entry_price: Some(Decimal::from_str(&trade.price).unwrap_or_default()),
            current_price: Some(Decimal::ZERO),
            unrealized_pnl: Some(
                trade
                    .unrealized_pl
                    .as_deref()
                    .and_then(|pl| Decimal::from_str(pl).ok())
                    .unwrap_or_default(),
            ),
            realized_pnl: Decimal::ZERO,
            margin_mode: None,
            leverage: None,
            liquidation_price: None,
            opened_at,
            updated_at: Utc::now(),
        })
    }

    /// Fetch one open trade by its Oanda trade id.
    ///
    /// A trade the broker does not know, or one that is no longer open, is
    /// reported as a missing position — from a caller's point of view there is
    /// nothing there to act on either way.
    async fn fetch_trade(&self, trade_id: &str) -> GatewayResult<OandaTrade> {
        let url = self.account_url(&format!("/trades/{trade_id}"));
        let result: GatewayResult<OandaTradeResponse> = self.get_json(&url).await;

        if let Err(ref error) = result {
            self.record_if_outage(error).await;
            if matches!(error, GatewayError::ProviderError { message, .. } if message.contains("404"))
            {
                return Err(GatewayError::PositionNotFound {
                    id: trade_id.to_string(),
                });
            }
        }

        let trade = result?.trade;
        if trade.state != OPEN_TRADE_STATE {
            return Err(GatewayError::PositionNotFound {
                id: trade_id.to_string(),
            });
        }

        Ok(trade)
    }

    /// Close `units` of one specific trade via `PUT /trades/{id}/close`.
    ///
    /// `units` is either a decimal string or `ALL`.
    async fn close_trade(&self, trade_id: &str, units: String) -> GatewayResult<OrderHandle> {
        let url = self.account_url(&format!("/trades/{trade_id}/close"));
        self.put_close(
            &url,
            &OandaTradeCloseRequest { units },
            trade_id,
            "orderFillTransaction",
        )
        .await
    }

    /// PUT a close request and report the fill under `fill_key` as the handle.
    ///
    /// The position-level and trade-level closes differ only in endpoint, body,
    /// and which fill transaction the response carries; a 404 means the thing
    /// being closed is not there.
    async fn put_close<B: serde::Serialize + Sync>(
        &self,
        url: &str,
        body: &B,
        closed_id: &str,
        fill_key: &str,
    ) -> GatewayResult<OrderHandle> {
        let downstream_start = Instant::now();

        let response = self
            .client
            .put(url)
            .header("Authorization", self.auth_header())
            .header("Content-Type", "application/json")
            .json(body)
            .send()
            .await
            .map_err(|e| GatewayError::ProviderError {
                message: format!("Request failed: {e}"),
                provider: Some("oanda".to_string()),
                source: None,
            })?;

        debug!(
            downstream_ms = downstream_start.elapsed().as_secs_f64() * 1000.0,
            url, "Oanda close request completed"
        );

        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(GatewayError::PositionNotFound {
                id: closed_id.to_string(),
            });
        }
        if !status.is_success() {
            let body = response
                .json::<serde_json::Value>()
                .await
                .unwrap_or_else(|_| serde_json::json!({"errorMessage": "Unknown error"}));
            let error = Self::map_http_error(status, &body);
            self.record_if_outage(&error).await;
            return Err(error);
        }

        let resp_body: serde_json::Value = response
            .json()
            .await
            .map_err(|e| GatewayError::internal(format!("Failed to parse close response: {e}")))?;

        let order_id = resp_body
            .get(fill_key)
            .and_then(|tx| tx.get("id"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown")
            .to_string();

        Ok(OrderHandle {
            id: order_id,
            client_order_id: None,
            correlation_id: None,
            status: OrderStatus::Filled,
        })
    }

    /// Reduce one specific trade on behalf of a reduce-only market order.
    ///
    /// `positionFill: REDUCE_ONLY` only constrains the fill to the position, so
    /// on a hedging account holding several same-side trades Oanda chooses
    /// which of them to reduce. Naming the trade removes that choice.
    ///
    /// The trade is read back first: a position id pointing at another
    /// instrument, or at a trade already on the order's own side, would
    /// otherwise close something the caller never meant to touch.
    async fn reduce_trade(
        &self,
        trade_id: &str,
        request: &tektii_gateway_core::models::OrderRequest,
    ) -> GatewayResult<OrderHandle> {
        let trade = self.fetch_trade(trade_id).await?;

        if trade.instrument != request.symbol {
            return Err(GatewayError::InvalidRequest {
                message: format!(
                    "trade {trade_id} is on {}, not {}",
                    trade.instrument, request.symbol
                ),
                field: Some("position_id".to_string()),
            });
        }

        let (trade_side, open_units) = Self::from_oanda_units(&trade.current_units)?;
        if trade_side == request.side {
            return Err(GatewayError::InvalidRequest {
                message: format!(
                    "a {:?} order cannot reduce trade {trade_id}, which is itself {:?}",
                    request.side, trade_side
                ),
                field: Some("position_id".to_string()),
            });
        }

        let units = if request.quantity >= open_units {
            ALL_UNITS.to_string()
        } else {
            request.quantity.to_string()
        };

        self.close_trade(trade_id, units).await
    }

    /// Close a position, or part of it, with a limit order that waits at Oanda.
    async fn close_at_limit(
        &self,
        position_id: &str,
        quantity: Option<Decimal>,
        limit_price: Decimal,
    ) -> GatewayResult<OrderHandle> {
        if let PositionTarget::Trade(trade_id) = Self::parse_position_id(position_id) {
            self.require_only_trade_on_its_side(&trade_id).await?;
        }
        let order = limit_close::order_for(self, position_id, quantity, limit_price).await?;
        let Some(earlier) = self.unresolved_try_of(&order) else {
            return self.send_limit_close(&order).await;
        };

        match self.find_limit_close(&earlier).await? {
            Some(placed) => {
                self.forget_unresolved(&earlier);
                // A close that filled long ago answers an old request, not this one.
                let is_over = placed.status == OrderStatus::Cancelled
                    || (placed.status == OrderStatus::Filled
                        && placed.created_at < Utc::now() - RETRY_WINDOW);
                if is_over {
                    self.send_limit_close(&order).await
                } else {
                    Ok(Self::handle_for(placed))
                }
            }
            None => self.resend_limit_close(&earlier).await,
        }
    }

    /// Send a limit close, and remember it if its outcome is unknown.
    async fn send_limit_close(&self, order: &OrderRequest) -> GatewayResult<OrderHandle> {
        let result = self.submit_order(order).await;
        match &result {
            Ok(_) => self.forget_unresolved(order),
            Err(
                GatewayError::ProviderError { .. }
                | GatewayError::ProviderUnavailable { .. }
                | GatewayError::Internal { .. },
            ) => {
                self.forget_unresolved(order);
                self.unresolved_limit_closes().push(order.clone());
            }
            Err(_) => {}
        }
        result.map_err(|e| Self::name_order(e, order))
    }

    /// Send a limit close again that Oanda does not list, perhaps only not yet.
    ///
    /// It keeps its client order id. Oanda refuses one that a pending order
    /// has, so this cannot leave two orders waiting.
    async fn resend_limit_close(&self, earlier: &OrderRequest) -> GatewayResult<OrderHandle> {
        let result = self.send_limit_close(earlier).await;
        if let Err(GatewayError::InvalidRequest { .. } | GatewayError::OrderRejected { .. }) =
            &result
            && let Some(placed) = self.find_limit_close(earlier).await?
        {
            self.forget_unresolved(earlier);
            return Ok(Self::handle_for(placed));
        }
        result
    }

    /// Refuse a trade that shares its instrument and side with another.
    ///
    /// Oanda has no limit order that closes one named trade, so it could close
    /// the other one.
    async fn require_only_trade_on_its_side(&self, trade_id: &str) -> GatewayResult<()> {
        let trade = self.get_position(trade_id).await?;
        let side = match trade.side {
            PositionSide::Long => "LONG",
            PositionSide::Short => "SHORT",
        };
        let whole_side = format!("{}_{side}", trade.symbol);
        if self.get_position(&whole_side).await?.quantity > trade.quantity {
            return Err(GatewayError::unsupported(
                format!(
                    "close_position at a limit price for one of several trades \
                     (close {whole_side} instead)"
                ),
                "oanda",
            ));
        }
        Ok(())
    }

    fn unresolved_limit_closes(&self) -> MutexGuard<'_, Vec<OrderRequest>> {
        self.unresolved_limit_closes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn forget_unresolved(&self, order: &OrderRequest) {
        self.unresolved_limit_closes()
            .retain(|kept| kept.client_order_id != order.client_order_id);
    }

    /// The unresolved limit close that `order` repeats, if there is one.
    ///
    /// The caller of a limit close cannot name its client order id, so a retry
    /// arrives under a new one and has to be matched on everything else.
    fn unresolved_try_of(&self, order: &OrderRequest) -> Option<OrderRequest> {
        let repeats = |earlier: &&OrderRequest| {
            let same_id = OrderRequest {
                client_order_id: earlier.client_order_id.clone(),
                ..order.clone()
            };
            same_id == **earlier
        };
        self.unresolved_limit_closes().iter().find(repeats).cloned()
    }

    /// The orders in one state, or in every state for `ALL`, as OANDA sends them.
    async fn list_raw_orders(
        &self,
        params: &OrderQueryParams,
        state: &str,
    ) -> GatewayResult<Vec<serde_json::Value>> {
        self.check_circuit_breaker().await?;

        // Oanda lists 50 unless asked for more.
        let count = params.limit.unwrap_or(50).min(MAX_LISTED);
        let mut url = self.account_url(&format!("/orders?state={state}&count={count}"));
        if let Some(ref symbol) = params.symbol {
            url = format!("{url}&instrument={symbol}");
        }

        let result: GatewayResult<OandaOrdersResponse> = self.get_json(&url).await;

        if let Err(ref error) = result {
            self.record_if_outage(error).await;
        }

        Ok(result?.orders)
    }

    /// List the orders in one state, or in every state for `ALL`.
    ///
    /// One the gateway cannot read must not hide the rest, so it is left out. Asked for
    /// by its client order id it is an error: an empty list would read as "never placed".
    async fn list_orders(
        &self,
        params: &OrderQueryParams,
        state: &str,
    ) -> GatewayResult<Vec<Order>> {
        if params.oco_group_id.is_some() {
            return Err(GatewayError::InvalidRequest {
                message: "Oanda orders have no OCO group to filter by".to_string(),
                field: Some("oco_group_id".to_string()),
            });
        }

        let mut orders = Vec::new();
        let mut attached_exits = Vec::new();
        for raw in self.list_raw_orders(params, state).await? {
            let read = Self::parse_raw_order(&raw).and_then(|sent| {
                let attached = sent.units.is_none().then(|| sent.clone());
                Ok((Self::translate_oanda_order(sent)?, attached))
            });
            match read {
                Ok((order, attached)) => {
                    orders.push(order);
                    attached_exits.extend(attached);
                }
                Err(error) => {
                    let order_id = raw["id"].as_str();
                    let client_order_id = raw["clientExtensions"]["id"].as_str();
                    if client_order_id.is_some()
                        && client_order_id == params.client_order_id.as_deref()
                    {
                        return Err(GatewayError::ProviderError {
                            message: format!("Cannot read the order asked for: {error}"),
                            provider: Some("oanda".to_string()),
                            source: None,
                        });
                    }
                    if state == "PENDING" && is_limit_close_id(client_order_id) {
                        error!(
                            order_id,
                            %error,
                            "Failed to read a live limit close, skipping. The gateway will not \
                             cancel it when its position closes — cancel it at the broker then"
                        );
                    } else {
                        warn!(order_id, %error, "Failed to read order, skipping");
                    }
                }
            }
        }

        if params.side.is_some() {
            // The filter would drop or keep an exit by a side that is only a guess.
            self.describe_attached_exits(&mut orders, &attached_exits)
                .await?;
        } else {
            self.try_describe_attached_exits(&mut orders, &attached_exits)
                .await;
        }
        Ok(orders)
    }

    /// As [`Self::describe_attached_exits`], where the orders are worth having without it.
    ///
    /// A reconnect reads orders this way, so a trade that cannot be read must neither
    /// hold them up nor count toward stopping all trading.
    async fn try_describe_attached_exits(&self, orders: &mut [Order], exits: &[OandaOrder]) {
        let describe = without_counting_failures(self.describe_attached_exits(orders, exits));
        let error = match tokio::time::timeout(ATTACHED_EXIT_TIMEOUT, describe).await {
            Ok(Ok(())) => return,
            Ok(Err(error)) => error.to_string(),
            Err(elapsed) => elapsed.to_string(),
        };
        warn!(%error, "Exits are missing the symbol, side and quantity they close");
    }

    /// Give the `orders` that are `exits` attached to a trade its symbol and quantity,
    /// and the side that closes it.
    ///
    /// Oanda names only the trade on these. An error means that at least one exit was
    /// left as it was; the others are still filled in.
    async fn describe_attached_exits(
        &self,
        orders: &mut [Order],
        exits: &[OandaOrder],
    ) -> GatewayResult<()> {
        let mut seen = HashSet::new();
        let trade_ids: Vec<&str> = exits
            .iter()
            .filter_map(|exit| exit.trade_id.as_deref())
            .filter(|id| seen.insert(*id))
            .collect();
        let trades = if trade_ids.is_empty() {
            Vec::new()
        } else {
            let ids = trade_ids.join(",");
            let url = self.account_url(&format!("/trades?ids={ids}&state=ALL&count={MAX_LISTED}"));
            let result: GatewayResult<OandaTradesResponse> = self.get_json(&url).await;
            if let Err(ref error) = result {
                self.record_if_outage(error).await;
            }
            result?.trades
        };

        let mut result = Ok(());
        for exit in exits {
            let trade = trades
                .iter()
                .find(|t| Some(&t.id) == exit.trade_id.as_ref());
            let closes = trade.and_then(|trade| Some((trade, Self::closed_by_exit(trade)?)));
            let Some((trade, (side, quantity))) = closes else {
                result = Err(GatewayError::ProviderError {
                    message: format!("Oanda did not say what order {} closes", exit.id),
                    provider: Some("oanda".to_string()),
                    source: None,
                });
                continue;
            };
            for order in orders.iter_mut().filter(|order| order.id == exit.id) {
                order.symbol.clone_from(&trade.instrument);
                order.side = side;
                order.quantity = quantity;
                if order.status != OrderStatus::Filled {
                    order.remaining_quantity = quantity;
                }
            }
        }
        result
    }

    /// The side and quantity of an exit that closes `trade`.
    fn closed_by_exit(trade: &OandaTrade) -> Option<(Side, Decimal)> {
        let (_, left) = Self::from_oanda_units(&trade.current_units).ok()?;
        // A closed trade has no units left, only those it began with.
        let units = trade
            .initial_units
            .as_ref()
            .filter(|_| left.is_zero())
            .unwrap_or(&trade.current_units);
        let (side, quantity) = Self::from_oanda_units(units).ok()?;
        let closing = match side {
            Side::Buy => Side::Sell,
            Side::Sell => Side::Buy,
        };
        Some((closing, quantity))
    }

    /// Look up a limit close by its client order id, in every state.
    ///
    /// Only that order is read: the listing can hold others that the gateway
    /// cannot read, and one of those must not hide it.
    async fn find_limit_close(&self, order: &OrderRequest) -> GatewayResult<Option<Order>> {
        let url = self.account_url(&format!(
            "/orders?state=ALL&instrument={}&count={MAX_LISTED}",
            order.symbol
        ));
        let listed: GatewayResult<OandaOrdersResponse> = self.get_json(&url).await;
        if let Err(error) = &listed {
            self.record_if_outage(error).await;
        }

        listed
            .map_err(|e| Self::name_order(e, order))?
            .orders
            .into_iter()
            .find(|placed| {
                placed["clientExtensions"]["id"].as_str() == order.client_order_id.as_deref()
            })
            .map(|placed| Self::translate_raw_order(&placed))
            .transpose()
            .map_err(|e| Self::name_order(e, order))
    }

    fn handle_for(order: Order) -> OrderHandle {
        OrderHandle {
            id: order.id,
            client_order_id: order.client_order_id,
            correlation_id: None,
            status: order.status,
        }
    }

    /// Add the client order id, which the caller has never seen, to an error
    /// that leaves the order's outcome unknown.
    fn name_order(mut error: GatewayError, order: &OrderRequest) -> GatewayError {
        if let GatewayError::ProviderError { message, .. }
        | GatewayError::ProviderUnavailable { message }
        | GatewayError::Internal { message, .. } = &mut error
            && let Some(id) = &order.client_order_id
        {
            message.push_str(&format!(" (client_order_id {id})"));
        }
        error
    }

    /// Map HTTP status + response body to `GatewayError`.
    fn map_http_error(status: reqwest::StatusCode, body: &serde_json::Value) -> GatewayError {
        let message = body
            .get("errorMessage")
            .or_else(|| body.get("message"))
            .and_then(|v| v.as_str())
            .unwrap_or("Unknown error")
            .to_string();

        match status.as_u16() {
            429 => GatewayError::RateLimited {
                retry_after_seconds: None,
                reset_at: None,
            },

            503 => GatewayError::ProviderUnavailable { message },

            500 | 502 | 504 => GatewayError::ProviderError {
                message,
                provider: Some("oanda".to_string()),
                source: None,
            },

            400 => GatewayError::InvalidRequest {
                message,
                field: None,
            },

            401 | 403 => GatewayError::Unauthorized {
                reason: message,
                code: "AUTH_FAILED".to_string(),
            },

            404 => GatewayError::ProviderError {
                message: format!("Upstream returned 404: {message}"),
                provider: Some("oanda".to_string()),
                source: None,
            },

            422 => {
                let raw_reason = body
                    .get("rejectReason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                GatewayError::OrderRejected {
                    reason: message,
                    reject_code: Some(map_oanda_reject_code(raw_reason).to_string()),
                    details: Some(body.clone()),
                }
            }

            _ => GatewayError::ProviderError {
                message: format!("HTTP {}: {message}", status.as_u16()),
                provider: Some("oanda".to_string()),
                source: None,
            },
        }
    }

    /// Send a GET request and handle errors.
    async fn get_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> GatewayResult<T> {
        let downstream_start = Instant::now();

        let response = self
            .client
            .get(url)
            .header("Authorization", self.auth_header())
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| GatewayError::ProviderError {
                message: format!("Request failed: {e}"),
                provider: Some("oanda".to_string()),
                source: None,
            })?;

        let downstream_time = downstream_start.elapsed();
        debug!(
            downstream_ms = downstream_time.as_secs_f64() * 1000.0,
            url, "Oanda GET completed"
        );

        let status = response.status();
        if !status.is_success() {
            let body = response
                .json::<serde_json::Value>()
                .await
                .unwrap_or_else(|_| serde_json::json!({"errorMessage": "Unknown error"}));
            return Err(Self::map_http_error(status, &body));
        }

        response
            .json::<T>()
            .await
            .map_err(|e| GatewayError::internal(format!("Failed to parse Oanda response: {e}")))
    }

    /// Convert `BarParams` timeframe to Oanda granularity string.
    fn to_oanda_granularity(params: &BarParams) -> &'static str {
        match params.timeframe {
            Timeframe::OneMinute => "M1",
            Timeframe::TwoMinutes => "M2",
            Timeframe::FiveMinutes => "M5",
            Timeframe::TenMinutes => "M10",
            Timeframe::FifteenMinutes => "M15",
            Timeframe::ThirtyMinutes => "M30",
            Timeframe::OneHour => "H1",
            Timeframe::TwoHours => "H2",
            Timeframe::FourHours => "H4",
            Timeframe::TwelveHours => "H12",
            Timeframe::OneDay => "D",
            Timeframe::OneWeek => "W",
        }
    }
}

/// Parse a wire price string into a `Decimal`, `None` on absence or garbage.
fn parse_price(price: Option<&str>) -> Option<Decimal> {
    price.and_then(|p| Decimal::from_str(p).ok())
}

/// Whether a client order id marks its order as a limit close.
fn is_limit_close_id(client_order_id: Option<&str>) -> bool {
    client_order_id.is_some_and(limit_close::is_marker)
}

/// Map an Oanda reject reason string to a canonical reject code.
///
/// Known Oanda reasons are mapped to `reject_codes::*` constants.
/// Unknown reasons pass through as-is.
fn map_oanda_reject_code(reason: &str) -> &str {
    match reason {
        "INSUFFICIENT_MARGIN" | "INSUFFICIENT_FUNDS" | "INSUFFICIENT_LIQUIDITY" => {
            reject_codes::INSUFFICIENT_FUNDS
        }
        "MARKET_HALTED" | "INSTRUMENT_NOT_TRADEABLE" => reject_codes::MARKET_CLOSED,
        other => {
            if other.is_empty() {
                "ORDER_REJECTED"
            } else {
                other
            }
        }
    }
}

#[async_trait]
impl TradingAdapter for OandaAdapter {
    fn capabilities(&self) -> &dyn ProviderCapabilities {
        &self.capabilities
    }

    fn platform(&self) -> TradingPlatform {
        self.platform
    }

    fn provider_name(&self) -> &'static str {
        "oanda"
    }

    fn supports_limit_close(&self) -> bool {
        true
    }

    fn provider_event_sender(
        &self,
    ) -> Option<Arc<RwLock<Option<mpsc::UnboundedSender<ProviderEvent>>>>> {
        Some(Arc::clone(&self.provider_event_tx))
    }

    #[instrument(skip(self), name = "oanda_get_account")]
    async fn get_account(&self) -> GatewayResult<Account> {
        self.check_circuit_breaker().await?;

        let url = self.account_url("/summary");
        let result: GatewayResult<OandaAccountResponse> = self.get_json(&url).await;

        if let Err(ref error) = result {
            self.record_if_outage(error).await;
        }

        let resp = result?;
        let acct = resp.account;

        Ok(Account {
            balance: Decimal::from_str(&acct.balance).unwrap_or_default(),
            equity: Decimal::from_str(&acct.nav).unwrap_or_default(),
            margin_used: Decimal::from_str(&acct.margin_used).unwrap_or_default(),
            margin_available: Decimal::from_str(&acct.margin_available).unwrap_or_default(),
            unrealized_pnl: Decimal::from_str(&acct.unrealized_pl).unwrap_or_default(),
            currency: acct.currency,
        })
    }

    #[instrument(skip(self, request), name = "oanda_submit_order")]
    async fn submit_order(
        &self,
        request: &tektii_gateway_core::models::OrderRequest,
    ) -> GatewayResult<OrderHandle> {
        if request.oco_group_id.is_some() {
            return Err(GatewayError::InvalidRequest {
                message: "OCO groups are not supported on OANDA: the orders would not be linked"
                    .to_string(),
                field: Some("oco_group_id".to_string()),
            });
        }
        self.check_circuit_breaker().await?;

        // A reduce-only market order naming a trade is a close of that trade,
        // so it goes to the trade's own close endpoint. Every other shape
        // relies on `positionFill` below: Oanda closes a trade at market, so a
        // resting leg has no trade-scoped endpoint to go to.
        if request.reduce_only
            && request.order_type == tektii_gateway_core::models::OrderType::Market
            && let Some(position_id) = request.position_id.as_deref()
            && let PositionTarget::Trade(trade_id) = Self::parse_position_id(position_id)
        {
            return self.reduce_trade(&trade_id, request).await;
        }

        let oanda_type = Self::to_oanda_order_type(request.order_type)?;
        let oanda_units = Self::to_oanda_units(request.side, request.quantity);

        // Market orders must use FOK for Oanda
        let tif = if request.order_type == tektii_gateway_core::models::OrderType::Market {
            "FOK"
        } else {
            Self::to_oanda_tif(request.time_in_force)
        };

        let price = request
            .limit_price
            .or(request.stop_price)
            .map(|d| d.to_string());

        let leg_client_extensions =
            |leg| Self::leg_client_extensions(request.client_order_id.as_deref(), leg);

        let stop_loss_on_fill = request.stop_loss.map(|sl| OandaStopLossOnFill {
            price: Some(sl.to_string()),
            time_in_force: "GTC".to_string(),
            client_extensions: leg_client_extensions(ExitLegType::StopLoss),
        });

        let take_profit_on_fill = request.take_profit.map(|tp| OandaTakeProfitOnFill {
            price: tp.to_string(),
            time_in_force: "GTC".to_string(),
            client_extensions: leg_client_extensions(ExitLegType::TakeProfit),
        });

        let client_extensions = request
            .client_order_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(|id| OandaClientExtensions {
                id: Some(id.to_string()),
                // Oanda does not say which position an order closes, so a limit
                // close carries it.
                tag: request
                    .position_id
                    .clone()
                    .filter(|_| limit_close::is_marker(id)),
                comment: None,
            });

        let position_fill = request
            .reduce_only
            .then(|| REDUCE_ONLY_POSITION_FILL.to_string());

        let oanda_request = OandaOrderRequestWrapper {
            order: OandaOrderRequest {
                order_type: oanda_type.to_string(),
                instrument: request.symbol.clone(),
                units: oanda_units,
                time_in_force: tif.to_string(),
                position_fill,
                price,
                stop_loss_on_fill,
                take_profit_on_fill,
                trailing_stop_loss_on_fill: None,
                client_extensions,
            },
        };

        let url = self.account_url("/orders");
        let downstream_start = Instant::now();

        let response = self
            .client
            .post(&url)
            .header("Authorization", self.auth_header())
            .header("Content-Type", "application/json")
            .json(&oanda_request)
            .send()
            .await
            .map_err(|e| GatewayError::ProviderError {
                message: format!("Request failed: {e}"),
                provider: Some("oanda".to_string()),
                source: None,
            })?;

        let downstream_time = downstream_start.elapsed();
        debug!(
            downstream_ms = downstream_time.as_secs_f64() * 1000.0,
            "Oanda POST /orders completed"
        );

        let status = response.status();
        if !status.is_success() {
            let body = response
                .json::<serde_json::Value>()
                .await
                .unwrap_or_else(|_| serde_json::json!({"errorMessage": "Unknown error"}));

            let error = Self::map_http_error(status, &body);
            self.record_if_outage(&error).await;
            return Err(error);
        }

        let resp: OandaCreateOrderResponse = response
            .json()
            .await
            .map_err(|e| GatewayError::internal(format!("Failed to parse order response: {e}")))?;

        if let Some(ref reject) = resp.order_reject_transaction {
            let reason = reject
                .reject_reason
                .as_deref()
                .unwrap_or("Unknown rejection reason");
            return Err(GatewayError::OrderRejected {
                reason: reason.to_string(),
                reject_code: Some(map_oanda_reject_code(reason).to_string()),
                details: None,
            });
        }

        let (order_id, order_status) = if let Some(ref fill) = resp.order_fill_transaction {
            // Market order filled immediately. Publish the fill onto the
            // provider's event stream — the same path candles/quotes take to
            // clients — stamped with the caller's client_order_id so a
            // strategy can match it to the order it placed. The transaction
            // stream delivers the same fill; the dedupe claim inside
            // emit_rest_fill keeps it exactly-once regardless of which path
            // observes it first.
            //
            // The fill transaction's `units` carries the actually-filled
            // quantity (signed; negative = sell). A partially filled IOC
            // arrives as this fill plus a cancel transaction for the dead
            // remainder — publish the partial fill, then the terminal cancel,
            // mirroring the wire. Missing/unparseable units fall back to the
            // requested quantity (a full fill).
            let filled_quantity = fill
                .units
                .as_deref()
                .and_then(|u| Decimal::from_str(u).ok())
                .map_or(request.quantity, |u| u.abs().min(request.quantity));
            // Handle id = the fill's `orderID` (the create transaction id),
            // matching the id `emit_rest_fill` publishes, so the handle and
            // the strategy-visible fill event always agree. Fall back to the
            // fill transaction id only if the wire omits `orderID`.
            let order_id = fill.order_id.clone().unwrap_or_else(|| fill.id.clone());
            let is_partial = filled_quantity < request.quantity;
            let cancel = resp.order_cancel_transaction.as_ref();

            // One path owns the whole order outcome: the fill and any
            // accompanying cancel transaction are claimed atomically, so the
            // pair can never split between the REST and stream publishers and
            // deliver a contradictory fill/cancel combination. On a full fill
            // the cancel is claimed but not emitted -- the fill wins, and the
            // claim suppresses the stream's copy of the cancel too. Claimed
            // only while a strategy channel is connected, so a dead channel
            // never claims an event away from the stream.
            let claimed = self.provider_event_tx.read().await.is_some()
                && match cancel {
                    Some(cancel) => PUBLISHED_TRANSACTIONS.try_claim_all(&[&fill.id, &cancel.id]),
                    None => PUBLISHED_TRANSACTIONS.try_claim(&fill.id),
                };
            if claimed {
                self.emit_rest_fill(request, fill, filled_quantity).await;
                if is_partial && cancel.is_some() {
                    self.emit_rest_cancel(
                        request,
                        &order_id,
                        filled_quantity,
                        parse_price(fill.price.as_deref()),
                    )
                    .await;
                }
                self.emit_rest_fill_account_snapshot(fill).await;
            } else {
                debug!(
                    transaction_id = %fill.id,
                    "fill already published from the transaction stream (or no \
                     strategy channel); REST copy suppressed"
                );
            }
            let status = if is_partial {
                tektii_gateway_core::models::OrderStatus::PartiallyFilled
            } else {
                tektii_gateway_core::models::OrderStatus::Filled
            };
            (order_id, status)
        } else if let Some(ref cancel) = resp.order_cancel_transaction {
            // Order created and synchronously cancelled in the same request
            // (e.g. an IOC limit that missed). The REST response is the
            // synchronous cancel signal; the transaction stream's copy of the
            // ORDER_CANCEL is deduped by transaction id.
            let order_id = resp
                .order_create_transaction
                .as_ref()
                .map_or_else(|| cancel.id.clone(), |create| create.id.clone());
            let claimed = self.provider_event_tx.read().await.is_some()
                && PUBLISHED_TRANSACTIONS.try_claim(&cancel.id);
            if claimed {
                self.emit_rest_cancel(request, &order_id, Decimal::ZERO, None)
                    .await;
            } else {
                debug!(
                    transaction_id = %cancel.id,
                    "cancel already published from the transaction stream (or no \
                     strategy channel); REST copy suppressed"
                );
            }
            (
                order_id,
                tektii_gateway_core::models::OrderStatus::Cancelled,
            )
        } else if let Some(ref create) = resp.order_create_transaction {
            (
                create.id.clone(),
                tektii_gateway_core::models::OrderStatus::Open,
            )
        } else {
            return Err(GatewayError::internal(
                "Oanda order response contained no create, fill, or cancel transaction".to_string(),
            ));
        };

        Ok(OrderHandle {
            id: order_id,
            client_order_id: request.client_order_id.clone(),
            correlation_id: None,
            status: order_status,
        })
    }

    #[instrument(skip(self), name = "oanda_get_order")]
    async fn get_order(&self, order_id: &str) -> GatewayResult<Order> {
        self.check_circuit_breaker().await?;

        let raw = self.get_raw_order(order_id).await?;
        let sent = Self::parse_raw_order(&raw)?;
        let attached = sent.units.is_none().then(|| sent.clone());
        let mut order = Self::translate_oanda_order(sent)?;
        if raw["replacedByOrderID"].is_string() {
            self.state_manager.mark_replaced(&order.id);
        }
        if order.status == OrderStatus::Filled
            && let Some(transaction_id) = raw["fillingTransactionID"].as_str()
        {
            self.add_fill(&mut order, transaction_id).await;
        }
        // A fill has already said what the exit closed.
        if let Some(exit) = attached
            && order.filled_quantity.is_zero()
        {
            self.try_describe_attached_exits(slice::from_mut(&mut order), &[exit])
                .await;
        }
        Ok(order)
    }

    #[instrument(skip(self, params), name = "oanda_get_orders")]
    async fn get_orders(&self, params: &OrderQueryParams) -> GatewayResult<Vec<Order>> {
        let mut orders = if params.can_match_open() {
            self.list_orders(params, "PENDING").await?
        } else {
            Vec::new()
        };
        if params.can_match_ended() {
            orders = join_order_lists(orders, self.list_orders(params, "ALL").await?);
        }
        Ok(orders)
    }

    #[instrument(skip(self, params), name = "oanda_get_order_history")]
    async fn get_order_history(&self, params: &OrderQueryParams) -> GatewayResult<Vec<Order>> {
        self.list_orders(params, "ALL").await
    }

    #[instrument(skip(self, request), name = "oanda_modify_order")]
    async fn modify_order(
        &self,
        order_id: &str,
        request: &ModifyOrderRequest,
    ) -> GatewayResult<ModifyOrderResult> {
        request.refuse_trailing_distance("OANDA")?;
        self.check_circuit_breaker().await?;

        // Oanda modify is a full replacement via PUT.
        let raw = self.get_raw_order(order_id).await?;
        // The replacements below would drop the guarantee.
        if raw["type"] == "GUARANTEED_STOP_LOSS" || raw["guaranteed"] == true {
            return Err(GatewayError::unsupported(
                "modify_order for a guaranteed stop",
                "oanda",
            ));
        }
        if raw["type"] == "STOP_LOSS" || raw["type"] == "TAKE_PROFIT" {
            let replacement = Self::moved_exit(&raw, request)?;
            return self.replace_order(order_id, &raw, &replacement).await;
        }
        let current = Self::translate_raw_order(&raw)?;

        let oanda_type = Self::to_oanda_order_type(current.order_type)?;

        let quantity = request.quantity.unwrap_or(current.quantity);
        let side = current.side;
        let oanda_units = Self::to_oanda_units(side, quantity);

        // ModifyOrderRequest doesn't include time_in_force; preserve the current order's TIF
        let tif = Self::to_oanda_tif(current.time_in_force);

        // A PUT replaces rather than patches, so reduce-only intent the caller
        // never restates would be dropped on the floor.
        let position_fill = current
            .reduce_only
            .unwrap_or(false)
            .then(|| REDUCE_ONLY_POSITION_FILL.to_string());

        let price = request
            .limit_price
            .or(request.stop_price)
            .or(current.limit_price)
            .or(current.stop_price)
            .map(|d| d.to_string());

        let mut replacement = serde_json::json!(OandaOrderRequest {
            order_type: oanda_type.to_string(),
            instrument: current.symbol.clone(),
            units: oanda_units,
            time_in_force: tif.to_string(),
            position_fill,
            price,
            stop_loss_on_fill: None,
            take_profit_on_fill: None,
            trailing_stop_loss_on_fill: None,
            client_extensions: None,
        });

        // Copied as OANDA sent them, so that settings the gateway does not model
        // survive too.
        for field in FIELDS_KEPT_ON_REPLACE {
            if !raw[field].is_null() {
                replacement[field] = raw[field].clone();
            }
        }

        // Oanda puts the change on a new order, so a limit close needs a new
        // marker to stay recognisable as one.
        if is_limit_close_id(current.client_order_id.as_deref()) {
            replacement["clientExtensions"] = raw["clientExtensions"].clone();
            replacement["clientExtensions"]["id"] = limit_close::new_client_order_id().into();
        }

        // A guaranteed stop is moved, not joined by a second stop: that would leave
        // it at its old price, and some accounts refuse the pair.
        let only_stop_is_guaranteed = replacement["stopLossOnFill"].is_null()
            && !replacement["guaranteedStopLossOnFill"].is_null();
        let stop_loss_field = if only_stop_is_guaranteed {
            "guaranteedStopLossOnFill"
        } else {
            "stopLossOnFill"
        };

        for (field, price, leg) in [
            (stop_loss_field, request.stop_loss, ExitLegType::StopLoss),
            (
                "takeProfitOnFill",
                request.take_profit,
                ExitLegType::TakeProfit,
            ),
        ] {
            let Some(price) = price else { continue };
            if replacement[field].is_null() {
                replacement[field] = serde_json::json!({"timeInForce": "GTC"});
                if let Some(extensions) =
                    Self::leg_client_extensions(current.client_order_id.as_deref(), leg)
                {
                    replacement[field]["clientExtensions"] = serde_json::json!(extensions);
                }
            }
            // OANDA refuses an exit that has both.
            if let Some(exit) = replacement[field].as_object_mut() {
                exit.remove("distance");
            }
            replacement[field]["price"] = price.to_string().into();
        }

        self.replace_order(order_id, &raw, &replacement).await
    }

    /// A listed order that cannot be read is not sent a cancel and counts as failed.
    ///
    /// Only the first 50 open orders are listed. Any beyond those stay live, and the
    /// result does not count them.
    #[instrument(skip(self), name = "oanda_cancel_all_orders")]
    async fn cancel_all_orders(&self, symbol: Option<&str>) -> GatewayResult<CancelAllResult> {
        let params = OrderQueryParams {
            symbol: symbol.map(String::from),
            ..OrderQueryParams::default()
        };

        let mut cancelled_count = 0;
        let mut failed_count = 0;
        let mut failed_order_ids = Vec::new();
        for raw in self.list_raw_orders(&params, "PENDING").await? {
            let cancelled = match Self::translate_raw_order(&raw) {
                Ok(order) => self.cancel_order(&order.id).await.map(|_| ()),
                Err(error) => Err(error),
            };
            if let Err(error) = cancelled {
                warn!(order_id = raw["id"].as_str(), %error, "Failed to cancel order");
                failed_count += 1;
                failed_order_ids.extend(raw["id"].as_str().map(String::from));
            } else {
                cancelled_count += 1;
            }
        }

        Ok(CancelAllResult {
            cancelled_count,
            failed_count,
            failed_order_ids: (!failed_order_ids.is_empty()).then_some(failed_order_ids),
        })
    }

    #[instrument(skip(self), name = "oanda_cancel_order")]
    async fn cancel_order(&self, order_id: &str) -> GatewayResult<CancelOrderResult> {
        self.check_circuit_breaker().await?;

        let url = self.account_url(&format!("/orders/{order_id}/cancel"));
        let downstream_start = Instant::now();

        let response = self
            .client
            .put(&url)
            .header("Authorization", self.auth_header())
            .header("Content-Type", "application/json")
            .send()
            .await
            .map_err(|e| GatewayError::ProviderError {
                message: format!("Request failed: {e}"),
                provider: Some("oanda".to_string()),
                source: None,
            })?;

        let downstream_time = downstream_start.elapsed();
        debug!(
            downstream_ms = downstream_time.as_secs_f64() * 1000.0,
            "Oanda PUT /orders/{}/cancel completed", order_id
        );

        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(GatewayError::OrderNotFound {
                id: order_id.to_string(),
            });
        }
        if !status.is_success() {
            let body = response
                .json::<serde_json::Value>()
                .await
                .unwrap_or_else(|_| serde_json::json!({"errorMessage": "Unknown error"}));
            let error = Self::map_http_error(status, &body);
            self.record_if_outage(&error).await;
            return Err(error);
        }

        let order = Order {
            id: order_id.to_string(),
            client_order_id: None,
            symbol: String::new(),
            side: Side::Buy,
            order_type: tektii_gateway_core::models::OrderType::Market,
            time_in_force: tektii_gateway_core::models::TimeInForce::Gtc,
            quantity: Decimal::ZERO,
            filled_quantity: Decimal::ZERO,
            remaining_quantity: Decimal::ZERO,
            limit_price: None,
            stop_price: None,
            average_fill_price: None,
            status: tektii_gateway_core::models::OrderStatus::Cancelled,
            stop_loss: None,
            take_profit: None,
            trailing_distance: None,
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
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };

        Ok(CancelOrderResult {
            success: true,
            order,
        })
    }

    #[instrument(skip(self, params), name = "oanda_get_trades")]
    async fn get_trades(&self, params: &TradeQueryParams) -> GatewayResult<Vec<Trade>> {
        if params.order_id.is_some() {
            return Err(GatewayError::InvalidRequest {
                message: "Oanda does not report which order a trade came from".to_string(),
                field: Some("order_id".to_string()),
            });
        }
        self.check_circuit_breaker().await?;

        let mut url = self.account_url(&format!("/trades?count={MAX_LISTED}"));

        if let Some(ref symbol) = params.symbol {
            url = format!("{url}&instrument={symbol}");
        }

        let result: GatewayResult<OandaTradesResponse> = self.get_json(&url).await;

        if let Err(ref error) = result {
            self.record_if_outage(error).await;
        }

        let resp = result?;
        resp.trades
            .iter()
            .map(Self::translate_oanda_trade)
            .collect()
    }

    #[instrument(skip(self), name = "oanda_get_positions")]
    async fn get_positions(&self, symbol: Option<&str>) -> GatewayResult<Vec<Position>> {
        self.check_circuit_breaker().await?;

        if let Some(sym) = symbol {
            let pos = self.get_position(sym).await?;
            return Ok(vec![pos]);
        }

        let url = self.account_url("/openPositions");
        let result: GatewayResult<OandaPositionsResponse> = self.get_json(&url).await;

        if let Err(ref error) = result {
            self.record_if_outage(error).await;
        }

        let resp = result?;
        Ok(resp
            .positions
            .iter()
            .flat_map(Self::translate_oanda_position)
            .collect())
    }

    #[instrument(skip(self), name = "oanda_get_position")]
    async fn get_position(&self, position_id: &str) -> GatewayResult<Position> {
        self.check_circuit_breaker().await?;

        let (oanda_instrument, requested_side) = match Self::parse_position_id(position_id) {
            PositionTarget::Trade(trade_id) => {
                let trade = self.fetch_trade(&trade_id).await?;
                return Self::translate_oanda_trade_to_position(&trade);
            }
            PositionTarget::Side(instrument, side) => (instrument, side),
        };

        let url = self.account_url(&format!("/positions/{oanda_instrument}"));
        let result: GatewayResult<OandaPositionResponse> = self.get_json(&url).await;

        if let Err(ref error) = result {
            self.record_if_outage(error).await;
            if matches!(error, GatewayError::ProviderError { message, .. } if message.contains("404"))
            {
                return Err(GatewayError::PositionNotFound {
                    id: position_id.to_string(),
                });
            }
        }

        let resp = result?;
        let positions = Self::translate_oanda_position(&resp.position);

        if let Some(side) = requested_side {
            positions
                .into_iter()
                .find(|p| p.side == side)
                .ok_or_else(|| GatewayError::PositionNotFound {
                    id: position_id.to_string(),
                })
        } else {
            // Return first position (long preferred)
            positions
                .into_iter()
                .next()
                .ok_or_else(|| GatewayError::PositionNotFound {
                    id: position_id.to_string(),
                })
        }
    }

    #[instrument(skip(self, request), name = "oanda_close_position")]
    async fn close_position(
        &self,
        position_id: &str,
        request: &ClosePositionRequest,
    ) -> GatewayResult<OrderHandle> {
        if let Some(limit_price) = request.close_limit_price("oanda")? {
            return self
                .close_at_limit(position_id, request.quantity, limit_price)
                .await;
        }
        self.check_circuit_breaker().await?;

        let (oanda_instrument, requested_side) = match Self::parse_position_id(position_id) {
            PositionTarget::Trade(trade_id) => {
                let units = request
                    .quantity
                    .map_or_else(|| ALL_UNITS.to_string(), |q| q.to_string());
                return self.close_trade(&trade_id, units).await;
            }
            PositionTarget::Side(instrument, side) => (instrument, side),
        };
        let side = requested_side.unwrap_or(PositionSide::Long);

        let close_amount = request
            .quantity
            .map_or_else(|| ALL_UNITS.to_string(), |q| q.to_string());

        let close_request = match side {
            PositionSide::Long => OandaClosePositionRequest {
                long_units: Some(close_amount),
                short_units: None,
            },
            PositionSide::Short => OandaClosePositionRequest {
                long_units: None,
                short_units: Some(close_amount),
            },
        };

        // Oanda returns `longOrderFillTransaction` or `shortOrderFillTransaction`
        let fill_key = match side {
            PositionSide::Long => "longOrderFillTransaction",
            PositionSide::Short => "shortOrderFillTransaction",
        };

        let url = self.account_url(&format!("/positions/{oanda_instrument}/close"));
        self.put_close(&url, &close_request, position_id, fill_key)
            .await
    }

    #[instrument(skip(self), name = "oanda_get_quote")]
    async fn get_quote(&self, symbol: &str) -> GatewayResult<Quote> {
        self.check_circuit_breaker().await?;

        let url = self.account_url(&format!("/pricing?instruments={symbol}"));

        let result: GatewayResult<OandaPricingResponse> = self.get_json(&url).await;

        if let Err(ref error) = result {
            self.record_if_outage(error).await;
        }

        let resp = result?;
        let price = resp
            .prices
            .into_iter()
            .next()
            .ok_or_else(|| GatewayError::SymbolNotFound {
                symbol: symbol.to_string(),
            })?;

        let bid = price
            .bids
            .first()
            .and_then(|b| Decimal::from_str(&b.price).ok())
            .unwrap_or_default();

        let ask = price
            .asks
            .first()
            .and_then(|a| Decimal::from_str(&a.price).ok())
            .unwrap_or_default();

        // Mid price as "last" since Oanda doesn't provide a separate last trade price
        let mid = (bid + ask) / Decimal::from(2);

        let bid_size = price.bids.first().map(|b| Decimal::from(b.liquidity));
        let ask_size = price.asks.first().map(|a| Decimal::from(a.liquidity));

        let timestamp = chrono::DateTime::parse_from_rfc3339(&price.time)
            .map_or_else(|_| chrono::Utc::now(), |dt| dt.with_timezone(&chrono::Utc));

        Ok(Quote {
            symbol: price.instrument,
            provider: "oanda".to_string(),
            bid,
            bid_size,
            ask,
            ask_size,
            last: mid,
            volume: None, // Oanda doesn't provide volume in pricing
            timestamp,
        })
    }

    #[instrument(skip(self, params), name = "oanda_get_bars")]
    async fn get_bars(&self, symbol: &str, params: &BarParams) -> GatewayResult<Vec<Bar>> {
        self.check_circuit_breaker().await?;

        let granularity = Self::to_oanda_granularity(params);

        let mut url = self.instrument_url(symbol, "/candles");
        url = format!("{url}?granularity={granularity}");

        if let Some(limit) = params.limit {
            url = format!("{url}&count={limit}");
        }

        if let Some(start) = params.start {
            url = format!("{url}&from={}", start.to_rfc3339());
        }

        if let Some(end) = params.end {
            url = format!("{url}&to={}", end.to_rfc3339());
        }

        let result: GatewayResult<OandaCandlesResponse> = self.get_json(&url).await;

        if let Err(ref error) = result {
            self.record_if_outage(error).await;
        }

        let resp = result?;

        let bars = resp
            .candles
            .into_iter()
            .filter_map(|candle| {
                // Use mid prices (most common for forex)
                let mid = candle.mid?;

                let timestamp = chrono::DateTime::parse_from_rfc3339(&candle.time)
                    .map(|dt| dt.with_timezone(&chrono::Utc))
                    .ok()?;

                Some(Bar {
                    symbol: symbol.to_string(),
                    provider: "oanda".to_string(),
                    timeframe: params.timeframe,
                    open: Decimal::from_str(&mid.o).unwrap_or_default(),
                    high: Decimal::from_str(&mid.h).unwrap_or_default(),
                    low: Decimal::from_str(&mid.l).unwrap_or_default(),
                    close: Decimal::from_str(&mid.c).unwrap_or_default(),
                    volume: Decimal::from(candle.volume),
                    timestamp,
                })
            })
            .collect();

        Ok(bars)
    }

    async fn get_capabilities(&self) -> GatewayResult<Capabilities> {
        // Lazy-detect hedging mode from the account API on first call.
        let hedging = *self
            .hedging_mode
            .get_or_try_init(|| async {
                let url = self.account_url("/summary");
                let resp: OandaAccountResponse = self.get_json(&url).await?;
                debug!(
                    hedging_enabled = resp.account.hedging_enabled,
                    "Detected Oanda account position mode"
                );
                Ok::<bool, GatewayError>(resp.account.hedging_enabled)
            })
            .await
            .unwrap_or(&false);

        Ok(OandaCapabilities::new_with_hedging(hedging).capabilities())
    }

    #[instrument(skip(self), name = "oanda_get_connection_status")]
    async fn get_connection_status(&self) -> GatewayResult<ConnectionStatus> {
        // Use account summary as a health check
        let start = Instant::now();
        let result = self.get_account().await;
        let latency = start.elapsed();

        match result {
            Ok(_) => Ok(ConnectionStatus {
                connected: true,
                latency_ms: u32::try_from(latency.as_millis()).unwrap_or(u32::MAX),
                last_heartbeat: chrono::Utc::now(),
            }),
            Err(ref e) => {
                warn!(error = %e, "Oanda connection check failed");
                Ok(ConnectionStatus {
                    connected: false,
                    latency_ms: u32::try_from(latency.as_millis()).unwrap_or(u32::MAX),
                    last_heartbeat: chrono::Utc::now(),
                })
            }
        }
    }

    async fn circuit_breaker_status(&self) -> Option<CircuitBreakerSnapshot> {
        let guard = self.circuit_breaker.read().await;
        Some(CircuitBreakerSnapshot::from_adapter(&guard))
    }

    async fn reset_adapter_circuit_breaker(&self) -> GatewayResult<()> {
        let mut guard = self.circuit_breaker.write().await;
        guard.reset().map_err(|msg| GatewayError::ResetCooldown {
            message: msg.to_string(),
        })
    }
}

/// What a gateway position id points at.
///
/// A hedging Oanda account can hold several same-side trades on one instrument,
/// so the side-level form cannot always name what a caller means.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PositionTarget {
    /// One specific Oanda trade, by its trade id.
    Trade(String),
    /// An instrument, optionally narrowed to one side.
    Side(String, Option<PositionSide>),
}

impl OandaAdapter {
    /// Resolve what a position id points at.
    ///
    /// Oanda trade ids are decimal integers and instruments never are, so the
    /// two forms cannot collide:
    /// - `12345` -> that trade
    /// - `EUR_USD_LONG` -> `("EUR_USD", Some(Long))`
    /// - `EUR_USD` -> `("EUR_USD", None)`
    pub(crate) fn parse_position_id(position_id: &str) -> PositionTarget {
        if !position_id.is_empty() && position_id.bytes().all(|b| b.is_ascii_digit()) {
            return PositionTarget::Trade(position_id.to_string());
        }
        if let Some(base) = position_id.strip_suffix("_LONG") {
            return PositionTarget::Side(base.to_string(), Some(PositionSide::Long));
        }
        if let Some(base) = position_id.strip_suffix("_SHORT") {
            return PositionTarget::Side(base.to_string(), Some(PositionSide::Short));
        }

        PositionTarget::Side(position_id.to_string(), None)
    }

    /// Build the gateway position id a fill belongs to.
    ///
    /// A fill naming exactly one trade reports that trade's id — the handle a
    /// later reduction needs to target it rather than leaving Oanda to pick
    /// among an instrument's same-side trades. A reversal (closed and opened in
    /// one fill) names the trade it left open.
    ///
    /// A fill spanning several trades acted on the side as a whole, and one
    /// naming no trade carries no handle at all; both fall back to the
    /// `{instrument}_{LONG|SHORT}` shape `get_positions` mints and
    /// `parse_position_id` reads back. In that fallback a fill that only closed
    /// trades acted on the side opposite its own units — an exit leg sells to
    /// close a long — so it names the position it reduced.
    pub(crate) fn fill_position_id(
        instrument: &str,
        side: Side,
        trade_opened: Option<&OandaTradeRef>,
        trades_closed: &[OandaTradeRef],
        trade_reduced: Option<&OandaTradeRef>,
    ) -> Option<String> {
        // An opened trade wins outright: a reversal leaves it live while the
        // trades it closed are gone, so an unusable opened id falls through to
        // the side rather than naming a trade that no longer exists.
        let named_trade = match (trade_opened, trade_reduced, trades_closed) {
            (Some(opened), _, _) => Some(opened.trade_id.as_str()),
            (None, Some(reduced), _) => Some(reduced.trade_id.as_str()),
            (None, None, [closed]) => Some(closed.trade_id.as_str()),
            _ => None,
        }
        .filter(|id| !id.is_empty());

        if let Some(trade_id) = named_trade {
            return Some(trade_id.to_string());
        }

        if instrument.is_empty() {
            return None;
        }

        let reduced_a_trade =
            (!trades_closed.is_empty() || trade_reduced.is_some()) && trade_opened.is_none();
        let suffix = match (side, reduced_a_trade) {
            (Side::Buy, false) | (Side::Sell, true) => "LONG",
            (Side::Sell, false) | (Side::Buy, true) => "SHORT",
        };

        Some(format!("{instrument}_{suffix}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::OandaPositionSide;

    #[test]
    fn to_oanda_units_buy_positive() {
        assert_eq!(
            OandaAdapter::to_oanda_units(Side::Buy, Decimal::from(10000)),
            "10000"
        );
    }

    #[test]
    fn to_oanda_units_sell_negative() {
        assert_eq!(
            OandaAdapter::to_oanda_units(Side::Sell, Decimal::from(5000)),
            "-5000"
        );
    }

    #[test]
    fn from_oanda_units_positive_is_buy() {
        let (side, qty) = OandaAdapter::from_oanda_units("10000").unwrap();
        assert_eq!(side, Side::Buy);
        assert_eq!(qty, Decimal::from(10000));
    }

    #[test]
    fn from_oanda_units_negative_is_sell() {
        let (side, qty) = OandaAdapter::from_oanda_units("-5000").unwrap();
        assert_eq!(side, Side::Sell);
        assert_eq!(qty, Decimal::from(5000));
    }

    #[test]
    fn from_oanda_units_invalid_returns_error() {
        assert!(OandaAdapter::from_oanda_units("abc").is_err());
    }

    #[test]
    fn order_type_roundtrip() {
        assert_eq!(
            OandaAdapter::to_oanda_order_type(tektii_gateway_core::models::OrderType::Market)
                .unwrap(),
            "MARKET"
        );
        assert_eq!(
            OandaAdapter::to_oanda_order_type(tektii_gateway_core::models::OrderType::Limit)
                .unwrap(),
            "LIMIT"
        );
        assert_eq!(
            OandaAdapter::to_oanda_order_type(tektii_gateway_core::models::OrderType::Stop)
                .unwrap(),
            "STOP"
        );
        assert_eq!(
            OandaAdapter::to_oanda_order_type(tektii_gateway_core::models::OrderType::StopLimit)
                .unwrap(),
            "MARKET_IF_TOUCHED"
        );
    }

    #[test]
    fn trailing_stop_order_type_unsupported() {
        assert!(
            OandaAdapter::to_oanda_order_type(tektii_gateway_core::models::OrderType::TrailingStop)
                .is_err()
        );
    }

    #[test]
    fn from_oanda_order_type_mapping() {
        assert_eq!(
            OandaAdapter::from_oanda_order_type("MARKET").unwrap(),
            tektii_gateway_core::models::OrderType::Market
        );
        assert_eq!(
            OandaAdapter::from_oanda_order_type("LIMIT").unwrap(),
            tektii_gateway_core::models::OrderType::Limit
        );
        assert_eq!(
            OandaAdapter::from_oanda_order_type("STOP").unwrap(),
            tektii_gateway_core::models::OrderType::Stop
        );
        assert_eq!(
            OandaAdapter::from_oanda_order_type("MARKET_IF_TOUCHED").unwrap(),
            tektii_gateway_core::models::OrderType::StopLimit
        );
        assert_eq!(
            OandaAdapter::from_oanda_order_type("STOP_LOSS").unwrap(),
            tektii_gateway_core::models::OrderType::Stop
        );
        assert_eq!(
            OandaAdapter::from_oanda_order_type("GUARANTEED_STOP_LOSS").unwrap(),
            tektii_gateway_core::models::OrderType::Stop
        );
        assert_eq!(
            OandaAdapter::from_oanda_order_type("TAKE_PROFIT").unwrap(),
            tektii_gateway_core::models::OrderType::Limit
        );
    }

    #[test]
    fn tif_mapping() {
        assert_eq!(
            OandaAdapter::to_oanda_tif(tektii_gateway_core::models::TimeInForce::Gtc),
            "GTC"
        );
        assert_eq!(
            OandaAdapter::to_oanda_tif(tektii_gateway_core::models::TimeInForce::Day),
            "GFD"
        );
        assert_eq!(
            OandaAdapter::to_oanda_tif(tektii_gateway_core::models::TimeInForce::Ioc),
            "IOC"
        );
        assert_eq!(
            OandaAdapter::to_oanda_tif(tektii_gateway_core::models::TimeInForce::Fok),
            "FOK"
        );
    }

    #[test]
    fn from_oanda_tif_mapping() {
        assert_eq!(
            OandaAdapter::from_oanda_tif("GTC").unwrap(),
            tektii_gateway_core::models::TimeInForce::Gtc
        );
        assert_eq!(
            OandaAdapter::from_oanda_tif("GFD").unwrap(),
            tektii_gateway_core::models::TimeInForce::Day
        );
        assert_eq!(
            OandaAdapter::from_oanda_tif("IOC").unwrap(),
            tektii_gateway_core::models::TimeInForce::Ioc
        );
        assert_eq!(
            OandaAdapter::from_oanda_tif("FOK").unwrap(),
            tektii_gateway_core::models::TimeInForce::Fok
        );
        assert_eq!(
            OandaAdapter::from_oanda_tif("GTD").unwrap(),
            tektii_gateway_core::models::TimeInForce::Gtc
        );
    }

    fn trade_ref(trade_id: &str) -> OandaTradeRef {
        OandaTradeRef {
            trade_id: trade_id.to_string(),
        }
    }

    #[test]
    fn parse_position_id_with_long_suffix() {
        assert_eq!(
            OandaAdapter::parse_position_id("EUR_USD_LONG"),
            PositionTarget::Side("EUR_USD".to_string(), Some(PositionSide::Long))
        );
    }

    #[test]
    fn parse_position_id_with_short_suffix() {
        assert_eq!(
            OandaAdapter::parse_position_id("EUR_USD_SHORT"),
            PositionTarget::Side("EUR_USD".to_string(), Some(PositionSide::Short))
        );
    }

    #[test]
    fn parse_position_id_raw_oanda() {
        assert_eq!(
            OandaAdapter::parse_position_id("EUR_USD"),
            PositionTarget::Side("EUR_USD".to_string(), None)
        );
    }

    #[test]
    fn parse_position_id_all_digits_is_a_trade() {
        assert_eq!(
            OandaAdapter::parse_position_id("12345"),
            PositionTarget::Trade("12345".to_string())
        );
    }

    #[test]
    fn parse_position_id_empty_is_not_a_trade() {
        assert_eq!(
            OandaAdapter::parse_position_id(""),
            PositionTarget::Side(String::new(), None)
        );
    }

    #[test]
    fn fill_position_id_names_the_opened_trade() {
        assert_eq!(
            OandaAdapter::fill_position_id(
                "EUR_USD",
                Side::Buy,
                Some(&trade_ref("801")),
                &[],
                None
            )
            .as_deref(),
            Some("801")
        );
    }

    #[test]
    fn fill_position_id_names_a_single_closed_trade() {
        assert_eq!(
            OandaAdapter::fill_position_id("EUR_USD", Side::Sell, None, &[trade_ref("802")], None)
                .as_deref(),
            Some("802")
        );
    }

    #[test]
    fn fill_position_id_names_the_reduced_trade() {
        assert_eq!(
            OandaAdapter::fill_position_id(
                "EUR_USD",
                Side::Sell,
                None,
                &[],
                Some(&trade_ref("803"))
            )
            .as_deref(),
            Some("803")
        );
    }

    #[test]
    fn fill_position_id_reversal_names_the_trade_left_open() {
        assert_eq!(
            OandaAdapter::fill_position_id(
                "EUR_USD",
                Side::Sell,
                Some(&trade_ref("804")),
                &[trade_ref("805")],
                None
            )
            .as_deref(),
            Some("804")
        );
    }

    #[test]
    fn fill_position_id_falls_back_to_the_side_when_several_trades_closed() {
        assert_eq!(
            OandaAdapter::fill_position_id(
                "EUR_USD",
                Side::Sell,
                None,
                &[trade_ref("806"), trade_ref("807")],
                None
            )
            .as_deref(),
            Some("EUR_USD_LONG"),
            "the sell closed longs; it does not belong to a short position"
        );
    }

    #[test]
    fn fill_position_id_falls_back_to_the_side_when_the_trade_ref_carries_no_id() {
        // A trade reference whose shape the gateway does not recognise still
        // deserializes, but names nothing to target.
        assert_eq!(
            OandaAdapter::fill_position_id("EUR_USD", Side::Buy, Some(&trade_ref("")), &[], None)
                .as_deref(),
            Some("EUR_USD_LONG")
        );
        assert_eq!(
            OandaAdapter::fill_position_id("EUR_USD", Side::Sell, None, &[trade_ref("")], None)
                .as_deref(),
            Some("EUR_USD_LONG")
        );
        assert_eq!(
            OandaAdapter::fill_position_id("EUR_USD", Side::Sell, None, &[], Some(&trade_ref("")))
                .as_deref(),
            Some("EUR_USD_LONG"),
            "a sell can only have reduced a long, however the trade ref is spelled"
        );
    }

    #[test]
    fn fill_position_id_unnameable_reversal_names_the_side_it_left_open() {
        // The opened trade is live but cannot be named; the trades it closed
        // are gone, so neither is a handle. The side the reversal left open is.
        assert_eq!(
            OandaAdapter::fill_position_id(
                "EUR_USD",
                Side::Sell,
                Some(&trade_ref("")),
                &[trade_ref("808")],
                None
            )
            .as_deref(),
            Some("EUR_USD_SHORT")
        );
    }

    #[test]
    fn fill_position_id_falls_back_to_the_side_when_no_trade_is_named() {
        assert_eq!(
            OandaAdapter::fill_position_id("EUR_USD", Side::Buy, None, &[], None).as_deref(),
            Some("EUR_USD_LONG")
        );
    }

    #[test]
    fn fill_position_id_without_an_instrument_has_nothing_to_name() {
        assert_eq!(
            OandaAdapter::fill_position_id("", Side::Buy, None, &[], None),
            None
        );
    }

    #[test]
    fn translate_oanda_position_long_only() {
        let oanda_pos = OandaPosition {
            instrument: "EUR_USD".to_string(),
            long: OandaPositionSide {
                units: "10000".to_string(),
                average_price: Some("1.08525".to_string()),
                unrealized_pl: Some("125.50".to_string()),
            },
            short: OandaPositionSide {
                units: "0".to_string(),
                average_price: None,
                unrealized_pl: None,
            },
            unrealized_pl: Some("125.50".to_string()),
        };

        let positions = OandaAdapter::translate_oanda_position(&oanda_pos);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].symbol, "EUR_USD");
        assert_eq!(positions[0].side, PositionSide::Long);
        assert_eq!(positions[0].quantity, Decimal::from(10000));
        assert_eq!(positions[0].id, "EUR_USD_LONG");
    }

    #[test]
    fn translate_oanda_position_both_sides() {
        let oanda_pos = OandaPosition {
            instrument: "GBP_USD".to_string(),
            long: OandaPositionSide {
                units: "5000".to_string(),
                average_price: Some("1.27000".to_string()),
                unrealized_pl: Some("50.00".to_string()),
            },
            short: OandaPositionSide {
                units: "3000".to_string(),
                average_price: Some("1.27500".to_string()),
                unrealized_pl: Some("-20.00".to_string()),
            },
            unrealized_pl: Some("30.00".to_string()),
        };

        let positions = OandaAdapter::translate_oanda_position(&oanda_pos);
        assert_eq!(positions.len(), 2);
        assert_eq!(positions[0].side, PositionSide::Long);
        assert_eq!(positions[0].quantity, Decimal::from(5000));
        assert_eq!(positions[1].side, PositionSide::Short);
        assert_eq!(positions[1].quantity, Decimal::from(3000));
    }

    #[test]
    fn translate_oanda_position_empty() {
        let oanda_pos = OandaPosition {
            instrument: "USD_JPY".to_string(),
            long: OandaPositionSide {
                units: "0".to_string(),
                average_price: None,
                unrealized_pl: None,
            },
            short: OandaPositionSide {
                units: "0".to_string(),
                average_price: None,
                unrealized_pl: None,
            },
            unrealized_pl: None,
        };

        let positions = OandaAdapter::translate_oanda_position(&oanda_pos);
        assert!(positions.is_empty());
    }

    #[test]
    fn maps_oanda_insufficient_margin() {
        assert_eq!(
            map_oanda_reject_code("INSUFFICIENT_MARGIN"),
            reject_codes::INSUFFICIENT_FUNDS
        );
    }

    #[test]
    fn maps_oanda_insufficient_funds() {
        assert_eq!(
            map_oanda_reject_code("INSUFFICIENT_FUNDS"),
            reject_codes::INSUFFICIENT_FUNDS
        );
    }

    #[test]
    fn maps_oanda_insufficient_liquidity() {
        assert_eq!(
            map_oanda_reject_code("INSUFFICIENT_LIQUIDITY"),
            reject_codes::INSUFFICIENT_FUNDS
        );
    }

    #[test]
    fn maps_oanda_market_halted() {
        assert_eq!(
            map_oanda_reject_code("MARKET_HALTED"),
            reject_codes::MARKET_CLOSED
        );
    }

    #[test]
    fn maps_oanda_instrument_not_tradeable() {
        assert_eq!(
            map_oanda_reject_code("INSTRUMENT_NOT_TRADEABLE"),
            reject_codes::MARKET_CLOSED
        );
    }

    #[test]
    fn passes_through_unknown_oanda_reason() {
        assert_eq!(
            map_oanda_reject_code("SOME_OTHER_REASON"),
            "SOME_OTHER_REASON"
        );
    }

    #[test]
    fn empty_oanda_reason_returns_order_rejected() {
        assert_eq!(map_oanda_reject_code(""), "ORDER_REJECTED");
    }

    #[test]
    fn http_error_429_rate_limited() {
        let body = serde_json::json!({"errorMessage": "Rate limit exceeded"});
        let err = OandaAdapter::map_http_error(reqwest::StatusCode::TOO_MANY_REQUESTS, &body);
        match err {
            GatewayError::RateLimited {
                retry_after_seconds,
                ..
            } => assert_eq!(retry_after_seconds, None),
            other => panic!("Expected RateLimited, got: {other:?}"),
        }
    }

    #[test]
    fn http_error_503_provider_unavailable() {
        let body = serde_json::json!({"errorMessage": "Maintenance"});
        let err = OandaAdapter::map_http_error(reqwest::StatusCode::SERVICE_UNAVAILABLE, &body);
        match err {
            GatewayError::ProviderUnavailable { message } => {
                assert_eq!(message, "Maintenance");
            }
            other => panic!("Expected ProviderUnavailable, got: {other:?}"),
        }
    }

    #[test]
    fn http_error_500_provider_error_with_oanda() {
        let body = serde_json::json!({"errorMessage": "Crash"});
        let err = OandaAdapter::map_http_error(reqwest::StatusCode::INTERNAL_SERVER_ERROR, &body);
        match err {
            GatewayError::ProviderError { provider, .. } => {
                assert_eq!(provider.as_deref(), Some("oanda"));
            }
            other => panic!("Expected ProviderError, got: {other:?}"),
        }
    }

    #[test]
    fn http_error_400_invalid_request() {
        let body = serde_json::json!({"errorMessage": "Bad params"});
        let err = OandaAdapter::map_http_error(reqwest::StatusCode::BAD_REQUEST, &body);
        match err {
            GatewayError::InvalidRequest { message, .. } => {
                assert_eq!(message, "Bad params");
            }
            other => panic!("Expected InvalidRequest, got: {other:?}"),
        }
    }

    #[test]
    fn http_error_401_unauthorized() {
        let body = serde_json::json!({"errorMessage": "Invalid token"});
        let err = OandaAdapter::map_http_error(reqwest::StatusCode::UNAUTHORIZED, &body);
        match err {
            GatewayError::Unauthorized { code, .. } => {
                assert_eq!(code, "AUTH_FAILED");
            }
            other => panic!("Expected Unauthorized, got: {other:?}"),
        }
    }

    #[test]
    fn http_error_404_provider_error() {
        let body = serde_json::json!({"errorMessage": "Not found"});
        let err = OandaAdapter::map_http_error(reqwest::StatusCode::NOT_FOUND, &body);
        match err {
            GatewayError::ProviderError {
                message, provider, ..
            } => {
                assert!(message.contains("404"), "message should mention 404");
                assert_eq!(provider.as_deref(), Some("oanda"));
            }
            other => panic!("Expected ProviderError, got: {other:?}"),
        }
    }

    #[test]
    fn http_error_422_order_rejected_with_mapped_code() {
        let body = serde_json::json!({
            "errorMessage": "Order rejected",
            "rejectReason": "INSUFFICIENT_LIQUIDITY"
        });
        let err = OandaAdapter::map_http_error(reqwest::StatusCode::UNPROCESSABLE_ENTITY, &body);
        match err {
            GatewayError::OrderRejected { reject_code, .. } => {
                assert_eq!(reject_code.as_deref(), Some("INSUFFICIENT_FUNDS"));
            }
            other => panic!("Expected OrderRejected, got: {other:?}"),
        }
    }

    #[test]
    fn http_error_unknown_status() {
        let body = serde_json::json!({"errorMessage": "Teapot"});
        let err = OandaAdapter::map_http_error(reqwest::StatusCode::IM_A_TEAPOT, &body);
        match err {
            GatewayError::ProviderError {
                message, provider, ..
            } => {
                assert!(message.contains("HTTP 418"), "got: {message}");
                assert_eq!(provider.as_deref(), Some("oanda"));
            }
            other => panic!("Expected ProviderError, got: {other:?}"),
        }
    }

    #[test]
    fn http_error_uses_error_message_field() {
        // Oanda uses errorMessage, not message — verify extraction priority
        let body = serde_json::json!({"errorMessage": "Oanda error", "message": "Generic"});
        let err = OandaAdapter::map_http_error(reqwest::StatusCode::BAD_REQUEST, &body);
        match err {
            GatewayError::InvalidRequest { message, .. } => {
                assert_eq!(message, "Oanda error");
            }
            other => panic!("Expected InvalidRequest, got: {other:?}"),
        }
    }
}
