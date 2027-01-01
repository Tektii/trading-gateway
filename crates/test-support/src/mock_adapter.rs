//! Mock `TradingAdapter` for integration tests.
//!
//! Pre-populate with orders, positions, quotes, bars, and trades.
//! Configure responses for submit/cancel/close via builder methods.
//! Thread-safe via internal `Mutex`.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::adapter::{BracketStrategy, ProviderCapabilities};
use tektii_gateway_core::error::{GatewayError, GatewayResult};
use tektii_gateway_core::models::{
    Account, Bar, BarParams, CancelOrderResult, Capabilities, ClosePositionRequest,
    ConnectionStatus, ModifyOrderRequest, ModifyOrderResult, Order, OrderHandle, OrderQueryParams,
    OrderRequest, OrderStatus, OrderType, Position, PositionMode, Quote, Trade, TradeQueryParams,
    TradingPlatform,
};
use tokio::sync::{Semaphore, oneshot};

use crate::models::{test_account, test_order_handle};

/// A mock trading adapter for integration tests.
///
/// Pre-populate with orders and positions; queries return matching entries.
/// Thread-safe via internal `Mutex`.
pub struct MockTradingAdapter {
    platform: TradingPlatform,
    bracket_strategy: BracketStrategy,
    orders: Mutex<HashMap<String, Order>>,
    positions: Mutex<Vec<Position>>,
    get_order_errors: Mutex<VecDeque<GatewayError>>,
    get_order_delay: Duration,
    get_orders_error: Mutex<Option<GatewayError>>,
    get_positions_error: Mutex<Option<GatewayError>>,
    account: Mutex<Account>,
    quotes: Mutex<HashMap<String, Quote>>,
    bars: Mutex<HashMap<String, Vec<Bar>>>,
    trades: Mutex<Vec<Trade>>,
    submitted_orders: Mutex<Vec<OrderRequest>>,
    submit_order_responses: Mutex<VecDeque<GatewayResult<OrderHandle>>>,
    submit_order_delay: Duration,
    cancelled_orders: Mutex<Vec<String>>,
    cancel_order_responses: Mutex<HashMap<String, VecDeque<GatewayResult<CancelOrderResult>>>>,
    cancel_order_delay: Duration,
    close_position_responses: Mutex<HashMap<String, GatewayResult<OrderHandle>>>,
    modified_orders: Mutex<Vec<(String, ModifyOrderRequest)>>,
    modify_order_responses: Mutex<HashMap<String, VecDeque<GatewayResult<ModifyOrderResult>>>>,
    modify_order_delay: Duration,
    /// Native bracket links, keyed by exit leg id.
    bracket_links: Mutex<HashMap<String, String>>,
    limit_close: bool,
    market_waits: bool,
    first_order_listing_empty: Mutex<bool>,
    first_position_listing_empty: Mutex<bool>,
    position_gate: Option<Arc<Semaphore>>,
    held_position_lookup: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    /// How many times orders were listed.
    order_listings: AtomicUsize,
}

impl MockTradingAdapter {
    /// Create a new mock adapter for the given platform.
    #[must_use]
    pub fn new(platform: TradingPlatform) -> Self {
        Self {
            platform,
            bracket_strategy: BracketStrategy::None,
            orders: Mutex::new(HashMap::new()),
            positions: Mutex::new(Vec::new()),
            get_order_errors: Mutex::new(VecDeque::new()),
            get_order_delay: Duration::ZERO,
            get_orders_error: Mutex::new(None),
            get_positions_error: Mutex::new(None),
            account: Mutex::new(test_account()),
            quotes: Mutex::new(HashMap::new()),
            bars: Mutex::new(HashMap::new()),
            trades: Mutex::new(Vec::new()),
            submitted_orders: Mutex::new(Vec::new()),
            submit_order_responses: Mutex::new(VecDeque::new()),
            submit_order_delay: Duration::ZERO,
            cancelled_orders: Mutex::new(Vec::new()),
            cancel_order_responses: Mutex::new(HashMap::new()),
            cancel_order_delay: Duration::ZERO,
            close_position_responses: Mutex::new(HashMap::new()),
            modified_orders: Mutex::new(Vec::new()),
            modify_order_responses: Mutex::new(HashMap::new()),
            modify_order_delay: Duration::ZERO,
            bracket_links: Mutex::new(HashMap::new()),
            limit_close: false,
            market_waits: false,
            first_order_listing_empty: Mutex::new(false),
            first_position_listing_empty: Mutex::new(false),
            position_gate: None,
            held_position_lookup: Mutex::new(None),
            order_listings: AtomicUsize::new(0),
        }
    }

