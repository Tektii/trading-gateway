//! Event Router for per-adapter event processing.
//!
//! The Event Router receives normalized events from the provider WebSocket,
//! updates the State Manager, routes fills to the Exit Handler, and broadcasts
//! events to connected strategies.
//!
//! # Key Responsibilities
//!
//! 1. **State Manager Updates**: Keep order/position cache in sync with provider events
//! 2. **Exit Handler Routing**: Route fill events for SL/TP placement
//! 3. **Event Broadcasting**: Send normalized events to strategies via WebSocket
//!
//! # Event Ordering Guarantees
//!
//! 1. State Manager updated BEFORE Exit Handler processes
//! 2. Exit orders placed, and those of a closed position cancelled, BEFORE primary
//!    fill broadcast
//! 3. Bracket events broadcast AFTER primary fill
//! 4. After a reconnect, missed order events sent once all of the above is done for
//!    every order, and before `BROKER_RECONNECTED`
//!
//! This prevents race conditions where a strategy sees a fill and calls
//! `close_position` before Exit Handler has placed SL/TP.
//!
//! # Example
//!
//! ```ignore
//! use tektii_gateway_core::events::router::{EventRouter, EventRouterConfig};
//! use tektii_gateway_core::state::StateManager;
//!
//! let state_manager = Arc::new(StateManager::new());
//! // exit_handler implements ExitHandling trait
//! let (broadcaster, _) = broadcast::channel(256);
//!
//! let router = EventRouter::new(state_manager, exit_handler, broadcaster, platform);
//!
//! // Process incoming events
//! router.handle_order_event(event, order, parent_order_id).await;
//! router.handle_position_event(event, position).await;
//! ```

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use chrono::Utc;
use dashmap::{DashMap, DashSet};
use futures_util::stream::StreamExt;

use tokio::sync::{Mutex as AsyncMutex, broadcast};
use tracing::{debug, error, info, warn};

use rust_decimal::Decimal;

use crate::adapter::TradingAdapter;
use crate::correlation::CorrelationStore;
use crate::error::{GatewayError, GatewayResult};
use crate::exit_management::{ExitHandling, FailedExitInfo, PlacementOutcome, PlacementResult};
use crate::limit_close;
use crate::models::{
    Order, OrderQueryParams, OrderStatus, Position, PositionSide, Side, TradingPlatform,
};
use crate::state::{CachedOrder, StateManager};
use crate::subscription::filter::SubscriptionFilter;
use crate::trailing_stop::TrailingStopHandler;
use crate::websocket::connection::WsConnectionManager;
use crate::websocket::messages::{
    ConnectionEventType, OrderEventType, PositionEventType, WsErrorCode, WsMessage,
};
use crate::websocket::provider::{EventStream, ProviderEvent};

/// Longest the first load may hold up events: fills waiting for their exits, and prices.
const FIRST_LOAD_LIMIT: Duration = Duration::from_secs(10);
const FIRST_LOAD_ATTEMPTS: u32 = 5;
const FIRST_LOAD_RETRY_DELAY: Duration = Duration::from_millis(250);

/// Configuration for the Event Router.
#[derive(Debug, Clone)]
pub struct EventRouterConfig {
    /// Whether to broadcast events to strategies.
    /// Useful to disable in tests that only care about state updates.
    pub broadcast_enabled: bool,
}

impl Default for EventRouterConfig {
    fn default() -> Self {
        Self {
            broadcast_enabled: true,
        }
    }
}

/// Event Router for processing provider events.
///
/// Each adapter (Alpaca, Binance) has its own `EventRouter` instance, ensuring
/// isolated event processing and state management per provider.
pub struct EventRouter {
    /// Reference to the State Manager for caching orders/positions.
    state_manager: Arc<StateManager>,

    /// Reference to the Exit Handler for SL/TP management.
    exit_handler: Arc<dyn ExitHandling>,

    /// Broadcast channel for sending events to strategies.
    broadcaster: broadcast::Sender<WsMessage>,

    /// Platform this router is for.
    platform: TradingPlatform,

    /// Configuration.
    config: EventRouterConfig,

    /// Trading adapter for placing exit orders on fills.
    ///
    /// Set exactly once after construction via `set_adapter()` because the adapter
    /// and `EventRouter` have a circular dependency — the adapter creates the `EventRouter`,
    /// but the `EventRouter` needs the adapter reference to place exit orders.
    ///
    /// Uses `OnceLock` to enforce set-once semantics: the adapter is wired during
    /// startup (via `register_event_router`) and never changes. This eliminates
    /// read-lock overhead on every fill/position event.
    adapter: OnceLock<Arc<dyn TradingAdapter>>,

    /// How to reach the connected strategies.
    ///
    /// Only alerts and what a reconnect finds go this way: the `ProviderRegistry`
    /// forwards the events of the provider's stream itself, so sending those here too
    /// would deliver them twice.
    strategies: OnceLock<StrategyDelivery>,

    /// What the last reconciliation told the strategies about each order.
    reported_orders: DashMap<String, ReportedOrder>,

    /// Orders the last reconciliation told the strategies it does not know the fate of.
    unknown_orders: DashSet<String>,

    /// Count of order events processed.
    order_events_processed: AtomicU64,

    /// Count of position events processed.
    position_events_processed: AtomicU64,

    /// Count of fill events routed to exit handler.
    fills_routed: AtomicU64,

    /// Count of critical notifications (e.g., `PositionUnprotected`) that could not
    /// be delivered because no strategy was connected, or none had room for them.
    critical_notifications_dropped: AtomicU64,

    /// Guard to prevent concurrent reconciliation runs.
    reconciling: AtomicBool,

    /// Held from counting a fill until its exits are placed and those of the position
    /// it closed are cancelled, so that no other fill is counted in between.
    fill_lock: AsyncMutex<()>,

    /// Held while an order's OCO siblings are cancelled, so that a second copy of
    /// its event is not done with before they are.
    oco_cancel_lock: AsyncMutex<()>,

    /// Lots closed without a fill whose exits are still to be cancelled, oldest first.
    closed_lots: Mutex<Vec<ClosedLot>>,

    /// Trailing stop handler for activating tracking on fills and cancelling on reject/cancel.
    ///
    /// Set once after construction via `set_trailing_stop_handler()`.
    /// Uses `OnceLock` for set-once semantics (same pattern as `adapter`).
    trailing_stop_handler: OnceLock<Arc<TrailingStopHandler>>,
}

impl std::fmt::Debug for EventRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventRouter")
            .field("platform", &self.platform)
            .field(
                "order_events_processed",
                &self.order_events_processed.load(Ordering::Relaxed),
            )
            .field(
                "position_events_processed",
                &self.position_events_processed.load(Ordering::Relaxed),
            )
            .field("fills_routed", &self.fills_routed.load(Ordering::Relaxed))
            .field(
                "critical_notifications_dropped",
                &self.critical_notifications_dropped.load(Ordering::Relaxed),
            )
            .field("reconciling", &self.reconciling.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// Where strategies are connected, and what their events are filtered and labelled by.
struct StrategyDelivery {
    connections: Arc<WsConnectionManager>,
    filter: Arc<SubscriptionFilter>,
    correlation: Arc<CorrelationStore>,
}

struct ReportedOrder {
    filled: Decimal,
    ended: bool,
}

const LOOKUP_FAILED: &str = "could not be looked up after the broker reconnected";

/// What a fill did to a position. Sizes are negative when short.
struct PositionChange {
    id: String,
    symbol: String,
    before: Decimal,
    after: Decimal,
}

/// A lot of a symbol's position that closed without a fill.
#[derive(Debug, Clone)]
pub struct ClosedLot {
    pub symbol: String,
    /// The order that opened it.
    pub order_id: String,
    pub quantity: Decimal,
}

type PositionEvent = (PositionEventType, Position);

fn side_of(signed_size: Decimal) -> PositionSide {
    if signed_size < Decimal::ZERO {
        PositionSide::Short
    } else {
        PositionSide::Long
    }
}

impl PositionChange {
    /// Whether it went from long to short, or back.
    fn is_reversal(&self) -> bool {
        !self.before.is_zero()
            && !self.after.is_zero()
            && self.before.is_sign_negative() != self.after.is_sign_negative()
    }

    /// The side of the position it closed, if it closed or reversed one.
    fn closed_side(&self) -> Option<PositionSide> {
        let closed = self.is_reversal() || (self.after.is_zero() && !self.before.is_zero());
        closed.then(|| side_of(self.before))
    }

    /// How much was opened or added to, leaving out what was closed.
    fn opened(&self) -> Decimal {
        if self.is_reversal() {
            self.after.abs()
        } else {
            (self.after.abs() - self.before.abs()).max(Decimal::ZERO)
        }
    }
}

/// RAII guard that resets the reconciliation flag on drop.
struct ReconciliationGuard<'a>(&'a AtomicBool);

impl Drop for ReconciliationGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

// These methods are public API for library consumers and tests.
// The binary uses handle_order_event and handle_position_event via ProviderRegistry,
// but other methods are exported for external use.
#[allow(dead_code)]
impl EventRouter {
    /// Create a new Event Router.
    ///
    /// # Arguments
    ///
    /// * `state_manager` - Reference to the shared State Manager
    /// * `exit_handler` - Reference to the Exit Handler for this adapter
    /// * `broadcaster` - Broadcast channel for sending events to strategies
    /// * `platform` - The platform this router is for
    #[must_use]
    pub fn new(
        state_manager: Arc<StateManager>,
        exit_handler: Arc<dyn ExitHandling>,
        broadcaster: broadcast::Sender<WsMessage>,
        platform: TradingPlatform,
    ) -> Self {
        Self {
            state_manager,
            exit_handler,
            broadcaster,
            platform,
            config: EventRouterConfig::default(),
            adapter: OnceLock::new(),
            strategies: OnceLock::new(),
            reported_orders: DashMap::new(),
            unknown_orders: DashSet::new(),
            order_events_processed: AtomicU64::new(0),
            position_events_processed: AtomicU64::new(0),
            fills_routed: AtomicU64::new(0),
            critical_notifications_dropped: AtomicU64::new(0),
            reconciling: AtomicBool::new(false),
            fill_lock: AsyncMutex::new(()),
            oco_cancel_lock: AsyncMutex::new(()),
            closed_lots: Mutex::new(Vec::new()),
            trailing_stop_handler: OnceLock::new(),
        }
    }

    /// Create a new Event Router with custom configuration.
    #[must_use]
    pub fn with_config(
        state_manager: Arc<StateManager>,
        exit_handler: Arc<dyn ExitHandling>,
        broadcaster: broadcast::Sender<WsMessage>,
        platform: TradingPlatform,
        config: EventRouterConfig,
    ) -> Self {
        Self {
            state_manager,
            exit_handler,
            broadcaster,
            platform,
            config,
            adapter: OnceLock::new(),
            strategies: OnceLock::new(),
            reported_orders: DashMap::new(),
            unknown_orders: DashSet::new(),
            order_events_processed: AtomicU64::new(0),
            position_events_processed: AtomicU64::new(0),
            fills_routed: AtomicU64::new(0),
            critical_notifications_dropped: AtomicU64::new(0),
            reconciling: AtomicBool::new(false),
            fill_lock: AsyncMutex::new(()),
            oco_cancel_lock: AsyncMutex::new(()),
            closed_lots: Mutex::new(Vec::new()),
            trailing_stop_handler: OnceLock::new(),
        }
    }

    /// Set the trading adapter for exit order placement.
    ///
    /// Must be called exactly once after construction because adapters and `EventRouters`
    /// have a circular dependency — the adapter creates the `EventRouter`,
    /// but the `EventRouter` needs the adapter reference to place exit orders.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the adapter has already been set (set-once semantics).
    pub fn set_adapter(
        &self,
        adapter: Arc<dyn TradingAdapter>,
    ) -> Result<(), Arc<dyn TradingAdapter>> {
        self.adapter.set(adapter)
    }

    /// Set how the connected strategies are reached. Later calls do nothing.
    pub(crate) fn set_strategy_delivery(
        &self,
        connections: Arc<WsConnectionManager>,
        filter: Arc<SubscriptionFilter>,
        correlation: Arc<CorrelationStore>,
    ) {
        let _ = self.strategies.set(StrategyDelivery {
            connections,
            filter,
            correlation,
        });
    }

    /// Set the trailing stop handler for activating tracking on fills.
    ///
    /// Optional — if not set, trailing stop events are silently skipped.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the handler has already been set.
    pub fn set_trailing_stop_handler(
        &self,
        handler: Arc<TrailingStopHandler>,
    ) -> Result<(), Arc<TrailingStopHandler>> {
        self.trailing_stop_handler.set(handler)
    }

    /// Get the number of order events processed.
    #[must_use]
    pub fn order_events_processed(&self) -> u64 {
        self.order_events_processed.load(Ordering::Relaxed)
    }

    /// Get the number of position events processed.
    #[must_use]
    pub fn position_events_processed(&self) -> u64 {
        self.position_events_processed.load(Ordering::Relaxed)
    }

    /// Get reference to the `StateManager`.
    ///
    /// Used by `ProviderRegistry` to check position existence for determining
    /// position event types (opened vs modified).
    #[must_use]
    pub fn state_manager(&self) -> &StateManager {
        &self.state_manager
    }

    /// Get the number of fills routed to exit handler.
    #[must_use]
    pub fn fills_routed(&self) -> u64 {
        self.fills_routed.load(Ordering::Relaxed)
    }

    /// Get the number of critical notifications that reached no strategy.
    #[must_use]
    pub fn critical_notifications_dropped(&self) -> u64 {
        self.critical_notifications_dropped.load(Ordering::Relaxed)
    }

    /// Get the platform this router is for.
    #[must_use]
    pub const fn platform(&self) -> TradingPlatform {
        self.platform
    }

    /// Get a clone of the broadcaster for direct event sending.
    ///
    /// Used by WebSocket providers that need to broadcast events not handled
    /// by the router (e.g., candle/trade/account events in simulation mode).
    #[must_use]
    pub fn broadcaster(&self) -> broadcast::Sender<WsMessage> {
        self.broadcaster.clone()
    }

    /// Handle an order event from the provider.
    ///
    /// This is the main entry point for order-related events. It:
    /// 1. Updates the State Manager
    /// 2. Routes fill events to Exit Handler (using stored adapter)
    /// 3. Broadcasts the event to strategies
    ///
    /// The ordering guarantees that State Manager is updated before Exit Handler
    /// processes, and Exit Handler completes before the event is broadcast.
    ///
    /// # Arguments
    ///
    /// * `event` - The type of order event
    /// * `order` - The current order state
    /// * `parent_order_id` - Parent order ID for bracket/OCO child orders
    pub async fn handle_order_event(
        &self,
        event: OrderEventType,
        order: &Order,
        parent_order_id: Option<&str>,
    ) {
        self.handle_order_event_with_position(event, order, parent_order_id, None)
            .await;
    }

    /// [`Self::handle_order_event`], for a provider that sends the size of the position
    /// with a fill.
    ///
    /// `position_qty` is the signed net position after the fill. Without it the fills
    /// are added up.
    pub async fn handle_order_event_with_position(
        &self,
        event: OrderEventType,
        order: &Order,
        parent_order_id: Option<&str>,
        position_qty: Option<Decimal>,
    ) {
        Self::log_order_event(event, order);

        self.update_state_for_order_event(event, order);

        // Route fills to Exit Handler BEFORE broadcast
        let mut position_event = None;
        if Self::is_fill_event(event) {
            if let Some(adapter) = self.adapter.get() {
                let _applying = self.fill_lock.lock().await;
                let change = self
                    .route_fill_to_exit_handler(order, position_qty, adapter.as_ref())
                    .await;
                // After the exits: if this order was itself an exit, it must be off the
                // list of those a closed position still needs cancelled.
                if let Some(change) = change {
                    position_event = self.apply_position_change(order, &change).await;
                }
            } else {
                error!(
                    order_id = %order.id,
                    "Fill event received but no adapter set — exit orders NOT placed. Position unprotected. Call set_adapter() before processing events."
                );
            }
        }

        self.release_exits_of_ended_order(event, order).await;

        self.route_trailing_stop_event(event, order).await;

        // Partial fills do NOT trigger sibling cancellation.
        // Manual cancellations do NOT cascade (user intent respected).
        if Self::ends_oco_group(event)
            && let Some(adapter) = self.adapter.get()
        {
            self.cancel_oco_siblings(event, order, adapter.as_ref())
                .await;
        }

        // The order may have closed a position that a limit close is waiting on.
        // Looked at once it ends, not at each partial fill: an order can fill in
        // many parts, and every look is a request to the broker.
        if order.status.is_terminal()
            && !order.filled_quantity.is_zero()
            && let Some(adapter) = self.adapter.get()
        {
            limit_close::cancel_orphans_of_ended_order(adapter).await;
        }

        // Broadcast to strategies AFTER exit handler completes
        self.broadcast_order_event(event, order, parent_order_id);
        self.announce_position(position_event.as_ref());

        self.order_events_processed.fetch_add(1, Ordering::Relaxed);
        metrics::counter!(
            "gateway_order_events_total",
            "platform" => self.platform.header_value(),
            "event_type" => event.metric_label(),
        )
        .increment(1);
    }