    /// Record a broker-native bracket link, as an adapter does when it reads one
    /// off a provider payload.
    ///
    /// Orders served by `get_order()` / `get_orders()` report `parent_order_id`
    /// from these links, and so does [`TradingAdapter::parent_order_id_for`].
    #[must_use]
    pub fn with_bracket_link(self, exit_order_id: &str, parent_order_id: &str) -> Self {
        self.bracket_links
            .lock()
            .expect("lock")
            .insert(exit_order_id.to_string(), parent_order_id.to_string());
        self
    }

    /// Stamp the recorded bracket link onto an order being served.
    fn with_link_applied(&self, mut order: Order) -> Order {
        order.parent_order_id = self
            .bracket_links
            .lock()
            .expect("lock")
            .get(&order.id)
            .cloned();
        order
    }

    /// Add an order that `get_order()` and `get_orders()` will return.
    #[must_use]
    pub fn with_order(self, order: Order) -> Self {
        self.orders
            .lock()
            .expect("lock")
            .insert(order.id.clone(), order);
        self
    }

    /// Change what `get_order()` and `get_orders()` return for an order.
    pub fn set_order(&self, order: Order) {
        let mut orders = self.orders.lock().expect("lock");
        orders.insert(order.id.clone(), order);
    }

    /// Add a position that `get_positions()` will return.
    #[must_use]
    pub fn with_position(self, position: Position) -> Self {
        self.positions.lock().expect("lock").push(position);
        self
    }

    /// Replace the positions that `get_positions()` returns.
    pub fn set_positions(&self, positions: Vec<Position>) {
        *self.positions.lock().expect("lock") = positions;
    }

    /// Enqueue an error for the next `get_order()` call (FIFO).
    #[must_use]
    pub fn with_get_order_error(self, error: GatewayError) -> Self {
        self.get_order_errors.lock().expect("lock").push_back(error);
        self
    }

    /// Make every `get_order()` call take this long to answer.
    #[must_use]
    pub const fn with_get_order_delay(mut self, delay: Duration) -> Self {
        self.get_order_delay = delay;
        self
    }

    /// Make `get_orders()` return an error instead of querying stored orders.
    #[must_use]
    pub fn with_get_orders_error(self, error: GatewayError) -> Self {
        *self.get_orders_error.lock().expect("lock") = Some(error);
        self
    }

    /// Make the first `get_orders()` call return nothing, as a broker does that
    /// has accepted an order but not listed it yet.
    #[must_use]
    pub fn with_empty_order_listing_first(self) -> Self {
        *self.first_order_listing_empty.lock().expect("lock") = true;
        self
    }

    /// Make the first `get_orders()` and `get_positions()` calls return nothing.
    ///
    /// The gateway lists both when it first connects. The orders, positions and errors
    /// set on this adapter are then what the broker reports later.
    #[must_use]
    pub fn with_empty_account_first(self) -> Self {
        *self.first_position_listing_empty.lock().expect("lock") = true;
        self.with_empty_order_listing_first()
    }

    /// Make `get_positions()` wait to answer until the gate has a permit.
    #[must_use]
    pub fn with_position_gate(mut self, gate: Arc<Semaphore>) -> Self {
        self.position_gate = Some(gate);
        self
    }

    /// Hold the next `get_position()` call. The receiver says when it has started; it
    /// answers once the sender is used, which closes early if the call is dropped.
    pub fn hold_next_get_position(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        *self.held_position_lookup.lock().expect("lock") = Some((started_tx, release_rx));
        (started_rx, release_tx)
    }

    /// Make `get_positions()` return an error instead of querying stored positions.
    #[must_use]
    pub fn with_get_positions_error(self, error: GatewayError) -> Self {
        *self.get_positions_error.lock().expect("lock") = Some(error);
        self
    }

    /// Set the strategy returned by `bracket_strategy()` (defaults to `None`).
    #[must_use]
    pub const fn with_bracket_strategy(mut self, strategy: BracketStrategy) -> Self {
        self.bracket_strategy = strategy;
        self
    }

    /// Set the account returned by `get_account()`.
    #[must_use]
    pub fn with_account(self, account: Account) -> Self {
        *self.account.lock().expect("lock") = account;
        self
    }