    /// Release the exits waiting on an entry order that ended without opening a
    /// position.
    ///
    /// Skipped when any fill may have opened one, which the exits then cover. That is
    /// any fill not known to have only closed, as its event may still be on its way.
    async fn release_exits_of_ended_order(&self, event: OrderEventType, order: &Order) {
        let opened_nothing = order.filled_quantity.is_zero()
            || self
                .state_manager
                .opened_if_less_than_filled(order)
                .is_some_and(|opened| opened.is_zero());
        let ended_unopened = matches!(
            event,
            OrderEventType::OrderCancelled
                | OrderEventType::OrderRejected
                | OrderEventType::OrderExpired
        ) && opened_nothing;
        if !ended_unopened {
            return;
        }

        let released = if event == OrderEventType::OrderRejected {
            self.exit_handler.handle_rejection(&order.id).await
        } else {
            self.exit_handler.handle_cancellation(&order.id).await
        };
        if let Err(e) = released {
            warn!(
                order_id = %order.id,
                error = %e,
                "Failed to release exits of an ended order"
            );
        }
    }

    /// Synthesize and broadcast a position event for a fill that left a net position
    /// of `position_qty`, negative when short.
    pub async fn synthesize_position_from_fill(&self, order: &Order, position_qty: Decimal) {
        let change = self.net_position_change(order, position_qty);
        let event = self.apply_position_change(order, &change).await;
        self.announce_position(event.as_ref());
    }

    /// Whether this provider's fills name the position they changed. See
    /// [`ProviderCapabilities::fills_name_positions`](crate::adapter::ProviderCapabilities::fills_name_positions).
    #[must_use]
    pub fn fills_name_positions(&self) -> bool {
        self.adapter
            .get()
            .is_some_and(|adapter| adapter.capabilities().fills_name_positions())
    }

    /// Work out what a fill did to its position, and pass that on.
    ///
    /// `provider_qty` is the signed net position after the fill, if the provider sent
    /// it. A fill already counted changes nothing.
    pub(crate) async fn apply_fill_to_position(
        &self,
        order: &Order,
        provider_qty: Option<Decimal>,
    ) {
        let _applying = self.fill_lock.lock().await;
        if let Some(change) = self.count_fill(order, provider_qty) {
            let event = self.apply_position_change(order, &change).await;
            self.announce_position(event.as_ref());
        }
    }

    /// Count a fill into the position it changed, and record how much of it opened one.
    ///
    /// Returns `None` if that position is unknown. The fill then counts as opening
    /// one, so that its exits are placed. `provider_qty` is out of date, and ignored,
    /// when the fill has been counted already.
    fn count_fill(&self, order: &Order, provider_qty: Option<Decimal>) -> Option<PositionChange> {
        let new_fill = self.state_manager.count_fill(order);
        let signed_fill = match order.side {
            Side::Buy => new_fill,
            Side::Sell => -new_fill,
        };

        let change = if self.fills_name_positions() {
            let Some(id) = order
                .position_id
                .clone()
                .or_else(|| self.state_manager.position_of_unnamed_fill(order))
            else {
                warn!(
                    order_id = %order.id,
                    symbol = %order.symbol,
                    "Fill names no position and several could match — not counted, exits left live"
                );
                self.state_manager.count_opened(&order.id, new_fill);
                return None;
            };
            let (before, after) =
                self.state_manager
                    .add_to_filled_position(&id, &order.symbol, signed_fill);
            PositionChange {
                id,
                symbol: order.symbol.clone(),
                before,
                after,
            }
        } else {
            let before = self.net_position(&order.symbol).1;
            let provider_qty = provider_qty.filter(|_| !new_fill.is_zero());
            self.net_position_change(order, provider_qty.unwrap_or(before + signed_fill))
        };
        self.state_manager.count_opened(&order.id, change.opened());
        Some(change)
    }

    /// The id and signed size of a symbol's position, for a provider with one per
    /// symbol.
    fn net_position(&self, symbol: &str) -> (String, Decimal) {
        let tracked = self.state_manager.get_position_by_symbol(symbol);
        tracked.map_or_else(
            || (format!("{symbol}_position"), Decimal::ZERO),
            |p| match p.side {
                PositionSide::Long => (p.position_id, p.quantity),
                PositionSide::Short => (p.position_id, -p.quantity),
            },
        )
    }

    fn net_position_change(&self, order: &Order, after: Decimal) -> PositionChange {
        // The id the broker gave it, if it did, or closing it would not remove it.
        let (id, before) = self.net_position(&order.symbol);
        PositionChange {
            id,
            symbol: order.symbol.clone(),
            before,
            after,
        }
    }

    /// Record the change of a position and cancel the exits of one that closed. The
    /// caller passes the event on with [`Self::announce_position`].
    async fn apply_position_change(
        &self,
        order: &Order,
        change: &PositionChange,
    ) -> Option<PositionEvent> {
        let event = self.synthesize_position(order, change);
        if let Some(side) = change.closed_side() {
            self.cancel_exits_of_closed_position(&change.symbol, side, &change.id)
                .await;
        }
        event
    }

    /// Record the change of a position, and turn it into an event.
    ///
    /// - `0 -> non-zero` = `PositionOpened`
    /// - `non-zero -> different non-zero` = `PositionModified`, also when it swaps sides
    /// - `non-zero -> 0` = `PositionClosed`
    fn synthesize_position(&self, order: &Order, change: &PositionChange) -> Option<PositionEvent> {
        let symbol = &order.symbol;
        let position_qty_decimal = change.after.abs();
        let previous_qty = change.before.abs();

        let event_type = match (previous_qty.is_zero(), position_qty_decimal.is_zero()) {
            (true, false) => PositionEventType::PositionOpened,
            (false, true) => PositionEventType::PositionClosed,
            (false, false) if change.before != change.after => PositionEventType::PositionModified,
            _ => {
                debug!(
                    symbol = %symbol,
                    previous_qty = %previous_qty,
                    new_qty = %position_qty_decimal,
                    "No position change detected, skipping position event"
                );
                return None;
            }
        };

        // A closed position keeps the side it had.
        let position_side = side_of(if change.after.is_zero() {
            change.before
        } else {
            change.after
        });

        let now = Utc::now();
        let position = Position {
            id: change.id.clone(),
            symbol: symbol.clone(),
            side: position_side,
            quantity: position_qty_decimal,
            average_entry_price: Some(order.average_fill_price.unwrap_or(Decimal::ZERO)),
            current_price: Some(Decimal::ZERO), // Would need market data to populate
            unrealized_pnl: Some(Decimal::ZERO),
            realized_pnl: Decimal::ZERO,
            margin_mode: None,
            leverage: None,
            liquidation_price: None,
            opened_at: now, // Would use existing timestamp if we had it
            updated_at: now,
        };

        info!(
            symbol = %symbol,
            event = ?event_type,
            previous_qty = %previous_qty,
            new_qty = %position_qty_decimal,
            side = ?position_side,
            "Synthesized position event from fill"
        );

        self.record_position(event_type, &position);
        Some((event_type, position))
    }

    /// Log a structured message for the given order event type.
    fn log_order_event(event: OrderEventType, order: &Order) {
        match event {
            OrderEventType::OrderCreated | OrderEventType::BracketOrderCreated => {
                info!(
                    order_id = %order.id,
                    symbol = %order.symbol,
                    side = ?order.side,
                    order_type = ?order.order_type,
                    quantity = %order.quantity,
                    status = ?order.status,
                    "Order acknowledged"
                );
            }
            OrderEventType::OrderPartiallyFilled => {
                info!(
                    order_id = %order.id,
                    symbol = %order.symbol,
                    side = ?order.side,
                    filled_quantity = %order.filled_quantity,
                    remaining_quantity = %order.remaining_quantity,
                    average_fill_price = ?order.average_fill_price,
                    "Order partially filled"
                );
            }
            OrderEventType::OrderFilled => {
                info!(
                    order_id = %order.id,
                    symbol = %order.symbol,
                    side = ?order.side,
                    filled_quantity = %order.filled_quantity,
                    average_fill_price = ?order.average_fill_price,
                    "Order filled"
                );
            }
            OrderEventType::OrderRejected => {
                warn!(
                    order_id = %order.id,
                    symbol = %order.symbol,
                    side = ?order.side,
                    reject_reason = ?order.reject_reason,
                    "Order rejected"
                );
            }
            OrderEventType::OrderExpired => {
                info!(
                    order_id = %order.id,
                    symbol = %order.symbol,
                    "Order expired"
                );
            }
            _ => {
                debug!(
                    order_id = %order.id,
                    event = ?event,
                    status = ?order.status,
                    "Processing order event"
                );
            }
        }
    }

    /// Route an order event to the trailing stop handler if one is configured.
    ///
    /// On fill: activates trailing stop tracking at the fill price.
    /// On cancel/reject: removes the trailing stop entry.
    async fn route_trailing_stop_event(&self, event: OrderEventType, order: &Order) {
        let Some(ts_handler) = self.trailing_stop_handler.get() else {
            return;
        };

        match event {
            OrderEventType::OrderFilled => {
                let fill_price = order.average_fill_price.unwrap_or(Decimal::ZERO);
                if let Err(e) = ts_handler.on_primary_filled(&order.id, fill_price).await {
                    warn!(
                        order_id = %order.id,
                        error = %e,
                        "Failed to activate trailing stop on fill"
                    );
                }
            }
            OrderEventType::OrderCancelled => {
                if let Err(e) = ts_handler.on_primary_cancelled(&order.id) {
                    warn!(
                        order_id = %order.id,
                        error = %e,
                        "Failed to cancel trailing stop on primary cancellation"
                    );
                }
            }
            OrderEventType::OrderRejected => {
                if let Err(e) = ts_handler.on_primary_rejected(&order.id) {
                    warn!(
                        order_id = %order.id,
                        error = %e,
                        "Failed to cancel trailing stop on primary rejection"
                    );
                }
            }
            _ => {}
        }
    }

    /// Update State Manager based on order event type.
    fn update_state_for_order_event(&self, event: OrderEventType, order: &Order) {
        match event {
            // Storing a replaced order would put blanks over what is known of it.
            OrderEventType::OrderModified if event.retires_order_id(order) => {
                let _ = self.state_manager.remove_order(&order.id);
            }
            OrderEventType::OrderCreated
            | OrderEventType::OrderModified
            | OrderEventType::BracketOrderCreated
            | OrderEventType::BracketOrderModified => {
                self.state_manager.upsert_order(order);
            }
            OrderEventType::OrderPartiallyFilled => {
                // Update with partial fill
                let _ = self.state_manager.update_order_fill(
                    &order.id,
                    order.filled_quantity,
                    order.status,
                );
            }
            OrderEventType::OrderFilled => {
                // Remove from active orders (completed)
                let _ = self.state_manager.remove_order(&order.id);
            }
            OrderEventType::OrderCancelled
            | OrderEventType::OrderRejected
            | OrderEventType::OrderExpired => {
                // Remove from active orders (terminal state)
                let _ = self.state_manager.remove_order(&order.id);
                self.state_manager.settle_oco_group(&order.id);
            }
        }
    }

    /// Whether an event of one order cancels the others of its OCO group.
    const fn ends_oco_group(event: OrderEventType) -> bool {
        matches!(
            event,
            OrderEventType::OrderFilled | OrderEventType::OrderRejected
        )
    }

    /// Check if an event type represents a fill.
    const fn is_fill_event(event: OrderEventType) -> bool {
        matches!(
            event,
            OrderEventType::OrderFilled | OrderEventType::OrderPartiallyFilled
        )
    }

    /// Count a fill and route it to the Exit Handler for SL/TP placement. The caller
    /// holds `fill_lock`, and applies the change of the position that is returned.
    async fn route_fill_to_exit_handler(
        &self,
        order: &Order,
        provider_qty: Option<Decimal>,
        adapter: &dyn TradingAdapter,
    ) -> Option<PositionChange> {
        info!(
            order_id = %order.id,
            filled_qty = %order.filled_quantity,
            total_qty = %order.quantity,
            "Routing fill to exit handler"
        );

        let change = self.count_fill(order, provider_qty);
        let results = self
            .exit_handler
            .handle_fill(
                &order.id,
                order.filled_quantity,
                order.quantity,
                self.state_manager.opened_if_less_than_filled(order),
                order.position_id.as_deref(),
                adapter,
            )
            .await;

        let success_count = results.iter().filter(|r| r.outcome.is_success()).count();
        let failed_count = results.iter().filter(|r| r.outcome.is_failed()).count();

        if success_count > 0 || failed_count > 0 {
            info!(
                order_id = %order.id,
                success_count,
                failed_count,
                "Exit handler fill processing complete"
            );
        }

        self.broadcast_unprotected_position_if_needed(&order.id, &order.symbol, &results)
            .await;

        self.fills_routed.fetch_add(1, Ordering::Relaxed);
        change
    }

    /// Broadcast a `PositionUnprotected` error if exit orders failed or circuit breaker blocked them.
    ///
    /// This notifies the strategy that their position may not have SL/TP protection,
    /// allowing them to take manual action (e.g., close the position).
    pub(crate) async fn broadcast_unprotected_position_if_needed(
        &self,
        order_id: &str,
        symbol: &str,
        results: &[PlacementResult],
    ) {
        if results.is_empty() {
            return;
        }

        let mut failed_exits = Vec::new();
        for result in results {
            match &result.outcome {
                PlacementOutcome::Failed { error, .. } => {
                    failed_exits.push(serde_json::json!({
                        "type": format!("{:?}", result.order_type),
                        "error": error,
                        "actual_order_ids": [],
                    }));
                }
                PlacementOutcome::Deferred { reason } if reason.contains("Circuit breaker") => {
                    failed_exits.push(serde_json::json!({
                        "type": format!("{:?}", result.order_type),
                        "error": reason,
                        "actual_order_ids": [],
                    }));
                }
                _ => {}
            }
        }

        if failed_exits.is_empty() {
            return;
        }

        let circuit_breaker_open = self.exit_handler.is_circuit_breaker_open().await;

        let details = serde_json::json!({
            "order_id": order_id,
            "symbol": symbol,
            "failed_exits": failed_exits,
            "circuit_breaker_open": circuit_breaker_open,
        });

        error!(
            order_id,
            symbol,
            failed_count = failed_exits.len(),
            circuit_breaker_open,
            "Position unprotected — exit order placement failed"
        );

        let message = WsMessage::error_with_details(
            WsErrorCode::PositionUnprotected,
            format!("Exit order placement failed for {symbol} — position may be unprotected"),
            details,
        );

        if !self.send_alert(message).await {
            error!(
                order_id,
                symbol,
                "CRITICAL: PositionUnprotected notification dropped — it reached no strategy. Strategy may not know position is unprotected."
            );
        }
    }

    /// Send an alert to the connected strategies, counting it as dropped if none got it.
    ///
    /// Returns whether it was delivered. A router with no strategy connections set
    /// has only its channel to deliver to.
    async fn send_alert(&self, message: WsMessage) -> bool {
        let on_channel = self.broadcaster.send(message.clone()).is_ok();
        let delivered = match self.strategies.get() {
            Some(strategies) => strategies.connections.broadcast(message).await > 0,
            None => on_channel,
        };

        if !delivered {
            self.critical_notifications_dropped
                .fetch_add(1, Ordering::Relaxed);
            metrics::counter!(
                "gateway_critical_notifications_dropped_total",
                "platform" => self.platform.header_value()
            )
            .increment(1);
        }
        delivered
    }

    /// Cancel OCO sibling orders when one order fills or is rejected.
    ///
    /// This implements client-side OCO (One-Cancels-Other) behavior where orders
    /// sharing the same `oco_group_id` are linked. When one fills completely or
    /// is rejected, all siblings are automatically cancelled.
    ///
    /// # Behavior
    ///
    /// - Full fill: Cancel ALL siblings in same OCO group
    /// - Rejection: Cancel ALL siblings (protection failed)
    /// - Rejection of an order that was to replace another: Cancel only that other one,
    ///   and only if the group already filled, as it may still be live
    /// - Partial fill: No action (handled elsewhere)
    /// - Manual cancel: No cascade (user intent respected)
    ///
    /// # Double-Exit Detection
    ///
    /// If two orders fill simultaneously (race condition at the provider), both
    /// fill events arrive and both attempt to cancel the other. The second fill
    /// is detected via `record_oco_fill` and triggers an `OcoDoubleExit` alert
    /// to connected strategies so they can take corrective action. A rejection
    /// exits nothing, so it never counts as one of the two fills.
    pub async fn cancel_oco_siblings(
        &self,
        event: OrderEventType,
        filled_order: &Order,
        adapter: &dyn TradingAdapter,
    ) {
        // Fall back to StateManager lookup — provider WebSocket events may not
        // populate oco_group_id on the order itself. Having ended, the order may be
        // out of its group by now.
        let group_id = filled_order
            .oco_group_id
            .clone()
            .or_else(|| self.state_manager.submitted_oco_group_id(&filled_order.id));

        let Some(group_id) = group_id else {
            return;
        };

        let _cancelling = self.oco_cancel_lock.lock().await;

        // Some providers route every order event here twice.
        if !self.state_manager.end_oco_order(&filled_order.id) {
            return;
        }

        if event == OrderEventType::OrderFilled
            && let Some(previous_fill) = self.state_manager.record_oco_fill(
                &group_id,
                &filled_order.id,
                filled_order.filled_quantity,
                &filled_order.symbol,
                filled_order.side,
            )
        {
            let total_exit_qty = previous_fill.first_filled_qty + filled_order.filled_quantity;

            error!(
                oco_group = %group_id,
                first_order = %previous_fill.first_filled_order_id,
                first_qty = %previous_fill.first_filled_qty,
                second_order = %filled_order.id,
                second_qty = %filled_order.filled_quantity,
                total_exit_qty = %total_exit_qty,
                symbol = %filled_order.symbol,
                "OCO DOUBLE EXIT: both legs filled at provider — position exited at excess quantity"
            );

            metrics::counter!(
                "gateway_oco_double_exit_total",
                "platform" => self.platform.header_value(),
            )
            .increment(1);

            self.broadcast_oco_double_exit(&group_id, &previous_fill, filled_order, total_exit_qty)
                .await;

            return;
        }

        let mut siblings = self
            .state_manager
            .get_oco_siblings(&group_id, &filled_order.id);
        if event == OrderEventType::OrderRejected
            && let Some(original_id) = self.state_manager.oco_order_replaced_by(&filled_order.id)
        {
            siblings.retain(|id| {
                *id == original_id && self.state_manager.was_in_oco_group_at_fill(&group_id, id)
            });
        }

        if siblings.is_empty() {
            return;
        }

        info!(
            oco_group = %group_id,
            filled_order = %filled_order.id,
            sibling_count = siblings.len(),
            "Cancelling OCO siblings"
        );

        for sibling_id in siblings {
            match adapter.cancel_order(&sibling_id).await {
                Ok(_) => {
                    info!(
                        oco_group = %group_id,
                        cancelled_order = %sibling_id,
                        triggered_by = %filled_order.id,
                        "OCO sibling cancelled"
                    );
                }
                Err(e) => {
                    let error_str = e.to_string();
                    if error_str.contains("not found")
                        || error_str.contains("already")
                        || error_str.contains("terminal")
                    {
                        warn!(
                            oco_group = %group_id,
                            sibling_id = %sibling_id,
                            error = %e,
                            "OCO sibling already terminal (possible race condition)"
                        );
                    } else {
                        error!(
                            oco_group = %group_id,
                            sibling_id = %sibling_id,
                            error = %e,
                            "Failed to cancel OCO sibling"
                        );
                    }
                }
            }
        }
    }

    /// Broadcast an OCO double-exit alert to connected strategies.
    async fn broadcast_oco_double_exit(
        &self,
        oco_group_id: &str,
        first_fill: &crate::state::OcoFillRecord,
        second_fill: &Order,
        total_exit_qty: Decimal,
    ) {
        let details = serde_json::json!({
            "oco_group_id": oco_group_id,
            "symbol": second_fill.symbol,
            "first_fill": {
                "order_id": first_fill.first_filled_order_id,
                "quantity": first_fill.first_filled_qty.to_string(),
                "side": format!("{:?}", first_fill.side),
            },
            "second_fill": {
                "order_id": second_fill.id,
                "quantity": second_fill.filled_quantity.to_string(),
                "side": format!("{:?}", second_fill.side),
            },
            "total_exit_quantity": total_exit_qty.to_string(),
        });

        let message = WsMessage::error_with_details(
            WsErrorCode::OcoDoubleExit,
            format!(
                "OCO double-exit on {}: both SL and TP filled (total exit qty: {total_exit_qty})",
                second_fill.symbol
            ),
            details,
        );

        if !self.send_alert(message).await {
            error!(
                oco_group = %oco_group_id,
                symbol = %second_fill.symbol,
                "CRITICAL: OcoDoubleExit notification dropped — it reached no strategy"
            );
        }
    }

    /// Find the entry order that `order_id` exits, if it is a tracked exit leg.
    ///
    /// Call this before handling an event of the order: one that ends an exit leg
    /// drops its entry from tracking, and that fill is exactly when a strategy needs
    /// to know which entry the leg closed.
    #[must_use]
    pub fn parent_order_id_for(&self, order_id: &str, status: OrderStatus) -> Option<String> {
        // Native brackets: the broker reports the link on the entry only, so the
        // adapter is the one component that saw it. Passing the status lets it reclaim
        // the link once the leg resolves: events, not REST reads, are where a leg is
        // normally seen reaching a terminal state.
        self.exit_handler
            .parent_order_id_for(order_id)
            .or_else(|| self.adapter.get()?.parent_order_id_for(order_id, status))
    }

    /// Broadcast an order event to strategies.
    fn broadcast_order_event(
        &self,
        event: OrderEventType,
        order: &Order,
        parent_order_id: Option<&str>,
    ) {
        if !self.config.broadcast_enabled {
            return;
        }

        // Only clone if there are receivers listening
        if self.broadcaster.receiver_count() == 0 {
            return;
        }

        let message = WsMessage::Order {
            event,
            order: order.clone(),
            parent_order_id: parent_order_id.map(String::from),
            timestamp: Utc::now(),
        };

        // broadcast::send returns Err only if there are no receivers
        // This is expected during startup/shutdown, so we ignore it
        let _ = self.broadcaster.send(message);
    }

    /// Handle a position event from the provider.
    ///
    /// This updates the State Manager and broadcasts the event to strategies.
    /// Position closes may trigger cleanup of associated exit orders.
    ///
    /// # Arguments
    ///
    /// * `event` - The type of position event
    /// * `position` - The current position state
    pub async fn handle_position_event(&self, event: PositionEventType, position: &Position) {
        debug!(
            position_id = %position.id,
            event = ?event,
            symbol = %position.symbol,
            quantity = %position.quantity,
            "Processing position event"
        );

        if event == PositionEventType::PositionModified
            && position.quantity.is_zero()
            && self.fills_name_positions()
        {
            self.settle_empty_position(position).await;
        } else {
            self.record_position(event, position);
        }
        if event == PositionEventType::PositionClosed {
            self.cancel_exits_of_closed_position(&position.symbol, position.side, &position.id)
                .await;
        }
        self.announce_position(Some(&(event, position.clone())));
    }

    /// Note a lot that closed without a fill, before its position event is handled.
    ///
    /// For a provider that adds the lots of a symbol up to one position: the event names
    /// the lot, and nothing in it says whose exits are now too many.
    pub fn note_closed_lot(&self, lot: ClosedLot) {
        self.closed_lots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(lot);
    }

    /// Take the closed lots noted for a symbol.
    fn take_closed_lots(&self, symbol: &str) -> Vec<ClosedLot> {
        self.closed_lots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extract_if(.., |lot| lot.symbol == symbol)
            .collect()
    }

    /// Settle what closed when a provider whose fills name positions reports one empty.
    ///
    /// A fill that closed it has been counted by now, and its exits cancelled. Anything
    /// still tracked in the symbol may have closed without a fill, as a liquidation does.
    /// The event may name only a lot of it, so the provider's positions decide.
    async fn settle_empty_position(&self, empty: &Position) {
        let symbol = &empty.symbol;
        let _ = self.state_manager.remove_position(&empty.id);
        let Some(adapter) = self.adapter.get() else {
            return;
        };

        let _applying = self.fill_lock.lock().await;
        let tracked = self.state_manager.filled_positions(symbol);
        if tracked.is_empty() {
            self.take_closed_lots(symbol);
            return;
        }
        let positions = match adapter.get_positions(Some(symbol)).await {
            Ok(positions) => positions,
            Err(e) => {
                error!(
                    position_id = %empty.id,
                    symbol = %symbol,
                    error = %e,
                    "Could not check what is left of a position that closed without a fill — its exits may still be live"
                );
                return;
            }
        };

        // Only now: after a failed read, the next event has to settle these too.
        let closed_lots = self.take_closed_lots(symbol);
        for (id, before) in tracked {
            let side = side_of(before);
            let held = positions
                .iter()
                .find(|position| position.id == id && position.side == side);
            let left = held.map_or(Decimal::ZERO, |position| position.quantity);
            if left < before.abs() {
                let gone = before.abs() - left;
                let change = if side == PositionSide::Long {
                    -gone
                } else {
                    gone
                };
                self.state_manager
                    .add_to_filled_position(&id, symbol, change);
                info!(
                    position_id = %id,
                    symbol = %symbol,
                    %gone,
                    %left,
                    "Position closed or reduced without a fill"
                );
            }
            match held {
                Some(position) if !left.is_zero() => {
                    self.state_manager.upsert_position(position);
                    for lot in &closed_lots {
                        let order_id = &lot.order_id;
                        let results = self
                            .exit_handler
                            .trim_exits(order_id, &id, lot.quantity, left, adapter.as_ref())
                            .await;
                        self.broadcast_unprotected_position_if_needed(order_id, symbol, &results)
                            .await;
                    }
                }
                _ => {
                    let _ = self.state_manager.remove_position(&id);
                    self.cancel_exits_of_closed_position(symbol, side, &id)
                        .await;
                }
            }
        }
    }

    /// Update the State Manager for a position event.
    fn record_position(&self, event: PositionEventType, position: &Position) {
        match event {
            PositionEventType::PositionOpened | PositionEventType::PositionModified => {
                self.state_manager.upsert_position(position);
            }
            PositionEventType::PositionClosed => {
                let _ = self.state_manager.remove_position(&position.id);
            }
        }
    }

    async fn cancel_exits_of_closed_position(&self, symbol: &str, side: PositionSide, id: &str) {
        let Some(adapter) = self.adapter.get() else {
            return;
        };
        let position_id = self.fills_name_positions().then_some(id);
        let cancelled = self
            .exit_handler
            .cancel_for_position_close(symbol, side, position_id, adapter.as_ref())
            .await;

        if !cancelled.is_empty() {
            info!(
                position_id = %id,
                symbol = %symbol,
                cancelled_count = cancelled.len(),
                "Cancelled exit orders due to position close"
            );
        }
    }