    /// Add a quote returned by `get_quote()` (keyed by symbol).
    #[must_use]
    pub fn with_quote(self, quote: Quote) -> Self {
        self.quotes
            .lock()
            .expect("lock")
            .insert(quote.symbol.clone(), quote);
        self
    }

    /// Set bars returned by `get_bars()` for a symbol.
    #[must_use]
    pub fn with_bars(self, symbol: &str, bars: Vec<Bar>) -> Self {
        self.bars
            .lock()
            .expect("lock")
            .insert(symbol.to_string(), bars);
        self
    }

    /// Add a trade returned by `get_trades()`.
    #[must_use]
    pub fn with_trade(self, trade: Trade) -> Self {
        self.trades.lock().expect("lock").push(trade);
        self
    }

    /// Enqueue a response for the next `submit_order()` call (FIFO).
    #[must_use]
    pub fn with_submit_order_response(self, response: GatewayResult<OrderHandle>) -> Self {
        self.submit_order_responses
            .lock()
            .expect("lock")
            .push_back(response);
        self
    }

    /// Make every `submit_order()` call take this long to answer. The order is recorded
    /// at the start.
    #[must_use]
    pub const fn with_submit_order_delay(mut self, delay: Duration) -> Self {
        self.submit_order_delay = delay;
        self
    }

    /// Enqueue a response for the next `cancel_order()` call on a specific order ID (FIFO).
    #[must_use]
    pub fn with_cancel_order_response(
        self,
        order_id: &str,
        response: GatewayResult<CancelOrderResult>,
    ) -> Self {
        self.cancel_order_responses
            .lock()
            .expect("lock")
            .entry(order_id.to_string())
            .or_default()
            .push_back(response);
        self
    }

    /// Make every `cancel_order()` take this long. The cancel is recorded at the end.
    #[must_use]
    pub const fn with_cancel_order_delay(mut self, delay: Duration) -> Self {
        self.cancel_order_delay = delay;
        self
    }

    /// Report that this provider can rest a limit close.
    #[must_use]
    pub fn with_limit_close(mut self) -> Self {
        self.limit_close = true;
        self
    }

    /// Report that the market stands still until the strategy acknowledges an event.
    #[must_use]
    pub fn with_market_that_waits(mut self) -> Self {
        self.market_waits = true;
        self
    }

    /// Set the response for `close_position()` on a specific position ID.
    #[must_use]
    pub fn with_close_position_response(
        self,
        position_id: &str,
        response: GatewayResult<OrderHandle>,
    ) -> Self {
        self.close_position_responses
            .lock()
            .expect("lock")
            .insert(position_id.to_string(), response);
        self
    }

    /// Enqueue a response for the next `modify_order()` call on a specific order ID (FIFO).
    #[must_use]
    pub fn with_modify_order_response(
        self,
        order_id: &str,
        response: GatewayResult<ModifyOrderResult>,
    ) -> Self {
        self.modify_order_responses
            .lock()
            .expect("lock")
            .entry(order_id.to_string())
            .or_default()
            .push_back(response);
        self
    }

    /// Make every `modify_order()` call take this long to answer.
    #[must_use]
    pub const fn with_modify_order_delay(mut self, delay: Duration) -> Self {
        self.modify_order_delay = delay;
        self
    }

    /// How many times orders were listed.
    #[must_use]
    pub fn order_listings(&self) -> usize {
        self.order_listings.load(Ordering::Relaxed)
    }

    /// Get all order requests that were passed to `submit_order()`.
    pub fn submitted_orders(&self) -> Vec<OrderRequest> {
        self.submitted_orders.lock().expect("lock").clone()
    }

    /// Get all order IDs that were passed to `cancel_order()`.
    pub fn cancelled_orders(&self) -> Vec<String> {
        self.cancelled_orders.lock().expect("lock").clone()
    }

    /// Get all (order_id, request) pairs that were passed to `modify_order()`.
    pub fn modified_orders(&self) -> Vec<(String, ModifyOrderRequest)> {
        self.modified_orders.lock().expect("lock").clone()
    }
}

impl ProviderCapabilities for MockTradingAdapter {
    fn supports_bracket_orders(&self, _symbol: &str) -> bool {
        false
    }

    fn supports_oco_orders(&self, _symbol: &str) -> bool {
        false
    }

    fn supports_oto_orders(&self, _symbol: &str) -> bool {
        false
    }