    /// Broadcast a position event that has been applied, and count it.
    fn announce_position(&self, event: Option<&PositionEvent>) {
        if let Some((event, position)) = event {
            self.broadcast_position_event(*event, position);
            self.position_events_processed
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Broadcast a position event to strategies.
    fn broadcast_position_event(&self, event: PositionEventType, position: &Position) {
        if !self.config.broadcast_enabled {
            return;
        }

        // Only clone if there are receivers listening
        if self.broadcaster.receiver_count() == 0 {
            return;
        }

        let message = WsMessage::Position {
            event,
            position: position.clone(),
            timestamp: Utc::now(),
        };

        let _ = self.broadcaster.send(message);
    }

    /// Handle a connection event (connected, disconnecting, reconnecting).
    ///
    /// On reconnect, the caller should perform a full state sync by
    /// calling `sync_state_from_provider`.
    pub fn handle_connection_event(&self, event: ConnectionEventType, error: Option<&str>) {
        if !self.config.broadcast_enabled {
            return;
        }

        let message = WsMessage::Connection {
            event,
            error: error.map(String::from),
            broker: None,
            gap_duration_ms: None,
            timestamp: Utc::now(),
        };

        let _ = self.broadcaster.send(message);
    }

    /// Load what the account already holds, when the provider's stream first connects.
    ///
    /// A position the gateway does not know of counts as none, and selling part of it
    /// would then look like closing it. A simulation starts with nothing and reports
    /// every fill of its run, so it is not asked.
    ///
    /// Returns the events that came in meanwhile, still to be handled.
    pub(crate) async fn load_after_first_connect(
        &self,
        stream: &mut EventStream,
    ) -> VecDeque<ProviderEvent> {
        let mut waiting = VecDeque::new();
        let Some(adapter) = self.adapter.get() else {
            return waiting;
        };
        if adapter.market_waits_for_strategy() {
            return waiting;
        }
        self.state_manager.start_first_connection();
        let _applying = self.fill_lock.lock().await;
        let read = tokio::time::timeout(
            FIRST_LOAD_LIMIT,
            self.read_account(adapter, stream, &mut waiting),
        )
        .await
        .unwrap_or_else(|_| Err(GatewayError::internal("the broker took too long to answer")));
        match read {
            Ok((orders, positions)) => {
                info!(
                    orders = orders.len(),
                    positions = positions.len(),
                    platform = ?self.platform,
                    "Loaded open orders and positions from provider"
                );
                self.load_account(orders, positions, &waiting);
            }
            Err(e) => error!(
                error = %e,
                platform = ?self.platform,
                "Could not load the positions the account already holds — selling part of \
                 one can cancel the exits of the rest. Restart the gateway to load them"
            ),
        }
        waiting
    }

    /// Read the open orders and positions, moving the events that come in to `waiting`.
    ///
    /// Read again if a fill came in meanwhile: only of one from before the request is it
    /// known that the answer includes it.
    async fn read_account(
        &self,
        adapter: &Arc<dyn TradingAdapter>,
        stream: &mut EventStream,
        waiting: &mut VecDeque<ProviderEvent>,
    ) -> GatewayResult<(Vec<Order>, Vec<Position>)> {
        let mut take_events = || {
            waiting.extend(std::iter::from_fn(|| stream.try_recv().ok()));
            Self::fills_in(waiting).count()
        };
        let mut attempt = 1;
        loop {
            let fills = take_events();
            if fills > 0 {
                tokio::time::sleep(adapter.position_settle_delay()).await;
            }
            let read = async {
                let orders = Self::open_orders(adapter).await?;
                Ok((orders, adapter.get_positions(None).await?))
            }
            .await;
            let more_fills = take_events() != fills;
            if attempt == FIRST_LOAD_ATTEMPTS || (read.is_ok() && !more_fills) {
                return read;
            }
            attempt += 1;
            if let Err(e) = read {
                warn!(error = %e, platform = ?self.platform, "First load failed, trying again");
                tokio::time::sleep(FIRST_LOAD_RETRY_DELAY).await;
            }
        }
    }

    /// Store what the account held before the fills in `waiting`, which are included in
    /// `positions` and are counted when their events are handled.
    fn load_account(
        &self,
        mut orders: Vec<Order>,
        positions: Vec<Position>,
        waiting: &VecDeque<ProviderEvent>,
    ) {
        // Fill events carry the order's running total, so its largest is all of it.
        let mut to_count: HashMap<&str, Order> = HashMap::new();
        for order in Self::fills_in(waiting) {
            let latest = to_count.entry(&order.id).or_insert_with(|| order.clone());
            latest.filled_quantity = latest.filled_quantity.max(order.filled_quantity);
        }
        for order in &mut orders {
            if let Some(latest) = to_count.get_mut(order.id.as_str()) {
                latest.filled_quantity = latest.filled_quantity.max(order.filled_quantity);
                order.filled_quantity = Decimal::ZERO;
            }
        }
        self.state_manager.load_from_provider(orders, positions);

        for order in to_count.values() {
            let after = self.net_position(&order.symbol).1;
            let before = match order.side {
                Side::Buy => after - order.filled_quantity,
                Side::Sell => after + order.filled_quantity,
            };
            // Undoes the fill, so the event this makes is not one to announce.
            let undone = self.net_position_change(order, before);
            let _ = self.synthesize_position(order, &undone);
        }
    }

    fn fills_in(events: &VecDeque<ProviderEvent>) -> impl Iterator<Item = &Order> {
        events.iter().filter_map(|event| match &event.msg {
            WsMessage::Order { event, order, .. } if Self::is_fill_event(*event) => Some(order),
            _ => None,
        })
    }

    async fn open_orders(adapter: &Arc<dyn TradingAdapter>) -> GatewayResult<Vec<Order>> {
        let params = OrderQueryParams {
            status: Some(vec![
                OrderStatus::Open,
                OrderStatus::PartiallyFilled,
                OrderStatus::Pending,
            ]),
            ..Default::default()
        };
        adapter.get_orders(&params.largest_page()).await
    }

    /// Reconcile state after a WebSocket reconnection.
    ///
    /// During a disconnect, fills and cancellations may have occurred that the
    /// strategy never received. This method:
    ///
    /// 1. Snapshots all order IDs currently in `StateManager`
    /// 2. Queries the provider for each order's fresh status (with per-query timeout)
    /// 3. Detects status changes (fills, cancellations, partial fills)
    /// 4. Applies them (state update, exit handler routing)
    /// 5. Cancels the other orders of an OCO group when one filled or was rejected
    /// 6. Syncs state with fresh provider data (open orders + positions)
    /// 7. Sends the missed order events to strategies, also if the sync failed
    /// 8. Broadcasts `ConnectionEventType::Connected` only if state sync succeeded
    ///
    /// The missed events are sent BEFORE the Connected event so strategies
    /// can process missed fills before resuming normal operation.
    ///
    /// Only one reconciliation runs at a time — concurrent reconnect signals
    /// are skipped with a warning.
    pub async fn reconcile_after_reconnect(&self) {
        self.state_manager.start_reconnection();
        self.try_reconcile(true).await;
    }

    /// Reconcile state after a stream that the provider reconnects by itself came back
    /// (see `ProviderStream`), as [`Self::reconcile_after_reconnect`] does. The caller has
    /// called [`StateManager::start_reconnection`].
    ///
    /// Returns whether the state is now in sync. If not, the caller can try again, with
    /// `first_try` unset so that strategies are not told twice of what the last one found.
    pub(crate) async fn try_reconcile(&self, first_try: bool) -> bool {
        if self
            .reconciling
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            warn!(
                platform = ?self.platform,
                "Reconciliation already in progress, skipping duplicate signal"
            );
            return false;
        }

        // Ensure the flag is cleared on all exit paths
        let _guard = ReconciliationGuard(&self.reconciling);

        let Some(adapter) = self.adapter.get() else {
            error!("Cannot reconcile: no adapter set. Call set_adapter() first.");
            return false;
        };

        if first_try {
            self.reported_orders.clear();
            self.unknown_orders.clear();
        }
        let mut missed = Vec::new();
        let synced = self.reconcile(adapter, &mut missed).await;
        for message in missed {
            self.send_missed(message).await;
        }
        if synced {
            self.handle_connection_event(ConnectionEventType::Connected, None);
        }
        synced
    }

    /// Bring the gateway's state up to date with the broker, adding what the strategies
    /// must be told to `missed`. Returns whether it got to the end.
    #[allow(clippy::too_many_lines)]
    async fn reconcile(
        &self,
        adapter: &Arc<dyn TradingAdapter>,
        missed: &mut Vec<WsMessage>,
    ) -> bool {
        // A position may have closed during the disconnect. Started first, as the
        // steps below give up when the broker does not answer.
        limit_close::cancel_orphans_in_background(adapter);

        // An exit that fails below raises its own alert, so only these are repeated.
        let failed_before = self.exit_handler.get_failed_entries();

        let order_ids = self.state_manager.get_all_order_ids();
        let looked_up = order_ids.clone();
        let order_count = order_ids.len();
        info!(
            tracked_orders = order_count,
            platform = ?self.platform,
            "Starting post-reconnect reconciliation"
        );

        let mut changes_detected: usize = 0;
        let mut errors: u32 = 0;
        // Positions that seem to have closed. The fills are not in the order they
        // happened and some may be missing, so the broker's positions decide.
        let mut closed = Vec::new();
        // Orders whose OCO group is now to be cancelled, once it is known which others
        // of the group ended too.
        let mut ended_oco_orders = Vec::new();
        // Orders that filled by an unknown amount, to ask about again at the next try.
        let mut unknown_fills = Vec::new();

        // Bounded to 10 concurrent requests to avoid overwhelming the broker API
        let fetch_results: Vec<_> =
            futures_util::stream::iter(order_ids.into_iter().map(|order_id| {
                let cached = self.state_manager.get_order(&order_id);
                let adapter = adapter.clone();
                async move {
                    let query_result = tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        adapter.get_order(&order_id),
                    )
                    .await;
                    (order_id, cached, query_result)
                }
            }))
            .buffer_unordered(10)
            .collect()
            .await;

        // Process sequentially to maintain the state/exit/broadcast ordering invariants.
        for (order_id, cached, query_result) in fetch_results {
            let Ok(query_result) = query_result else {
                warn!(
                    order_id = %order_id,
                    "Timed out querying order during reconciliation (5s)"
                );
                errors += 1;
                missed.extend(cached.and_then(|c| self.report_unknown(&c, LOOKUP_FAILED)));
                continue;
            };

            match query_result {
                // Not every provider can say how much of an order it filled. An empty
                // fill would tell the strategy, and the exits, that nothing happened.
                Ok(provider_order)
                    if provider_order.status == OrderStatus::Filled
                        && provider_order.filled_quantity.is_zero() =>
                {
                    changes_detected += 1;
                    warn!(
                        order_id = %order_id,
                        "Order filled during disconnect, by an amount the provider did not give"
                    );
                    let _ = self.state_manager.remove_order(&order_id);
                    missed.extend(cached.as_ref().and_then(|c| {
                        self.report_unknown(c, "filled, but the broker did not say how much")
                    }));
                    // With exits waiting, the reason at the sync below applies.
                    unknown_fills.extend(
                        cached.filter(|c| !self.exit_handler.has_pending_for_primary(&c.order_id)),
                    );
                    ended_oco_orders.push((OrderEventType::OrderFilled, provider_order));
                }
                Ok(provider_order) => {
                    // Noted by the lookup, so it is not in the copy from before it.
                    let replaced = self
                        .state_manager
                        .get_order(&order_id)
                        .is_some_and(|c| c.replaced);
                    let changes = Self::missed_changes(cached.as_ref(), &provider_order);
                    if changes.is_empty() {
                        continue;
                    }
                    changes_detected += changes.len();
                    let parent_order_id = provider_order
                        .parent_order_id
                        .clone()
                        .or_else(|| self.parent_order_id_for(&order_id, provider_order.status));

                    for (event_type, order) in changes {
                        info!(
                            order_id = %order_id,
                            cached_status = ?cached.as_ref().map(|c| c.status),
                            provider_status = ?provider_order.status,
                            event = ?event_type,
                            "Detected order change during disconnect"
                        );
                        self.update_state_for_order_event(event_type, &order);

                        if Self::is_fill_event(event_type) {
                            let _applying = self.fill_lock.lock().await;
                            let change = self
                                .route_fill_to_exit_handler(&order, None, adapter.as_ref())
                                .await;
                            if let Some(change) = change {
                                // The sync below replaces the positions, so none is announced.
                                let _ = self.synthesize_position(&order, &change);
                                closed.extend(change.closed_side().map(|side| (change, side)));
                            }
                        }
                        self.release_exits_of_ended_order(event_type, &order).await;
                        if Self::ends_oco_group(event_type) {
                            ended_oco_orders.push((event_type, order.clone()));
                        }

                        self.order_events_processed.fetch_add(1, Ordering::Relaxed);
                        // Its replacement is still working. A strategy told of a
                        // cancellation could place the order a second time.
                        if replaced && event_type.ends_order() {
                            continue;
                        }
                        missed.push(self.missed_order_event(
                            event_type,
                            order,
                            parent_order_id.clone(),
                        ));
                    }
                }
                Err(GatewayError::OrderNotFound { .. }) => {
                    changes_detected += 1;
                    warn!(
                        order_id = %order_id,
                        "Order not found at provider during reconciliation — removing from cache"
                    );
                    let _ = self.state_manager.remove_order(&order_id);
                    // Not a cancellation: some brokers drop an order from their list when
                    // it fills, and a strategy told otherwise could place it again.
                    missed.extend(cached.map(|c| {
                        self.unknown_order(
                            &c,
                            "is no longer at the broker, and how it ended is unknown",
                        )
                    }));
                }
                Err(e) => {
                    errors += 1;
                    warn!(
                        order_id = %order_id,
                        error = %e,
                        "Failed to query order during reconciliation"
                    );
                    missed.extend(cached.and_then(|c| self.report_unknown(&c, LOOKUP_FAILED)));
                }
            }
        }

        for (event, order) in &ended_oco_orders {
            self.cancel_oco_siblings(*event, order, adapter.as_ref())
                .await;
        }

        // Only broadcast Connected if both the orders and positions queries succeed.
        let open_orders = match Self::open_orders(adapter).await {
            Ok(orders) => orders,
            Err(e) => {
                error!(
                    error = %e,
                    platform = ?self.platform,
                    "Failed to fetch open orders during reconciliation — skipping Connected broadcast"
                );
                self.state_manager.track_again(unknown_fills);
                return false;
            }
        };

        let applying = self.fill_lock.lock().await;
        let positions = match adapter.get_positions(None).await {
            Ok(pos) => pos,
            Err(e) => {
                error!(
                    error = %e,
                    platform = ?self.platform,
                    "Failed to fetch positions during reconciliation — skipping Connected broadcast"
                );
                self.state_manager.track_again(unknown_fills);
                return false;
            }
        };

        closed.retain(|(change, side)| {
            let exit_side = limit_close::closing_side(*side);
            !positions
                .iter()
                .any(|position| limit_close::closes(&change.symbol, exit_side, position))
        });
        // If one of these filled unseen, the next lookup may find that long after its
        // position closed, and its exits would then be placed for nothing. Those that are
        // still open are listed, so the sync tracks them again.
        for id in looked_up {
            if self.exit_handler.has_pending_for_primary(&id) {
                self.state_manager.forget_order(&id);
            }
        }
        self.sync_state_from_provider(open_orders, positions);
        for (change, side) in closed {
            self.cancel_exits_of_closed_position(&change.symbol, side, &change.id)
                .await;
        }
        drop(applying);

        // Re-broadcast PositionUnprotected — these may have been dropped during the disconnect.
        let mut failed_entries = self.exit_handler.get_failed_entries();
        failed_entries.retain(|failed| {
            failed_before.iter().any(|before| {
                before.primary_order_id == failed.primary_order_id
                    && before.order_type == failed.order_type
            })
        });
        if !failed_entries.is_empty() {
            info!(
                failed_count = failed_entries.len(),
                platform = ?self.platform,
                "Re-broadcasting unprotected positions on reconnect"
            );
            self.rebroadcast_unprotected_positions(&failed_entries)
                .await;
        }

        // Clear failed entries after rebroadcast to prevent unbounded accumulation.
        let cleared = self.exit_handler.clear_failed_entries();
        debug!(cleared, "Cleared failed exit entries after rebroadcast");

        info!(
            platform = ?self.platform,
            orders_checked = order_count,
            changes_detected,
            errors,
            "Post-reconnect reconciliation complete"
        );
        true
    }

    /// The message for an order event that the provider's stream never brought.
    fn missed_order_event(
        &self,
        event: OrderEventType,
        mut order: Order,
        parent_order_id: Option<String>,
    ) -> WsMessage {
        self.reported_orders.insert(
            order.id.clone(),
            ReportedOrder {
                filled: order.filled_quantity,
                ended: event.ends_order(),
            },
        );
        order.correlation_id = self
            .strategies
            .get()
            .and_then(|strategies| strategies.correlation.for_event(event, &order));
        order.parent_order_id.clone_from(&parent_order_id);
        WsMessage::Order {
            event,
            order,
            parent_order_id,
            timestamp: Utc::now(),
        }
    }

    /// [`Self::unknown_order`], unless an earlier try sent it.
    fn report_unknown(&self, order: &CachedOrder, what: &str) -> Option<WsMessage> {
        self.unknown_orders
            .insert(order.order_id.clone())
            .then(|| self.unknown_order(order, what))
    }

    /// The message for an order that the gateway cannot tell the fate of.
    fn unknown_order(&self, order: &CachedOrder, what: &str) -> WsMessage {
        // Kept: the new stream may still bring the event that settles it.
        let correlation_id = self
            .strategies
            .get()
            .and_then(|strategies| strategies.correlation.get(&order.order_id));
        WsMessage::error_with_details(
            WsErrorCode::InternalError,
            format!(
                "Order {} {what} — check orders and positions",
                order.order_id
            ),
            serde_json::json!({
                "order_id": order.order_id,
                "symbol": order.symbol,
                "correlation_id": correlation_id,
                "parent_order_id": self.parent_order_id_for(&order.order_id, order.status),
                "last_known_filled_quantity": order.filled_quantity,
            }),
        )
    }

    /// Send strategies a message that the provider's stream never brought.
    async fn send_missed(&self, message: WsMessage) {
        if !self.config.broadcast_enabled {
            return;
        }
        let _ = self.broadcaster.send(message.clone());
        if let Some(strategies) = self.strategies.get()
            && strategies.filter.matches(&message, self.platform)
        {
            strategies.connections.broadcast(message).await;
        }
    }

    /// Whether the last reconciliation already told strategies of this event.
    ///
    /// The new stream is open before the orders are looked up, so a change in between
    /// is found by the lookup and then arrives on the stream as well. A fill larger than
    /// the lookup found is news: OANDA does not give what a cancelled order had filled.
    /// So is a change to an order that is still working, but not that it was created.
    pub(crate) fn is_already_reported(&self, event: OrderEventType, order: &Order) -> bool {
        self.reported_orders.get(&order.id).is_some_and(|reported| {
            let same_fill = order.filled_quantity <= reported.filled;
            match event {
                OrderEventType::OrderPartiallyFilled => same_fill,
                OrderEventType::OrderFilled => reported.ended && same_fill,
                OrderEventType::OrderCreated | OrderEventType::BracketOrderCreated => true,
                _ => reported.ended,
            }
        })
    }

    /// Re-broadcast `PositionUnprotected` errors for failed exit entries.
    ///
    /// Called during reconnect reconciliation to recover notifications that may
    /// have been dropped when the strategy was disconnected. Groups entries by
    /// primary order ID so each unprotected position gets exactly one notification.
    async fn rebroadcast_unprotected_positions(&self, failed_entries: &[FailedExitInfo]) {
        if failed_entries.is_empty() {
            return;
        }

        // Group by primary_order_id — one broadcast per position
        let mut by_primary: std::collections::HashMap<&str, Vec<&FailedExitInfo>> =
            std::collections::HashMap::new();
        for entry in failed_entries {
            by_primary
                .entry(&entry.primary_order_id)
                .or_default()
                .push(entry);
        }

        let circuit_breaker_open = self.exit_handler.is_circuit_breaker_open().await;

        for (primary_order_id, entries) in &by_primary {
            let symbol = &entries[0].symbol;

            let failed_exits: Vec<serde_json::Value> = entries
                .iter()
                .map(|e| {
                    serde_json::json!({
                        "type": format!("{:?}", e.order_type),
                        "error": e.error,
                        "actual_order_ids": e.actual_order_ids,
                    })
                })
                .collect();

            let details = serde_json::json!({
                "order_id": primary_order_id,
                "symbol": symbol,
                "failed_exits": failed_exits,
                "circuit_breaker_open": circuit_breaker_open,
                "rebroadcast": true,
            });

            warn!(
                order_id = %primary_order_id,
                symbol = %symbol,
                failed_count = entries.len(),
                "Re-broadcasting PositionUnprotected on reconnect"
            );

            let message = WsMessage::error_with_details(
                WsErrorCode::PositionUnprotected,
                format!(
                    "Exit order placement failed for {symbol} — position may be unprotected (re-broadcast on reconnect)"
                ),
                details,
            );

            if !self.send_alert(message).await {
                error!(
                    order_id = %primary_order_id,
                    symbol = %symbol,
                    "CRITICAL: PositionUnprotected re-broadcast dropped — it reached no strategy."
                );
            }
        }
    }

    /// What happened to an order since it was cached, oldest first.
    ///
    /// An order can fill in part and then end, or wait to be cancelled. The fill comes
    /// first, because its exits must be placed whatever happened next.
    fn missed_changes(cached: Option<&CachedOrder>, order: &Order) -> Vec<(OrderEventType, Order)> {
        let mut changes = Vec::new();

        let filled_before = cached.map_or(Decimal::ZERO, |c| c.filled_quantity);
        if order.filled_quantity > filled_before && order.status != OrderStatus::Filled {
            let mut filled = order.clone();
            if order.status.is_terminal() {
                filled.status = OrderStatus::PartiallyFilled;
            }
            changes.push((OrderEventType::OrderPartiallyFilled, filled));
        }

        let ending = match order.status {
            OrderStatus::Filled => Some(OrderEventType::OrderFilled),
            OrderStatus::Cancelled => Some(OrderEventType::OrderCancelled),
            OrderStatus::Rejected => Some(OrderEventType::OrderRejected),
            OrderStatus::Expired => Some(OrderEventType::OrderExpired),
            _ => None,
        };
        if let Some(event) = ending
            && cached.is_none_or(|c| c.status != order.status)
        {
            changes.push((event, order.clone()));
        }
        changes
    }

    /// Sync State Manager from provider data.
    ///
    /// Called on reconnect to ensure state is accurate.
    /// Orders that the provider does not list stay cached.
    pub fn sync_state_from_provider(&self, orders: Vec<Order>, positions: Vec<Position>) {
        info!(
            orders = orders.len(),
            positions = positions.len(),
            "Syncing state from provider"
        );

        self.state_manager.sync_from_provider(orders, positions);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{OrderStatus, OrderType, PositionSide, Side, TimeInForce};
    use crate::state::StateManager;
    use chrono::Utc;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    fn create_test_router() -> (EventRouter, broadcast::Receiver<WsMessage>) {
        let state_manager = Arc::new(StateManager::new());
        let exit_handler: Arc<dyn crate::exit_management::ExitHandling> = Arc::new(
            crate::exit_management::ExitHandler::with_defaults(TradingPlatform::AlpacaLive),
        );
        let (broadcaster, receiver) = broadcast::channel(16);

        let router = EventRouter::new(
            state_manager,
            exit_handler,
            broadcaster,
            TradingPlatform::AlpacaLive,
        );

        (router, receiver)
    }

    fn create_test_order(id: &str, status: OrderStatus, filled_qty: Decimal) -> Order {
        Order {
            id: id.to_string(),
            client_order_id: None,
            symbol: "BTCUSD".to_string(),
            side: Side::Buy,
            order_type: OrderType::Market,
            quantity: dec!(100),
            filled_quantity: filled_qty,
            remaining_quantity: dec!(100) - filled_qty,
            limit_price: None,
            stop_price: None,
            stop_loss: None,
            take_profit: None,
            trailing_distance: None,
            trailing_type: None,
            average_fill_price: None,
            status,
            reject_reason: None,
            position_id: None,
            parent_order_id: None,
            reduce_only: None,
            post_only: None,
            hidden: None,
            display_quantity: None,
            oco_group_id: None,
            correlation_id: None,
            time_in_force: TimeInForce::Gtc,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn create_test_position(id: &str, symbol: &str, quantity: Decimal) -> Position {
        Position {
            id: id.to_string(),
            symbol: symbol.to_string(),
            side: PositionSide::Long,
            quantity,
            average_entry_price: Some(dec!(100)),
            current_price: Some(dec!(105)),
            unrealized_pnl: Some(dec!(500)),
            realized_pnl: Decimal::ZERO,
            margin_mode: None,
            leverage: None,
            liquidation_price: None,
            opened_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn create_filled_order(id: &str, symbol: &str, side: Side, avg_price: Decimal) -> Order {
        Order {
            id: id.to_string(),
            client_order_id: None,
            symbol: symbol.to_string(),
            side,
            order_type: OrderType::Market,
            quantity: dec!(10),
            filled_quantity: dec!(10),
            remaining_quantity: Decimal::ZERO,
            limit_price: None,
            stop_price: None,
            stop_loss: None,
            take_profit: None,
            trailing_distance: None,
            trailing_type: None,
            average_fill_price: Some(avg_price),
            status: OrderStatus::Filled,
            reject_reason: None,
            position_id: None,
            parent_order_id: None,
            reduce_only: None,
            post_only: None,
            hidden: None,
            display_quantity: None,
            oco_group_id: None,
            correlation_id: None,
            time_in_force: TimeInForce::Gtc,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn test_position_opened_on_first_fill() {
        let (router, mut rx) = create_test_router();
        let order = create_filled_order("order-1", "BTCUSD", Side::Buy, dec!(50000));

        assert!(
            router
                .state_manager
                .get_position_by_symbol("BTCUSD")
                .is_none()
        );

        router.synthesize_position_from_fill(&order, dec!(10)).await;

        let msg = rx.try_recv().unwrap();
        match msg {
            WsMessage::Position {
                event, position, ..
            } => {
                assert_eq!(event, PositionEventType::PositionOpened);
                assert_eq!(position.symbol, "BTCUSD");
                assert_eq!(position.quantity, dec!(10));
                assert_eq!(position.side, PositionSide::Long);
                assert_eq!(position.average_entry_price, Some(dec!(50000)));
            }
            _ => panic!("Expected Position message, got {:?}", msg),
        }

        let cached = router.state_manager.get_position_by_symbol("BTCUSD");
        assert!(cached.is_some());
        assert_eq!(cached.unwrap().quantity, dec!(10));
    }

    #[tokio::test]
    async fn test_position_modified_on_scale_in() {
        let (router, mut rx) = create_test_router();

        let existing = create_test_position("BTCUSD_position", "BTCUSD", dec!(10));
        router.state_manager.upsert_position(&existing);

        let order = create_filled_order("order-2", "BTCUSD", Side::Buy, dec!(51000));

        router.synthesize_position_from_fill(&order, dec!(15)).await;

        let msg = rx.try_recv().unwrap();
        match msg {
            WsMessage::Position {
                event, position, ..
            } => {
                assert_eq!(event, PositionEventType::PositionModified);
                assert_eq!(position.symbol, "BTCUSD");
                assert_eq!(position.quantity, dec!(15));
            }
            _ => panic!("Expected Position message, got {:?}", msg),
        }

        let cached = router
            .state_manager
            .get_position_by_symbol("BTCUSD")
            .unwrap();
        assert_eq!(cached.quantity, dec!(15));
    }

    #[tokio::test]
    async fn test_position_closed_on_full_exit() {
        let (router, mut rx) = create_test_router();

        let existing = create_test_position("BTCUSD_position", "BTCUSD", dec!(10));
        router.state_manager.upsert_position(&existing);

        let order = create_filled_order("order-3", "BTCUSD", Side::Sell, dec!(52000));

        router
            .synthesize_position_from_fill(&order, Decimal::ZERO)
            .await;

        let msg = rx.try_recv().unwrap();
        match msg {
            WsMessage::Position {
                event, position, ..
            } => {
                assert_eq!(event, PositionEventType::PositionClosed);
                assert_eq!(position.symbol, "BTCUSD");
                assert_eq!(position.quantity, Decimal::ZERO);
            }
            _ => panic!("Expected Position message, got {:?}", msg),
        }

        assert!(
            router
                .state_manager
                .get_position_by_symbol("BTCUSD")
                .is_none()
        );
    }

    #[tokio::test]
    async fn test_position_flip_long_to_short() {
        let (router, mut rx) = create_test_router();

        let existing = create_test_position("BTCUSD_position", "BTCUSD", dec!(10));
        router.state_manager.upsert_position(&existing);

        let order = create_filled_order("order-4", "BTCUSD", Side::Sell, dec!(50000));

        router.synthesize_position_from_fill(&order, dec!(-5)).await;

        let msg = rx.try_recv().unwrap();
        match msg {
            WsMessage::Position {
                event, position, ..
            } => {
                assert_eq!(event, PositionEventType::PositionModified);
                assert_eq!(position.symbol, "BTCUSD");
                assert_eq!(position.quantity, dec!(5));
                assert_eq!(position.side, PositionSide::Short);
            }
            _ => panic!("Expected Position message, got {:?}", msg),
        }
    }

    #[tokio::test]
    async fn test_no_position_event_when_qty_unchanged() {
        let (router, mut rx) = create_test_router();

        let existing = create_test_position("BTCUSD_position", "BTCUSD", dec!(10));
        router.state_manager.upsert_position(&existing);

        let order = create_filled_order("order-5", "BTCUSD", Side::Buy, dec!(50000));

        router.synthesize_position_from_fill(&order, dec!(10)).await;

        let result = rx.try_recv();
        assert!(
            result.is_err(),
            "Expected no broadcast, but got: {:?}",
            result
        );

        assert_eq!(router.position_events_processed(), 0);
    }

    #[tokio::test]
    async fn test_short_position_opened() {
        let (router, mut rx) = create_test_router();
        let order = create_filled_order("order-6", "BTCUSD", Side::Sell, dec!(50000));

        assert!(
            router
                .state_manager
                .get_position_by_symbol("BTCUSD")
                .is_none()
        );

        router
            .synthesize_position_from_fill(&order, dec!(-10))
            .await;

        let msg = rx.try_recv().unwrap();
        match msg {
            WsMessage::Position {
                event, position, ..
            } => {
                assert_eq!(event, PositionEventType::PositionOpened);
                assert_eq!(position.side, PositionSide::Short);
                assert_eq!(position.quantity, dec!(10));
            }
            _ => panic!("Expected Position message, got {:?}", msg),
        }
    }

    use crate::adapter::{BracketStrategy, ProviderCapabilities};
    use crate::error::GatewayError;
    use crate::exit_management::ExitHandlerConfig;
    use crate::models::{Capabilities, OrderRequest as ModelOrderRequest, PositionMode};

    /// Mock adapter that always fails on submit_order.
    struct FailingAdapter;

    struct FailingCapabilities;

    impl ProviderCapabilities for FailingCapabilities {
        fn supports_bracket_orders(&self, _symbol: &str) -> bool {
            false
        }
        fn supports_oco_orders(&self, _symbol: &str) -> bool {
            false
        }
        fn supports_oto_orders(&self, _symbol: &str) -> bool {
            false
        }
        fn bracket_strategy(&self, _order: &ModelOrderRequest) -> BracketStrategy {
            BracketStrategy::None
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                supported_asset_classes: vec![],
                supported_order_types: vec![],
                position_mode: PositionMode::Netting,
                features: vec![],
                max_leverage: None,
                rate_limits: None,
            }
        }
    }

    #[async_trait::async_trait]
    impl TradingAdapter for FailingAdapter {
        fn capabilities(&self) -> &dyn ProviderCapabilities {
            &FailingCapabilities
        }
        fn platform(&self) -> TradingPlatform {
            TradingPlatform::AlpacaLive
        }
        fn provider_name(&self) -> &'static str {
            "failing-mock"
        }
        async fn get_account(&self) -> crate::error::GatewayResult<crate::models::Account> {
            Err(GatewayError::internal("mock"))
        }
        async fn submit_order(
            &self,
            _request: &ModelOrderRequest,
        ) -> crate::error::GatewayResult<crate::models::OrderHandle> {
            Err(GatewayError::ProviderError {
                message: "Connection refused".to_string(),
                provider: Some("mock".to_string()),
                source: None,
            })
        }
        async fn get_order(&self, _order_id: &str) -> crate::error::GatewayResult<Order> {
            Err(GatewayError::internal("mock"))
        }
        async fn get_orders(
            &self,
            _params: &OrderQueryParams,
        ) -> crate::error::GatewayResult<Vec<Order>> {
            Ok(vec![])
        }
        async fn get_order_history(
            &self,
            _params: &OrderQueryParams,
        ) -> crate::error::GatewayResult<Vec<Order>> {
            Ok(vec![])
        }
        async fn modify_order(
            &self,
            _order_id: &str,
            _request: &crate::models::ModifyOrderRequest,
        ) -> crate::error::GatewayResult<crate::models::ModifyOrderResult> {
            Err(GatewayError::internal("mock"))
        }
        async fn cancel_order(
            &self,
            _order_id: &str,
        ) -> crate::error::GatewayResult<crate::models::CancelOrderResult> {
            Err(GatewayError::internal("mock"))
        }
        async fn get_trades(
            &self,
            _params: &crate::models::TradeQueryParams,
        ) -> crate::error::GatewayResult<Vec<crate::models::Trade>> {
            Ok(vec![])
        }
        async fn get_positions(
            &self,
            _symbol: Option<&str>,
        ) -> crate::error::GatewayResult<Vec<Position>> {
            Ok(vec![])
        }
        async fn get_position(&self, _position_id: &str) -> crate::error::GatewayResult<Position> {
            Err(GatewayError::internal("mock"))
        }
        async fn close_position(
            &self,
            _position_id: &str,
            _request: &crate::models::ClosePositionRequest,
        ) -> crate::error::GatewayResult<crate::models::OrderHandle> {
            Err(GatewayError::internal("mock"))
        }
        async fn get_quote(
            &self,
            _symbol: &str,
        ) -> crate::error::GatewayResult<crate::models::Quote> {
            Err(GatewayError::internal("mock"))
        }
        async fn get_bars(
            &self,
            _symbol: &str,
            _params: &crate::models::BarParams,
        ) -> crate::error::GatewayResult<Vec<crate::models::Bar>> {
            Ok(vec![])
        }
        async fn get_capabilities(&self) -> crate::error::GatewayResult<Capabilities> {
            Ok(Capabilities {
                supported_asset_classes: vec![],
                supported_order_types: vec![],
                position_mode: PositionMode::Netting,
                features: vec![],
                max_leverage: None,
                rate_limits: None,
            })
        }
        async fn get_connection_status(
            &self,
        ) -> crate::error::GatewayResult<crate::models::ConnectionStatus> {
            Err(GatewayError::internal("mock"))
        }
    }

    /// Create a router with an exit handler that has no retry delays (fail immediately)
    /// and a low circuit breaker threshold for testing.
    fn create_test_router_with_exit_handler() -> (
        EventRouter,
        Arc<crate::exit_management::ExitHandler>,
        broadcast::Receiver<WsMessage>,
    ) {
        let state_manager = Arc::new(StateManager::new());
        let config = ExitHandlerConfig {
            circuit_breaker_threshold: 1,
            retry_delays: vec![],
            ..ExitHandlerConfig::default()
        };
        let exit_handler = Arc::new(crate::exit_management::ExitHandler::new(
            TradingPlatform::AlpacaLive,
            config,
        ));
        let (broadcaster, receiver) = broadcast::channel(16);

        let router = EventRouter::new(
            state_manager,
            Arc::clone(&exit_handler) as Arc<dyn crate::exit_management::ExitHandling>,
            broadcaster,
            TradingPlatform::AlpacaLive,
        );

        (router, exit_handler, receiver)
    }

    fn create_order_request_with_sl(symbol: &str, sl_price: Decimal) -> ModelOrderRequest {
        ModelOrderRequest {
            symbol: symbol.to_string(),
            side: Side::Buy,
            quantity: dec!(10),
            order_type: OrderType::Market,
            time_in_force: TimeInForce::Gtc,
            limit_price: None,
            stop_price: None,
            stop_loss: Some(sl_price),
            take_profit: None,
            trailing_distance: None,
            trailing_type: None,
            client_order_id: None,
            position_id: None,
            display_quantity: None,
            margin_mode: None,
            leverage: None,
            oco_group_id: None,
            hidden: false,
            post_only: false,
            reduce_only: false,
        }
    }

    #[tokio::test]
    async fn test_failed_exit_placement_broadcasts_position_unprotected() {
        let (router, exit_handler, mut rx) = create_test_router_with_exit_handler();

        let adapter: Arc<dyn TradingAdapter> = Arc::new(FailingAdapter);
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        let order_request = create_order_request_with_sl("BTCUSD", dec!(45000));
        exit_handler.register("order-1", &order_request).unwrap();

        let filled_order = create_test_order("order-1", OrderStatus::Filled, dec!(10));
        router
            .handle_order_event(OrderEventType::OrderFilled, &filled_order, None)
            .await;

        let mut messages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            messages.push(msg);
        }

        let unprotected = messages.iter().find(|msg| {
            matches!(
                msg,
                WsMessage::Error {
                    code: WsErrorCode::PositionUnprotected,
                    ..
                }
            )
        });

        assert!(
            unprotected.is_some(),
            "Expected PositionUnprotected error broadcast, got messages: {:?}",
            messages
        );

        if let WsMessage::Error {
            code,
            message,
            details,
            ..
        } = unprotected.unwrap()
        {
            assert_eq!(*code, WsErrorCode::PositionUnprotected);
            assert!(
                message.contains("unprotected"),
                "Message should mention 'unprotected': {message}"
            );
            let details = details.as_ref().expect("details should be present");
            assert_eq!(details["order_id"], "order-1");
            assert_eq!(details["symbol"], "BTCUSD");
        }
    }

    #[tokio::test]
    async fn test_circuit_breaker_open_broadcasts_position_unprotected() {
        let (router, exit_handler, mut rx) = create_test_router_with_exit_handler();

        let adapter: Arc<dyn TradingAdapter> = Arc::new(FailingAdapter);
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        // Trip the circuit breaker by processing a fill that fails
        let trip_order_request = create_order_request_with_sl("BTCUSD", dec!(45000));
        exit_handler
            .register("trip-order", &trip_order_request)
            .unwrap();
        let trip_fill = create_test_order("trip-order", OrderStatus::Filled, dec!(10));
        router
            .handle_order_event(OrderEventType::OrderFilled, &trip_fill, None)
            .await;

        while rx.try_recv().is_ok() {}

        assert!(exit_handler.is_circuit_breaker_open().await);

        let order_request = create_order_request_with_sl("ETHUSD", dec!(3000));
        exit_handler.register("order-2", &order_request).unwrap();

        let filled_order = create_test_order("order-2", OrderStatus::Filled, dec!(5));
        router
            .handle_order_event(OrderEventType::OrderFilled, &filled_order, None)
            .await;

        let mut messages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            messages.push(msg);
        }

        let unprotected = messages.iter().find(|msg| {
            matches!(
                msg,
                WsMessage::Error {
                    code: WsErrorCode::PositionUnprotected,
                    ..
                }
            )
        });

        assert!(
            unprotected.is_some(),
            "Expected PositionUnprotected error when circuit breaker open, got: {:?}",
            messages
        );

        if let WsMessage::Error { details, .. } = unprotected.unwrap() {
            let details = details.as_ref().expect("details should be present");
            assert_eq!(
                details["circuit_breaker_open"], true,
                "Details should indicate circuit breaker is open"
            );
        }
    }

    #[tokio::test]
    async fn test_successful_exit_no_unprotected_notification() {
        let (router, _exit_handler, mut rx) = create_test_router_with_exit_handler();

        let adapter: Arc<dyn TradingAdapter> = Arc::new(FailingAdapter);
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        let filled_order = create_test_order("order-no-sl", OrderStatus::Filled, dec!(10));
        router
            .handle_order_event(OrderEventType::OrderFilled, &filled_order, None)
            .await;

        let mut messages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            messages.push(msg);
        }

        let unprotected = messages.iter().find(|msg| {
            matches!(
                msg,
                WsMessage::Error {
                    code: WsErrorCode::PositionUnprotected,
                    ..
                }
            )
        });

        assert!(
            unprotected.is_none(),
            "Should not broadcast PositionUnprotected when no exit entries exist"
        );

        assert!(
            messages
                .iter()
                .any(|msg| matches!(msg, WsMessage::Order { .. })),
            "Order event should still be broadcast"
        );
    }

    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;

    /// Mock adapter for reconciliation tests.
    struct ReconcileMockAdapter {
        orders: Mutex<HashMap<String, Order>>,
        positions: Mutex<Vec<Position>>,
        error_order_ids: HashSet<String>,
        fail_get_orders: bool,
        fail_get_positions: bool,
    }

    impl ReconcileMockAdapter {
        fn new(orders: Vec<Order>, positions: Vec<Position>) -> Self {
            let order_map = orders.into_iter().map(|o| (o.id.clone(), o)).collect();
            Self {
                orders: Mutex::new(order_map),
                positions: Mutex::new(positions),
                error_order_ids: HashSet::new(),
                fail_get_orders: false,
                fail_get_positions: false,
            }
        }

        fn new_with_errors(
            orders: Vec<Order>,
            positions: Vec<Position>,
            error_order_ids: HashSet<String>,
        ) -> Self {
            let order_map = orders.into_iter().map(|o| (o.id.clone(), o)).collect();
            Self {
                orders: Mutex::new(order_map),
                positions: Mutex::new(positions),
                error_order_ids,
                fail_get_orders: false,
                fail_get_positions: false,
            }
        }

        fn with_get_orders_failure(mut self, fail: bool) -> Self {
            self.fail_get_orders = fail;
            self
        }

        fn with_get_positions_failure(mut self, fail: bool) -> Self {
            self.fail_get_positions = fail;
            self
        }
    }

    struct ReconcileMockCapabilities;

    impl ProviderCapabilities for ReconcileMockCapabilities {
        fn supports_bracket_orders(&self, _symbol: &str) -> bool {
            false
        }
        fn supports_oco_orders(&self, _symbol: &str) -> bool {
            false
        }
        fn supports_oto_orders(&self, _symbol: &str) -> bool {
            false
        }
        fn bracket_strategy(&self, _order: &ModelOrderRequest) -> BracketStrategy {
            BracketStrategy::None
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                supported_asset_classes: vec![],
                supported_order_types: vec![],
                position_mode: PositionMode::Netting,
                features: vec![],
                max_leverage: None,
                rate_limits: None,
            }
        }
    }

    #[async_trait::async_trait]
    impl TradingAdapter for ReconcileMockAdapter {
        fn capabilities(&self) -> &dyn ProviderCapabilities {
            &ReconcileMockCapabilities
        }
        fn platform(&self) -> TradingPlatform {
            TradingPlatform::AlpacaLive
        }
        fn provider_name(&self) -> &'static str {
            "reconcile-mock"
        }
        async fn get_account(&self) -> crate::error::GatewayResult<crate::models::Account> {
            Err(GatewayError::internal("mock"))
        }
        async fn submit_order(
            &self,
            _request: &ModelOrderRequest,
        ) -> crate::error::GatewayResult<crate::models::OrderHandle> {
            Err(GatewayError::internal("mock"))
        }
        async fn get_order(&self, order_id: &str) -> crate::error::GatewayResult<Order> {
            if self.error_order_ids.contains(order_id) {
                return Err(GatewayError::RateLimited {
                    retry_after_seconds: None,
                    reset_at: None,
                });
            }
            let orders = self.orders.lock().expect("lock poisoned");
            orders
                .get(order_id)
                .cloned()
                .ok_or(GatewayError::OrderNotFound {
                    id: order_id.to_string(),
                })
        }
        async fn get_orders(
            &self,
            _params: &OrderQueryParams,
        ) -> crate::error::GatewayResult<Vec<Order>> {
            if self.fail_get_orders {
                return Err(GatewayError::internal("mock get_orders failure"));
            }
            let orders = self.orders.lock().expect("lock poisoned");
            Ok(orders
                .values()
                .filter(|o| matches!(o.status, OrderStatus::Open | OrderStatus::PartiallyFilled))
                .cloned()
                .collect())
        }
        async fn get_order_history(
            &self,
            _params: &OrderQueryParams,
        ) -> crate::error::GatewayResult<Vec<Order>> {
            Ok(vec![])
        }
        async fn modify_order(
            &self,
            _order_id: &str,
            _request: &crate::models::ModifyOrderRequest,
        ) -> crate::error::GatewayResult<crate::models::ModifyOrderResult> {
            Err(GatewayError::internal("mock"))
        }
        async fn cancel_order(
            &self,
            _order_id: &str,
        ) -> crate::error::GatewayResult<crate::models::CancelOrderResult> {
            Err(GatewayError::internal("mock"))
        }
        async fn get_trades(
            &self,
            _params: &crate::models::TradeQueryParams,
        ) -> crate::error::GatewayResult<Vec<crate::models::Trade>> {
            Ok(vec![])
        }
        async fn get_positions(
            &self,
            _symbol: Option<&str>,
        ) -> crate::error::GatewayResult<Vec<Position>> {
            if self.fail_get_positions {
                return Err(GatewayError::internal("mock get_positions failure"));
            }
            let positions = self.positions.lock().expect("lock poisoned");
            Ok(positions.clone())
        }
        async fn get_position(&self, _position_id: &str) -> crate::error::GatewayResult<Position> {
            Err(GatewayError::internal("mock"))
        }
        async fn close_position(
            &self,
            _position_id: &str,
            _request: &crate::models::ClosePositionRequest,
        ) -> crate::error::GatewayResult<crate::models::OrderHandle> {
            Err(GatewayError::internal("mock"))
        }
        async fn get_quote(
            &self,
            _symbol: &str,
        ) -> crate::error::GatewayResult<crate::models::Quote> {
            Err(GatewayError::internal("mock"))
        }
        async fn get_bars(
            &self,
            _symbol: &str,
            _params: &crate::models::BarParams,
        ) -> crate::error::GatewayResult<Vec<crate::models::Bar>> {
            Ok(vec![])
        }
        async fn get_capabilities(&self) -> crate::error::GatewayResult<Capabilities> {
            Ok(Capabilities {
                supported_asset_classes: vec![],
                supported_order_types: vec![],
                position_mode: PositionMode::Netting,
                features: vec![],
                max_leverage: None,
                rate_limits: None,
            })
        }
        async fn get_connection_status(
            &self,
        ) -> crate::error::GatewayResult<crate::models::ConnectionStatus> {
            Err(GatewayError::internal("mock"))
        }
    }