    fn bracket_strategy(&self, _order: &OrderRequest) -> BracketStrategy {
        self.bracket_strategy
    }

    fn fills_name_positions(&self) -> bool {
        self.platform == TradingPlatform::Tektii
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supported_asset_classes: vec![],
            supported_order_types: vec![OrderType::Market, OrderType::Limit],
            position_mode: PositionMode::Netting,
            features: vec![],
            max_leverage: None,
            rate_limits: None,
        }
    }
}

#[async_trait]
impl TradingAdapter for MockTradingAdapter {
    fn capabilities(&self) -> &dyn ProviderCapabilities {
        self
    }

    fn platform(&self) -> TradingPlatform {
        self.platform
    }

    fn provider_name(&self) -> &'static str {
        "mock"
    }

    async fn get_account(&self) -> GatewayResult<Account> {
        Ok(self.account.lock().expect("lock").clone())
    }

    async fn submit_order(&self, request: &OrderRequest) -> GatewayResult<OrderHandle> {
        self.submitted_orders
            .lock()
            .expect("lock")
            .push(request.clone());

        if !self.submit_order_delay.is_zero() {
            tokio::time::sleep(self.submit_order_delay).await;
        }

        if let Some(response) = self
            .submit_order_responses
            .lock()
            .expect("lock")
            .pop_front()
        {
            return response;
        }

        Ok(test_order_handle())
    }

    fn supports_limit_close(&self) -> bool {
        self.limit_close
    }

    fn market_waits_for_strategy(&self) -> bool {
        self.market_waits
    }

    fn parent_order_id_for(&self, order_id: &str, status: OrderStatus) -> Option<String> {
        let mut links = self.bracket_links.lock().expect("lock");
        let parent = links.get(order_id).cloned();
        if status.is_terminal() {
            links.remove(order_id);
        }
        parent
    }

    async fn get_order(&self, order_id: &str) -> GatewayResult<Order> {
        if !self.get_order_delay.is_zero() {
            tokio::time::sleep(self.get_order_delay).await;
        }

        if let Some(error) = self.get_order_errors.lock().expect("lock").pop_front() {
            return Err(error);
        }

        let order = self
            .orders
            .lock()
            .expect("lock")
            .get(order_id)
            .cloned()
            .ok_or_else(|| GatewayError::OrderNotFound {
                id: order_id.to_string(),
            })?;

        Ok(self.with_link_applied(order))
    }

    async fn get_orders(&self, params: &OrderQueryParams) -> GatewayResult<Vec<Order>> {
        self.order_listings.fetch_add(1, Ordering::Relaxed);
        if std::mem::take(&mut *self.first_order_listing_empty.lock().expect("lock")) {
            return Ok(Vec::new());
        }
        if let Some(err) = self.get_orders_error.lock().expect("lock").take() {
            return Err(err);
        }

        let mut result: Vec<Order> = {
            let orders = self.orders.lock().expect("lock");
            orders.values().cloned().collect()
        };
        result = result
            .into_iter()
            .map(|order| self.with_link_applied(order))
            .collect();

        if let Some(ref statuses) = params.status {
            result.retain(|o| statuses.contains(&o.status));
        }
        if let Some(ref symbol) = params.symbol {
            result.retain(|o| &o.symbol == symbol);
        }

        Ok(result)
    }

    async fn get_order_history(&self, params: &OrderQueryParams) -> GatewayResult<Vec<Order>> {
        self.get_orders(params).await
    }

    async fn modify_order(
        &self,
        order_id: &str,
        request: &ModifyOrderRequest,
    ) -> GatewayResult<ModifyOrderResult> {
        self.modified_orders
            .lock()
            .expect("lock")
            .push((order_id.to_string(), request.clone()));

        if !self.modify_order_delay.is_zero() {
            tokio::time::sleep(self.modify_order_delay).await;
        }

        if let Some(response) = self
            .modify_order_responses
            .lock()
            .expect("lock")
            .get_mut(order_id)
            .and_then(VecDeque::pop_front)
        {
            return response;
        }

        let mut order = self
            .orders
            .lock()
            .expect("lock")
            .get(order_id)
            .cloned()
            .ok_or_else(|| GatewayError::OrderNotFound {
                id: order_id.to_string(),
            })?;

        if let Some(limit_price) = request.limit_price {
            order.limit_price = Some(limit_price);
        }
        if let Some(stop_price) = request.stop_price {
            order.stop_price = Some(stop_price);
        }
        if let Some(quantity) = request.quantity {
            order.quantity = quantity;
        }
        if let Some(stop_loss) = request.stop_loss {
            order.stop_loss = Some(stop_loss);
        }
        if let Some(take_profit) = request.take_profit {
            order.take_profit = Some(take_profit);
        }
        if let Some(trailing_distance) = request.trailing_distance {
            order.trailing_distance = Some(trailing_distance);
        }

        self.orders
            .lock()
            .expect("lock")
            .insert(order_id.to_string(), order.clone());

        Ok(ModifyOrderResult {
            order,
            previous_order_id: None,
        })
    }

    async fn cancel_order(&self, order_id: &str) -> GatewayResult<CancelOrderResult> {
        if !self.cancel_order_delay.is_zero() {
            tokio::time::sleep(self.cancel_order_delay).await;
        }
        self.cancelled_orders
            .lock()
            .expect("lock")
            .push(order_id.to_string());

        if let Some(response) = self
            .cancel_order_responses
            .lock()
            .expect("lock")
            .get_mut(order_id)
            .and_then(VecDeque::pop_front)
        {
            return response;
        }

        let order = self
            .orders
            .lock()
            .expect("lock")
            .get(order_id)
            .cloned()
            .map_or_else(
                || {
                    let mut o = crate::models::test_order();
                    o.id = order_id.to_string();
                    o.status = OrderStatus::Cancelled;
                    o
                },
                |mut o| {
                    o.status = OrderStatus::Cancelled;
                    o
                },
            );

        Ok(CancelOrderResult {
            success: true,
            order,
        })
    }

    async fn get_trades(&self, params: &TradeQueryParams) -> GatewayResult<Vec<Trade>> {
        let trades = self.trades.lock().expect("lock");
        let mut result = trades.clone();

        if let Some(ref symbol) = params.symbol {
            result.retain(|t| &t.symbol == symbol);
        }
        if let Some(ref order_id) = params.order_id {
            result.retain(|t| &t.order_id == order_id);
        }

        Ok(result)
    }

    async fn get_positions(&self, symbol: Option<&str>) -> GatewayResult<Vec<Position>> {
        if let Some(gate) = &self.position_gate {
            let _permit = gate.acquire().await.expect("gate open");
        }
        if std::mem::take(&mut *self.first_position_listing_empty.lock().expect("lock")) {
            return Ok(Vec::new());
        }
        if let Some(err) = self.get_positions_error.lock().expect("lock").take() {
            return Err(err);
        }

        let positions = self.positions.lock().expect("lock");
        let mut result = positions.clone();

        if let Some(sym) = symbol {
            result.retain(|p| p.symbol == sym);
        }

        Ok(result)
    }

    async fn get_position(&self, position_id: &str) -> GatewayResult<Position> {
        let held = self.held_position_lookup.lock().expect("lock").take();
        if let Some((started, release)) = held {
            let _ = started.send(());
            let _ = release.await;
        }

        self.positions
            .lock()
            .expect("lock")
            .iter()
            .find(|p| p.id == position_id)
            .cloned()
            .ok_or_else(|| GatewayError::PositionNotFound {
                id: position_id.to_string(),
            })
    }

    async fn close_position(
        &self,
        position_id: &str,
        _request: &ClosePositionRequest,
    ) -> GatewayResult<OrderHandle> {
        if let Some(response) = self
            .close_position_responses
            .lock()
            .expect("lock")
            .remove(position_id)
        {
            return response;
        }

        Ok(test_order_handle())
    }

    async fn get_quote(&self, symbol: &str) -> GatewayResult<Quote> {
        self.quotes
            .lock()
            .expect("lock")
            .get(symbol)
            .cloned()
            .ok_or_else(|| GatewayError::SymbolNotFound {
                symbol: symbol.to_string(),
            })
    }

    async fn get_bars(&self, symbol: &str, _params: &BarParams) -> GatewayResult<Vec<Bar>> {
        Ok(self
            .bars
            .lock()
            .expect("lock")
            .get(symbol)
            .cloned()
            .unwrap_or_default())
    }

    async fn get_capabilities(&self) -> GatewayResult<Capabilities> {
        Ok(ProviderCapabilities::capabilities(self))
    }

    async fn get_connection_status(&self) -> GatewayResult<ConnectionStatus> {
        Ok(ConnectionStatus {
            connected: true,
            latency_ms: 0,
            last_heartbeat: chrono::Utc::now(),
        })
    }
}