    #[tokio::test]
    async fn test_reconcile_no_changes_during_disconnect() {
        let (router, mut rx) = create_test_router();

        let open_order = create_test_order("order-1", OrderStatus::Open, Decimal::ZERO);
        router.state_manager.upsert_order(&open_order);

        let provider_order = create_test_order("order-1", OrderStatus::Open, Decimal::ZERO);
        let adapter: Arc<dyn TradingAdapter> =
            Arc::new(ReconcileMockAdapter::new(vec![provider_order], vec![]));
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        router.reconcile_after_reconnect().await;

        let mut messages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            messages.push(msg);
        }

        let order_events: Vec<_> = messages
            .iter()
            .filter(|m| matches!(m, WsMessage::Order { .. }))
            .collect();
        assert!(
            order_events.is_empty(),
            "Expected no order events when nothing changed, got {:?}",
            order_events
        );

        let connected = messages.iter().any(|m| {
            matches!(
                m,
                WsMessage::Connection {
                    event: ConnectionEventType::Connected,
                    ..
                }
            )
        });
        assert!(connected, "Expected Connected event after reconciliation");
    }

    #[tokio::test]
    async fn test_reconcile_detects_fill_during_disconnect() {
        let (router, mut rx) = create_test_router();

        let open_order = create_test_order("order-1", OrderStatus::Open, Decimal::ZERO);
        router.state_manager.upsert_order(&open_order);

        let filled_order = create_test_order("order-1", OrderStatus::Filled, dec!(100));
        let adapter: Arc<dyn TradingAdapter> =
            Arc::new(ReconcileMockAdapter::new(vec![filled_order], vec![]));
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        router.reconcile_after_reconnect().await;

        let mut messages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            messages.push(msg);
        }

        let fill_event = messages.iter().find(|m| {
            matches!(
                m,
                WsMessage::Order {
                    event: OrderEventType::OrderFilled,
                    ..
                }
            )
        });
        assert!(
            fill_event.is_some(),
            "Expected OrderFilled event, got: {:?}",
            messages
        );
        if let Some(WsMessage::Order { order, event, .. }) = fill_event {
            assert_eq!(*event, OrderEventType::OrderFilled);
            assert_eq!(order.id, "order-1");
            assert_eq!(order.status, OrderStatus::Filled);
            assert_eq!(order.filled_quantity, dec!(100));
        }

        let fill_idx = messages.iter().position(|m| {
            matches!(
                m,
                WsMessage::Order {
                    event: OrderEventType::OrderFilled,
                    ..
                }
            )
        });
        let connected_idx = messages.iter().position(|m| {
            matches!(
                m,
                WsMessage::Connection {
                    event: ConnectionEventType::Connected,
                    ..
                }
            )
        });
        assert!(
            fill_idx < connected_idx,
            "Fill event should precede Connected event"
        );
    }

    #[tokio::test]
    async fn test_reconcile_detects_cancellation_during_disconnect() {
        let (router, mut rx) = create_test_router();

        let open_order = create_test_order("order-1", OrderStatus::Open, Decimal::ZERO);
        router.state_manager.upsert_order(&open_order);

        let cancelled_order = create_test_order("order-1", OrderStatus::Cancelled, Decimal::ZERO);
        let adapter: Arc<dyn TradingAdapter> =
            Arc::new(ReconcileMockAdapter::new(vec![cancelled_order], vec![]));
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        router.reconcile_after_reconnect().await;

        let mut messages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            messages.push(msg);
        }

        let cancel_event = messages.iter().find(|m| {
            matches!(
                m,
                WsMessage::Order {
                    event: OrderEventType::OrderCancelled,
                    ..
                }
            )
        });
        assert!(
            cancel_event.is_some(),
            "Expected OrderCancelled event, got: {:?}",
            messages
        );
        if let Some(WsMessage::Order { order, event, .. }) = cancel_event {
            assert_eq!(*event, OrderEventType::OrderCancelled);
            assert_eq!(order.id, "order-1");
            assert_eq!(order.status, OrderStatus::Cancelled);
        }
    }

    #[tokio::test]
    async fn test_reconcile_detects_partial_fill_progress() {
        let (router, mut rx) = create_test_router();

        let open_order = create_test_order("order-1", OrderStatus::Open, Decimal::ZERO);
        router.state_manager.upsert_order(&open_order);

        let partial_order = create_test_order("order-1", OrderStatus::PartiallyFilled, dec!(50));
        let adapter: Arc<dyn TradingAdapter> =
            Arc::new(ReconcileMockAdapter::new(vec![partial_order], vec![]));
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        router.reconcile_after_reconnect().await;

        let mut messages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            messages.push(msg);
        }

        let partial_event = messages.iter().find(|m| {
            matches!(
                m,
                WsMessage::Order {
                    event: OrderEventType::OrderPartiallyFilled,
                    ..
                }
            )
        });
        assert!(
            partial_event.is_some(),
            "Expected OrderPartiallyFilled event, got: {:?}",
            messages
        );
        if let Some(WsMessage::Order { order, event, .. }) = partial_event {
            assert_eq!(*event, OrderEventType::OrderPartiallyFilled);
            assert_eq!(order.id, "order-1");
            assert_eq!(order.status, OrderStatus::PartiallyFilled);
            assert_eq!(order.filled_quantity, dec!(50));
        }
    }

    #[tokio::test]
    async fn test_reconcile_syncs_state_with_provider() {
        let (router, _rx) = create_test_router();

        let old_order = create_test_order("old-order", OrderStatus::Open, Decimal::ZERO);
        router.state_manager.upsert_order(&old_order);

        let new_order = create_test_order("new-order", OrderStatus::Open, Decimal::ZERO);
        let adapter: Arc<dyn TradingAdapter> =
            Arc::new(ReconcileMockAdapter::new(vec![new_order], vec![]));
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        router.reconcile_after_reconnect().await;

        assert!(
            router.state_manager.get_order("new-order").is_some(),
            "New open order from provider should be in StateManager"
        );
        assert!(
            router.state_manager.get_order("old-order").is_none(),
            "Old order should be removed after state sync"
        );
    }

    #[tokio::test]
    async fn test_reconcile_handles_missing_order_at_provider() {
        let (router, mut rx) = create_test_router();

        let open_order = create_test_order("order-1", OrderStatus::Open, Decimal::ZERO);
        router.state_manager.upsert_order(&open_order);

        let adapter: Arc<dyn TradingAdapter> = Arc::new(ReconcileMockAdapter::new(vec![], vec![]));
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        router.reconcile_after_reconnect().await;

        let mut messages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            messages.push(msg);
        }

        let connected = messages.iter().any(|m| {
            matches!(
                m,
                WsMessage::Connection {
                    event: ConnectionEventType::Connected,
                    ..
                }
            )
        });
        assert!(
            connected,
            "Connected event should still be broadcast after errors"
        );
    }

    #[tokio::test]
    async fn test_reconcile_multiple_orders_changed() {
        let (router, mut rx) = create_test_router();

        for id in &["order-1", "order-2", "order-3"] {
            let order = create_test_order(id, OrderStatus::Open, Decimal::ZERO);
            router.state_manager.upsert_order(&order);
        }

        let filled = create_test_order("order-1", OrderStatus::Filled, dec!(100));
        let cancelled = create_test_order("order-2", OrderStatus::Cancelled, Decimal::ZERO);
        let still_open = create_test_order("order-3", OrderStatus::Open, Decimal::ZERO);

        let adapter: Arc<dyn TradingAdapter> = Arc::new(ReconcileMockAdapter::new(
            vec![filled, cancelled, still_open],
            vec![],
        ));
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        router.reconcile_after_reconnect().await;

        let mut messages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            messages.push(msg);
        }

        let has_fill = messages.iter().any(|m| {
            matches!(m, WsMessage::Order {
                event: OrderEventType::OrderFilled,
                order,
                ..
            } if order.id == "order-1")
        });
        assert!(has_fill, "Expected fill for order-1");

        let has_cancel = messages.iter().any(|m| {
            matches!(m, WsMessage::Order {
                event: OrderEventType::OrderCancelled,
                order,
                ..
            } if order.id == "order-2")
        });
        assert!(has_cancel, "Expected cancel for order-2");

        let has_order3_event = messages.iter().any(|m| {
            matches!(m, WsMessage::Order {
                order,
                ..
            } if order.id == "order-3")
        });
        assert!(
            !has_order3_event,
            "Should not have events for unchanged order-3"
        );

        assert_eq!(
            router.order_events_processed(),
            2,
            "Should have processed 2 order events (fill + cancel)"
        );
    }

    #[tokio::test]
    async fn test_fill_without_adapter_set_does_not_panic() {
        let (router, _rx) = create_test_router();

        let filled_order = create_test_order("order-1", OrderStatus::Filled, dec!(100));
        router
            .handle_order_event(OrderEventType::OrderFilled, &filled_order, None)
            .await;

        assert!(
            router.state_manager().get_order("order-1").is_none(),
            "Filled orders are removed from state"
        );
        assert_eq!(router.order_events_processed(), 1);
    }

    #[tokio::test]
    async fn test_set_adapter_twice_returns_error() {
        let (router, _rx) = create_test_router();
        let adapter: Arc<dyn TradingAdapter> = Arc::new(FailingAdapter);

        let first = router.set_adapter(Arc::clone(&adapter));
        assert!(first.is_ok(), "First set_adapter should succeed");

        let second = router.set_adapter(adapter);
        assert!(second.is_err(), "Second set_adapter should fail");
    }

    #[tokio::test]
    async fn test_reconcile_without_adapter_set_returns_early() {
        let (router, _rx) = create_test_router();

        let order = create_test_order("order-1", OrderStatus::Pending, dec!(0));
        router
            .handle_order_event(OrderEventType::OrderCreated, &order, None)
            .await;
        assert_eq!(router.order_events_processed(), 1);

        router.reconcile_after_reconnect().await;

        assert_eq!(
            router.order_events_processed(),
            1,
            "No additional events should be processed without adapter"
        );
    }

    #[tokio::test]
    async fn test_reconcile_provider_error_skips_order_and_continues() {
        let (router, mut rx) = create_test_router();

        let order1 = create_test_order("error-order", OrderStatus::Open, Decimal::ZERO);
        let order2 = create_test_order("fill-order", OrderStatus::Open, Decimal::ZERO);
        router.state_manager.upsert_order(&order1);
        router.state_manager.upsert_order(&order2);

        let filled_order = create_test_order("fill-order", OrderStatus::Filled, dec!(100));
        let adapter: Arc<dyn TradingAdapter> = Arc::new(ReconcileMockAdapter::new_with_errors(
            vec![filled_order],
            vec![],
            HashSet::from(["error-order".to_string()]),
        ));
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        router.reconcile_after_reconnect().await;

        let mut messages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            messages.push(msg);
        }

        let fill_event = messages.iter().find(|m| {
            matches!(m, WsMessage::Order {
                event: OrderEventType::OrderFilled,
                order,
                ..
            } if order.id == "fill-order")
        });
        assert!(
            fill_event.is_some(),
            "Expected OrderFilled for fill-order, got: {:?}",
            messages
        );

        let connected = messages.iter().any(|m| {
            matches!(
                m,
                WsMessage::Connection {
                    event: ConnectionEventType::Connected,
                    ..
                }
            )
        });
        assert!(
            connected,
            "Connected event should still be broadcast after provider errors"
        );

        assert_eq!(
            router.order_events_processed(),
            1,
            "Only the successful order query should generate an event"
        );
    }

    #[tokio::test]
    async fn test_reconcile_fill_routes_to_exit_handler_and_broadcasts_unprotected() {
        let state_manager = Arc::new(StateManager::new());
        let exit_config = ExitHandlerConfig {
            circuit_breaker_threshold: 1,
            retry_delays: vec![],
            ..ExitHandlerConfig::default()
        };
        let exit_handler = Arc::new(crate::exit_management::ExitHandler::new(
            TradingPlatform::AlpacaLive,
            exit_config,
        ));
        let (broadcaster, mut rx) = broadcast::channel(16);

        let router = EventRouter::new(
            Arc::clone(&state_manager),
            Arc::clone(&exit_handler) as Arc<dyn crate::exit_management::ExitHandling>,
            broadcaster,
            TradingPlatform::AlpacaLive,
        );

        let order_request = create_order_request_with_sl("BTCUSD", dec!(45000));
        exit_handler.register("order-1", &order_request).unwrap();

        let open_order = create_test_order("order-1", OrderStatus::Open, Decimal::ZERO);
        state_manager.upsert_order(&open_order);

        let filled_order = create_test_order("order-1", OrderStatus::Filled, dec!(10));
        let adapter: Arc<dyn TradingAdapter> =
            Arc::new(ReconcileMockAdapter::new(vec![filled_order], vec![]));
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        router.reconcile_after_reconnect().await;

        let mut messages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            messages.push(msg);
        }

        let fill_event = messages.iter().find(|m| {
            matches!(
                m,
                WsMessage::Order {
                    event: OrderEventType::OrderFilled,
                    ..
                }
            )
        });
        assert!(
            fill_event.is_some(),
            "Expected OrderFilled event during reconciliation, got: {:?}",
            messages
        );

        let unprotected = messages.iter().find(|m| {
            matches!(
                m,
                WsMessage::Error {
                    code: WsErrorCode::PositionUnprotected,
                    ..
                }
            )
        });
        assert!(
            unprotected.is_some(),
            "Expected PositionUnprotected when exit placement fails during reconciliation, got: {:?}",
            messages
        );

        if let WsMessage::Error { details, .. } = unprotected.unwrap() {
            let details = details.as_ref().expect("details should be present");
            assert_eq!(details["order_id"], "order-1");
            assert_eq!(details["symbol"], "BTCUSD");
            let failed_exits = details["failed_exits"]
                .as_array()
                .expect("failed_exits should be an array");
            assert!(
                !failed_exits.is_empty(),
                "failed_exits should contain at least one failed exit order"
            );
        }

        let unprotected_idx = messages.iter().position(|m| {
            matches!(
                m,
                WsMessage::Error {
                    code: WsErrorCode::PositionUnprotected,
                    ..
                }
            )
        });
        let fill_idx = messages.iter().position(|m| {
            matches!(
                m,
                WsMessage::Order {
                    event: OrderEventType::OrderFilled,
                    ..
                }
            )
        });
        let connected_idx = messages.iter().position(|m| {
            matches!(
                m,
                WsMessage::Connection {
                    event: ConnectionEventType::Connected,
                    ..
                }
            )
        });
        assert!(
            unprotected_idx < fill_idx,
            "PositionUnprotected should precede OrderFilled (exit handler fires before fill broadcast)"
        );
        assert!(
            fill_idx < connected_idx,
            "OrderFilled should precede Connected"
        );

        assert_eq!(
            router.fills_routed(),
            1,
            "Fill should have been routed to exit handler during reconciliation"
        );
    }

    #[tokio::test]
    async fn test_reconcile_get_orders_failure_skips_connected_broadcast() {
        let (router, mut rx) = create_test_router();

        let adapter: Arc<dyn TradingAdapter> =
            Arc::new(ReconcileMockAdapter::new(vec![], vec![]).with_get_orders_failure(true));
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        router.reconcile_after_reconnect().await;

        let mut messages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            messages.push(msg);
        }

        assert!(
            messages.is_empty(),
            "No events should be broadcast when get_orders() fails, got: {:?}",
            messages
        );
    }

    #[tokio::test]
    async fn test_reconcile_get_positions_failure_skips_connected_broadcast() {
        let (router, mut rx) = create_test_router();

        let adapter: Arc<dyn TradingAdapter> =
            Arc::new(ReconcileMockAdapter::new(vec![], vec![]).with_get_positions_failure(true));
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        router.reconcile_after_reconnect().await;

        let mut messages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            messages.push(msg);
        }

        assert!(
            messages.is_empty(),
            "No events should be broadcast when get_positions() fails, got: {:?}",
            messages
        );
    }

    #[tokio::test]
    async fn test_reconcile_step1_broadcasts_fill_but_step2_get_orders_failure_skips_connected() {
        let (router, mut rx) = create_test_router();

        let open_order = create_test_order("order-1", OrderStatus::Open, Decimal::ZERO);
        router.state_manager.upsert_order(&open_order);

        let filled_order = create_test_order("order-1", OrderStatus::Filled, dec!(100));
        let adapter: Arc<dyn TradingAdapter> = Arc::new(
            ReconcileMockAdapter::new(vec![filled_order], vec![]).with_get_orders_failure(true),
        );
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        router.reconcile_after_reconnect().await;

        let mut messages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            messages.push(msg);
        }

        let fill_event = messages.iter().find(|m| {
            matches!(
                m,
                WsMessage::Order {
                    event: OrderEventType::OrderFilled,
                    ..
                }
            )
        });
        assert!(
            fill_event.is_some(),
            "Expected OrderFilled from Step 1, got: {:?}",
            messages
        );
        if let Some(WsMessage::Order { order, event, .. }) = fill_event {
            assert_eq!(*event, OrderEventType::OrderFilled);
            assert_eq!(order.id, "order-1");
            assert_eq!(order.status, OrderStatus::Filled);
            assert_eq!(order.filled_quantity, dec!(100));
        }

        assert_eq!(
            messages.len(),
            1,
            "Expected exactly 1 broadcast (OrderFilled), got: {:?}",
            messages
        );
    }

    #[tokio::test]
    async fn test_reconcile_step1_broadcasts_fill_but_step2_get_positions_failure_skips_connected()
    {
        let (router, mut rx) = create_test_router();

        let open_order = create_test_order("order-1", OrderStatus::Open, Decimal::ZERO);
        router.state_manager.upsert_order(&open_order);

        let filled_order = create_test_order("order-1", OrderStatus::Filled, dec!(100));
        let adapter: Arc<dyn TradingAdapter> = Arc::new(
            ReconcileMockAdapter::new(vec![filled_order], vec![]).with_get_positions_failure(true),
        );
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        router.reconcile_after_reconnect().await;

        let mut messages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            messages.push(msg);
        }

        let fill_event = messages.iter().find(|m| {
            matches!(
                m,
                WsMessage::Order {
                    event: OrderEventType::OrderFilled,
                    ..
                }
            )
        });
        assert!(
            fill_event.is_some(),
            "Expected OrderFilled from Step 1, got: {:?}",
            messages
        );
        if let Some(WsMessage::Order { order, event, .. }) = fill_event {
            assert_eq!(*event, OrderEventType::OrderFilled);
            assert_eq!(order.id, "order-1");
            assert_eq!(order.status, OrderStatus::Filled);
            assert_eq!(order.filled_quantity, dec!(100));
        }

        assert_eq!(
            messages.len(),
            1,
            "Expected exactly 1 broadcast (OrderFilled), got: {:?}",
            messages
        );
    }

    #[tokio::test]
    async fn test_position_unprotected_with_no_receivers_increments_dropped_counter() {
        let (router, exit_handler, rx) = create_test_router_with_exit_handler();

        let adapter: Arc<dyn TradingAdapter> = Arc::new(FailingAdapter);
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        let order_request = create_order_request_with_sl("BTCUSD", dec!(45000));
        exit_handler.register("order-1", &order_request).unwrap();

        drop(rx);

        assert_eq!(router.critical_notifications_dropped(), 0);

        let filled_order = create_test_order("order-1", OrderStatus::Filled, dec!(10));
        router
            .handle_order_event(OrderEventType::OrderFilled, &filled_order, None)
            .await;

        assert_eq!(
            router.critical_notifications_dropped(),
            1,
            "Should increment dropped counter when no receivers for PositionUnprotected"
        );
    }

    #[tokio::test]
    async fn test_position_unprotected_with_receivers_does_not_increment_dropped_counter() {
        let (router, exit_handler, _rx) = create_test_router_with_exit_handler();

        let adapter: Arc<dyn TradingAdapter> = Arc::new(FailingAdapter);
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        let order_request = create_order_request_with_sl("BTCUSD", dec!(45000));
        exit_handler.register("order-1", &order_request).unwrap();

        let filled_order = create_test_order("order-1", OrderStatus::Filled, dec!(10));
        router
            .handle_order_event(OrderEventType::OrderFilled, &filled_order, None)
            .await;

        assert_eq!(
            router.critical_notifications_dropped(),
            0,
            "Should NOT increment dropped counter when receivers exist"
        );
    }

    use crate::exit_management::ExitLegType;

    #[tokio::test]
    async fn test_rebroadcast_unprotected_positions_broadcasts_for_failed_entries() {
        let (router, mut rx) = create_test_router();

        let failed_entries = vec![FailedExitInfo {
            primary_order_id: "order-1".to_string(),
            symbol: "BTCUSD".to_string(),
            order_type: ExitLegType::StopLoss,
            error: "Connection refused".to_string(),
            failed_at: Utc::now(),
            actual_order_ids: vec![],
        }];

        router
            .rebroadcast_unprotected_positions(&failed_entries)
            .await;

        let msg = rx.try_recv().expect("Expected a broadcast message");
        match msg {
            WsMessage::Error {
                code,
                message,
                details,
                ..
            } => {
                assert_eq!(code, WsErrorCode::PositionUnprotected);
                assert!(
                    message.contains("unprotected"),
                    "Message should mention 'unprotected': {message}"
                );
                let details = details.expect("details should be present");
                assert_eq!(details["order_id"], "order-1");
                assert_eq!(details["symbol"], "BTCUSD");
            }
            _ => panic!("Expected Error message, got {:?}", msg),
        }
    }

    #[tokio::test]
    async fn test_rebroadcast_unprotected_positions_no_broadcast_when_empty() {
        let (router, mut rx) = create_test_router();

        router.rebroadcast_unprotected_positions(&[]).await;

        assert!(
            rx.try_recv().is_err(),
            "Should not broadcast when no failed entries"
        );
    }

    #[tokio::test]
    async fn test_rebroadcast_unprotected_positions_groups_by_primary_order() {
        let (router, mut rx) = create_test_router();

        let failed_entries = vec![
            FailedExitInfo {
                primary_order_id: "order-1".to_string(),
                symbol: "BTCUSD".to_string(),
                order_type: ExitLegType::StopLoss,
                error: "Connection refused".to_string(),
                failed_at: Utc::now(),
                actual_order_ids: vec![],
            },
            FailedExitInfo {
                primary_order_id: "order-1".to_string(),
                symbol: "BTCUSD".to_string(),
                order_type: ExitLegType::TakeProfit,
                error: "Connection refused".to_string(),
                failed_at: Utc::now(),
                actual_order_ids: vec![],
            },
        ];

        router
            .rebroadcast_unprotected_positions(&failed_entries)
            .await;

        let msg = rx.try_recv().expect("Expected one broadcast");
        assert!(
            rx.try_recv().is_err(),
            "Should have only one broadcast for same primary order"
        );

        if let WsMessage::Error { details, .. } = msg {
            let details = details.expect("details should be present");
            let failed_exits = details["failed_exits"]
                .as_array()
                .expect("failed_exits should be an array");
            assert_eq!(
                failed_exits.len(),
                2,
                "Should include both SL and TP failures"
            );
        }
    }

    #[tokio::test]
    async fn test_rebroadcast_unprotected_positions_includes_actual_order_ids() {
        let (router, mut rx) = create_test_router();

        let failed_entries = vec![FailedExitInfo {
            primary_order_id: "order-1".to_string(),
            symbol: "BTCUSD".to_string(),
            order_type: ExitLegType::StopLoss,
            error: "Placement timeout".to_string(),
            failed_at: Utc::now(),
            actual_order_ids: vec!["live-order-abc".to_string(), "live-order-def".to_string()],
        }];

        router
            .rebroadcast_unprotected_positions(&failed_entries)
            .await;

        let msg = rx.try_recv().expect("Expected a broadcast message");
        match msg {
            WsMessage::Error { details, .. } => {
                let details = details.expect("details should be present");
                let failed_exits = details["failed_exits"]
                    .as_array()
                    .expect("failed_exits should be an array");
                assert_eq!(failed_exits.len(), 1);

                let exit = &failed_exits[0];
                let order_ids = exit["actual_order_ids"]
                    .as_array()
                    .expect("actual_order_ids should be an array");
                assert_eq!(order_ids.len(), 2);
                assert_eq!(order_ids[0], "live-order-abc");
                assert_eq!(order_ids[1], "live-order-def");
            }
            _ => panic!("Expected Error message, got {:?}", msg),
        }
    }

    #[tokio::test]
    async fn test_reconcile_rebroadcasts_failed_exits_on_reconnect() {
        let state_manager = Arc::new(StateManager::new());
        let exit_config = ExitHandlerConfig {
            circuit_breaker_threshold: 100,
            retry_delays: vec![],
            ..ExitHandlerConfig::default()
        };
        let exit_handler = Arc::new(crate::exit_management::ExitHandler::new(
            TradingPlatform::AlpacaLive,
            exit_config,
        ));
        let (broadcaster, mut rx) = broadcast::channel(32);

        let router = EventRouter::new(
            Arc::clone(&state_manager),
            Arc::clone(&exit_handler) as Arc<dyn crate::exit_management::ExitHandling>,
            broadcaster,
            TradingPlatform::AlpacaLive,
        );

        let order_request = create_order_request_with_sl("BTCUSD", dec!(45000));
        exit_handler.register("order-1", &order_request).unwrap();

        let adapter: Arc<dyn TradingAdapter> = Arc::new(FailingAdapter);
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        let filled_order = create_test_order("order-1", OrderStatus::Filled, dec!(10));
        router
            .handle_order_event(OrderEventType::OrderFilled, &filled_order, None)
            .await;

        while rx.try_recv().is_ok() {}

        router.reconcile_after_reconnect().await;

        let mut messages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            messages.push(msg);
        }

        let unprotected = messages.iter().find(|msg| {
            matches!(
                msg,
                WsMessage::Error {
                    code: WsErrorCode::PositionUnprotected,
                    ..
                }
            )
        });

        assert!(
            unprotected.is_some(),
            "Expected PositionUnprotected re-broadcast during reconciliation, got: {:?}",
            messages
        );

        if let Some(WsMessage::Error {
            message, details, ..
        }) = unprotected
        {
            assert!(
                message.contains("unprotected"),
                "Message should mention 'unprotected': {message}"
            );
            let details = details.as_ref().expect("details should be present");
            assert_eq!(details["order_id"], "order-1");
            assert_eq!(details["symbol"], "BTCUSD");
        }

        let connected = messages.iter().any(|m| {
            matches!(
                m,
                WsMessage::Connection {
                    event: ConnectionEventType::Connected,
                    ..
                }
            )
        });
        assert!(
            connected,
            "Connected event should still be broadcast after reconciliation"
        );

        let unprotected_idx = messages.iter().position(|m| {
            matches!(
                m,
                WsMessage::Error {
                    code: WsErrorCode::PositionUnprotected,
                    ..
                }
            )
        });
        let connected_idx = messages.iter().position(|m| {
            matches!(
                m,
                WsMessage::Connection {
                    event: ConnectionEventType::Connected,
                    ..
                }
            )
        });
        assert!(
            unprotected_idx < connected_idx,
            "PositionUnprotected should precede Connected during reconciliation"
        );
    }

    #[tokio::test]
    async fn test_reconcile_clears_failed_entries_after_rebroadcast() {
        let state_manager = Arc::new(StateManager::new());
        let exit_config = ExitHandlerConfig {
            circuit_breaker_threshold: 100,
            retry_delays: vec![],
            ..ExitHandlerConfig::default()
        };
        let exit_handler = Arc::new(crate::exit_management::ExitHandler::new(
            TradingPlatform::AlpacaLive,
            exit_config,
        ));
        let (broadcaster, mut rx) = broadcast::channel(32);

        let router = EventRouter::new(
            Arc::clone(&state_manager),
            Arc::clone(&exit_handler) as Arc<dyn crate::exit_management::ExitHandling>,
            broadcaster,
            TradingPlatform::AlpacaLive,
        );

        let order_request = create_order_request_with_sl("BTCUSD", dec!(45000));
        exit_handler.register("order-1", &order_request).unwrap();

        let adapter: Arc<dyn TradingAdapter> = Arc::new(FailingAdapter);
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        let filled_order = create_test_order("order-1", OrderStatus::Filled, dec!(10));
        router
            .handle_order_event(OrderEventType::OrderFilled, &filled_order, None)
            .await;

        while rx.try_recv().is_ok() {}

        assert!(
            !exit_handler.get_failed_entries().is_empty(),
            "Failed entry should exist before reconciliation"
        );

        router.reconcile_after_reconnect().await;

        while let Ok(_msg) = rx.try_recv() {}

        assert!(
            exit_handler.get_failed_entries().is_empty(),
            "Failed entries should be cleared after reconciliation rebroadcast"
        );
    }

    #[tokio::test]
    async fn test_broadcast_unprotected_includes_actual_order_ids_empty_for_failed() {
        let (router, mut rx) = create_test_router();
        let order = create_test_order("order-1", OrderStatus::Filled, dec!(100));

        let results = vec![PlacementResult::failed(
            "sl-placeholder-1".to_string(),
            crate::exit_management::ExitLegType::StopLoss,
            "Connection refused".to_string(),
            3,
        )];

        router
            .broadcast_unprotected_position_if_needed(&order.id, &order.symbol, &results)
            .await;

        let msg = rx.try_recv().expect("Expected a broadcast message");
        match msg {
            WsMessage::Error { code, details, .. } => {
                assert_eq!(code, WsErrorCode::PositionUnprotected);
                let details = details.expect("details should be present");
                let failed_exits = details["failed_exits"]
                    .as_array()
                    .expect("failed_exits should be an array");
                assert_eq!(failed_exits.len(), 1);

                let exit = &failed_exits[0];
                let order_ids = exit["actual_order_ids"]
                    .as_array()
                    .expect("actual_order_ids should be an array");
                assert!(
                    order_ids.is_empty(),
                    "Initial broadcast should have empty actual_order_ids"
                );
            }
            _ => panic!("Expected Error message, got {:?}", msg),
        }
    }

    #[tokio::test]
    async fn test_broadcast_unprotected_includes_actual_order_ids_empty_for_deferred() {
        let (router, mut rx) = create_test_router();
        let order = create_test_order("order-2", OrderStatus::Filled, dec!(100));

        let results = vec![PlacementResult {
            placeholder_id: "tp-placeholder-1".to_string(),
            order_type: crate::exit_management::ExitLegType::TakeProfit,
            outcome: PlacementOutcome::Deferred {
                reason: "Circuit breaker open — exit placement suspended".to_string(),
            },
        }];

        router
            .broadcast_unprotected_position_if_needed(&order.id, &order.symbol, &results)
            .await;

        let msg = rx.try_recv().expect("Expected a broadcast message");
        match msg {
            WsMessage::Error { code, details, .. } => {
                assert_eq!(code, WsErrorCode::PositionUnprotected);
                let details = details.expect("details should be present");
                let failed_exits = details["failed_exits"]
                    .as_array()
                    .expect("failed_exits should be an array");
                assert_eq!(failed_exits.len(), 1);

                let exit = &failed_exits[0];
                let order_ids = exit["actual_order_ids"]
                    .as_array()
                    .expect("actual_order_ids should be an array");
                assert!(
                    order_ids.is_empty(),
                    "Initial broadcast should have empty actual_order_ids for deferred exit"
                );
            }
            _ => panic!("Expected Error message, got {:?}", msg),
        }
    }

    #[tokio::test]
    async fn test_oco_double_exit_detected_and_broadcast() {
        let (router, mut rx) = create_test_router();
        let adapter: Arc<dyn TradingAdapter> = Arc::new(FailingAdapter);
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        // Set up OCO group: SL and TP linked together
        let mut sl_order = create_test_order("sl-1", OrderStatus::Open, Decimal::ZERO);
        sl_order.oco_group_id = Some("oco-group-1".to_string());
        sl_order.side = Side::Sell;
        router.state_manager.upsert_order(&sl_order);
        router.state_manager.add_to_oco_group("sl-1", "oco-group-1");

        let mut tp_order = create_test_order("tp-1", OrderStatus::Open, Decimal::ZERO);
        tp_order.oco_group_id = Some("oco-group-1".to_string());
        tp_order.side = Side::Sell;
        router.state_manager.upsert_order(&tp_order);
        router.state_manager.add_to_oco_group("tp-1", "oco-group-1");

        // First fill: SL fills — should cancel TP (may fail, that's ok)
        let mut sl_filled = create_test_order("sl-1", OrderStatus::Filled, dec!(100));
        sl_filled.oco_group_id = Some("oco-group-1".to_string());
        sl_filled.side = Side::Sell;
        router
            .handle_order_event(OrderEventType::OrderFilled, &sl_filled, None)
            .await;

        // Drain messages from first fill
        while rx.try_recv().is_ok() {}

        // Second fill: TP also fills — should trigger double-exit detection
        let mut tp_filled = create_test_order("tp-1", OrderStatus::Filled, dec!(100));
        tp_filled.oco_group_id = Some("oco-group-1".to_string());
        tp_filled.side = Side::Sell;
        router
            .handle_order_event(OrderEventType::OrderFilled, &tp_filled, None)
            .await;

        // Collect all messages from second fill
        let mut messages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            messages.push(msg);
        }

        let double_exit = messages.iter().find(|msg| {
            matches!(
                msg,
                WsMessage::Error {
                    code: WsErrorCode::OcoDoubleExit,
                    ..
                }
            )
        });

        assert!(
            double_exit.is_some(),
            "Expected OcoDoubleExit error broadcast, got messages: {messages:?}"
        );

        if let WsMessage::Error {
            code,
            message,
            details,
            ..
        } = double_exit.unwrap()
        {
            assert_eq!(*code, WsErrorCode::OcoDoubleExit);
            assert!(
                message.contains("double-exit"),
                "Message should mention 'double-exit': {message}"
            );
            let details = details.as_ref().expect("details should be present");
            assert_eq!(details["oco_group_id"], "oco-group-1");
            assert_eq!(details["symbol"], "BTCUSD");
            assert_eq!(details["first_fill"]["order_id"], "sl-1");
            assert_eq!(details["second_fill"]["order_id"], "tp-1");
        }
    }

    #[tokio::test]
    async fn test_oco_single_fill_no_double_exit_alert() {
        let (router, mut rx) = create_test_router();
        let adapter: Arc<dyn TradingAdapter> = Arc::new(FailingAdapter);
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        // Set up OCO group
        let mut sl_order = create_test_order("sl-1", OrderStatus::Open, Decimal::ZERO);
        sl_order.oco_group_id = Some("oco-group-1".to_string());
        router.state_manager.upsert_order(&sl_order);
        router.state_manager.add_to_oco_group("sl-1", "oco-group-1");

        let mut tp_order = create_test_order("tp-1", OrderStatus::Open, Decimal::ZERO);
        tp_order.oco_group_id = Some("oco-group-1".to_string());
        router.state_manager.upsert_order(&tp_order);
        router.state_manager.add_to_oco_group("tp-1", "oco-group-1");

        // Only one fill: SL fills
        let mut sl_filled = create_test_order("sl-1", OrderStatus::Filled, dec!(100));
        sl_filled.oco_group_id = Some("oco-group-1".to_string());
        router
            .handle_order_event(OrderEventType::OrderFilled, &sl_filled, None)
            .await;

        // Verify no OcoDoubleExit message
        let mut messages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            messages.push(msg);
        }

        let double_exit = messages.iter().any(|msg| {
            matches!(
                msg,
                WsMessage::Error {
                    code: WsErrorCode::OcoDoubleExit,
                    ..
                }
            )
        });

        assert!(
            !double_exit,
            "Should NOT broadcast OcoDoubleExit for a single fill"
        );
    }

    #[tokio::test]
    async fn test_non_oco_fill_no_tracking() {
        let (router, mut rx) = create_test_router();
        let adapter: Arc<dyn TradingAdapter> = Arc::new(FailingAdapter);
        assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());

        // Order without OCO group
        let order = create_test_order("order-1", OrderStatus::Filled, dec!(100));
        router
            .handle_order_event(OrderEventType::OrderFilled, &order, None)
            .await;

        let mut messages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            messages.push(msg);
        }

        let double_exit = messages.iter().any(|msg| {
            matches!(
                msg,
                WsMessage::Error {
                    code: WsErrorCode::OcoDoubleExit,
                    ..
                }
            )
        });

        assert!(
            !double_exit,
            "Should NOT broadcast OcoDoubleExit for non-OCO orders"
        );
    }
}
