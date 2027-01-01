//! State Manager for per-adapter order and position caching.
//!
//! The State Manager maintains an in-memory cache of open orders and positions
//! for internal use by the Exit Handler and adapter logic. It is NOT used for
//! REST responses - those always query the provider directly.
//!
//! # Key Principles
//!
//! - **Provider is source of truth**: State Manager is cache only
//! - **Used for internal operations**: Exit Handler queries, OCO group correlation
//! - **Concurrent access**: Uses `DashMap` for lock-free operations
//! - **Sync on connect**: Full state rebuilt from provider on connect/reconnect
//!
//! # Example
//!
//! ```ignore
//! use tektii_gateway_core::state::StateManager;
//! use tektii_gateway_core::models::{Order, Position};
//!
//! let state = StateManager::new();
//!
//! // Sync from provider on connect
//! state.sync_from_provider(orders, positions);
//!
//! // Update on events
//! state.upsert_order(&order);
//! state.update_order_fill("order-1", dec!(50), OrderStatus::PartiallyFilled);
//!
//! // Query for Exit Handler
//! let order = state.get_order("order-1");
//! ```

use crate::models::{
    Order, OrderRequest, OrderStatus, Position, PositionSide, Side, same_symbol, symbol_key,
};
use dashmap::{DashMap, DashSet};
use rust_decimal::Decimal;
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

/// How many ended orders keep their counted fill, so that a repeated fill event is
/// not counted again. More than the fills that can wait to be counted.
const ENDED_ORDERS_KEPT: usize = 1024;

/// Minimal order data for internal cache operations (exit tracking, OCO grouping).
#[derive(Debug, Clone)]
pub struct CachedOrder {
    pub order_id: String,
    pub symbol: String,
    pub side: Side,
    pub quantity: Decimal,
    pub filled_quantity: Decimal,
    pub status: OrderStatus,
    pub position_id: Option<String>,
    pub oco_group_id: Option<String>,
    /// Another order took its place when it was modified.
    pub replaced: bool,
    /// Known only from its submit: neither an event nor the provider's list has named it.
    pub only_submitted: bool,
}

#[derive(Debug, Clone)]
pub struct CachedPosition {
    pub position_id: String,
    pub symbol: String,
    pub side: PositionSide,
    pub quantity: Decimal,
}

/// Record of the first exit fill in an OCO group, used for double-exit detection.
#[derive(Debug, Clone)]
pub struct OcoFillRecord {
    pub first_filled_order_id: String,
    pub first_filled_qty: Decimal,
    pub symbol: String,
    pub side: Side,
    /// The next join number at the time. The orders of the group with a lower one are
    /// those it filled for, whether or not they had ended.
    next_join: u64,
}

/// A position as its fills add up.
struct FilledPosition {
    symbol: String,
    /// Negative when short.
    size: Decimal,
}

/// How much of an order's fills has been counted.
#[derive(Default)]
struct CountedFill {
    filled: Decimal,
    /// The part that opened or added to a position. The rest closed one.
    opened: Decimal,
}

/// Cache for Exit Handler and adapter operations. Provider is always source of truth.
pub struct StateManager {
    orders: DashMap<String, CachedOrder>,
    positions: DashMap<String, CachedPosition>,
    /// For netting mode - one position per symbol, by its [`symbol_key`]
    position_by_symbol: DashMap<String, String>,
    oco_groups: DashMap<String, HashSet<String>>,
    /// The group each order was submitted with, kept once the order has ended.
    submitted_oco_groups: DashMap<String, String>,
    /// The number from [`Self::take_oco_join`] of each order that joined an OCO group.
    oco_joins: DashMap<String, u64>,
    next_oco_join: AtomicU64,
    /// Tracks first exit fill per OCO group for double-exit detection.
    oco_fills: DashMap<String, OcoFillRecord>,
    /// Orders of an OCO group that filled, were rejected or were replaced.
    ended_oco_orders: DashSet<String>,
    /// Orders that a modify put in an OCO group, with the order each is to replace.
    oco_replacements: DashMap<String, String>,
    /// How much of each order's filled total is already counted into a position.
    counted_fills: DashMap<String, CountedFill>,
    /// Ended orders still in `counted_fills`, oldest first.
    ended_orders: Mutex<VecDeque<String>>,
    /// How many times the provider's stream has come up. Changed under `ended_orders`.
    connections: AtomicU64,
    /// Open positions by id, as their fills add up. Kept apart from `positions`,
    /// where the provider's own report may already include a fill that is still to
    /// be counted.
    filled_positions: DashMap<String, FilledPosition>,
}

impl StateManager {
    #[must_use]
    pub fn new() -> Self {
        Self {
            orders: DashMap::new(),
            positions: DashMap::new(),
            position_by_symbol: DashMap::new(),
            oco_groups: DashMap::new(),
            submitted_oco_groups: DashMap::new(),
            oco_joins: DashMap::new(),
            next_oco_join: AtomicU64::new(0),
            oco_fills: DashMap::new(),
            ended_oco_orders: DashSet::new(),
            oco_replacements: DashMap::new(),
            counted_fills: DashMap::new(),
            ended_orders: Mutex::new(VecDeque::new()),
            connections: AtomicU64::new(0),
            filled_positions: DashMap::new(),
        }
    }

    /// Replace what is cached with provider data (on reconnect).
    ///
    /// An order that the provider does not list is kept: one that the reconciliation
    /// found to have ended is already removed, and any other still has to be looked up
    /// or to get its event. Exit order tracking is NOT preserved - that's handled
    /// separately by the Exit Handler. OCO groups are kept, as providers do not store
    /// them: one that lists an order without its group has not ended the group. So are
    /// the fills of a group that still has an order to cancel or to fill.
    pub fn sync_from_provider(&self, orders: Vec<Order>, positions: Vec<Position>) {
        self.positions.clear();
        self.position_by_symbol.clear();
        self.oco_fills
            .retain(|group_id, _| !self.get_oco_siblings(group_id, "").is_empty());
        self.filled_positions.clear();
        self.load_from_provider(orders, positions);
    }

    /// Stop tracking an order without knowing how it ended.
    pub fn forget_order(&self, order_id: &str) {
        self.orders.remove(order_id);
    }

    /// Track orders again that were taken to have ended.
    pub fn track_again(&self, orders: Vec<CachedOrder>) {
        for order in orders {
            self.orders.entry(order.order_id.clone()).or_insert(order);
        }
    }

    /// Add provider data to what is cached (on the first connection).
    ///
    /// Nothing is cleared: a strategy can place orders before the gateway connects,
    /// and their OCO groups are only known here.
    pub fn load_from_provider(&self, orders: Vec<Order>, positions: Vec<Position>) {
        for order in orders {
            self.upsert_order(&order);
            // The provider's positions already include these fills. What one not
            // counted before did to them is unknown, so it is taken to have opened.
            let new = self.count_fill(&order);
            self.count_opened(&order.id, new);
        }
        for position in positions {
            self.upsert_position(&position);
            let size = match position.side {
                PositionSide::Long => position.quantity,
                PositionSide::Short => -position.quantity,
            };
            let symbol = position.symbol;
            self.filled_positions
                .insert(position.id, FilledPosition { symbol, size });
        }
    }

    /// Count an order's fill, returning the part not counted before.
    ///
    /// Providers report the order's running filled total, not the size of each fill.
    pub fn count_fill(&self, order: &Order) -> Decimal {
        let mut counted = self.counted_fills.entry(order.id.clone()).or_default();
        let new = (order.filled_quantity - counted.filled).max(Decimal::ZERO);
        counted.filled += new;
        new
    }

    /// Record how much of an order's counted fill opened or added to a position.
    pub fn count_opened(&self, order_id: &str, quantity: Decimal) {
        if let Some(mut counted) = self.counted_fills.get_mut(order_id) {
            counted.opened += quantity;
        }
    }

    /// How much of an order's fills opened or added to a position, when it is known
    /// that not all of it did.
    #[must_use]
    pub fn opened_if_less_than_filled(&self, order: &Order) -> Option<Decimal> {
        let counted = self.counted_fills.get(&order.id)?;
        let all_counted = counted.filled >= order.filled_quantity;
        (all_counted && counted.opened < counted.filled).then_some(counted.opened)
    }

    /// The id and signed size of each open position in a symbol, as its fills add up.
    #[must_use]
    pub fn filled_positions(&self, symbol: &str) -> Vec<(String, Decimal)> {
        self.filled_positions
            .iter()
            .filter(|position| same_symbol(&position.symbol, symbol))
            .map(|position| (position.key().clone(), position.size))
            .collect()
    }

    /// The id of the position a fill changed, for a fill that names none.
    ///
    /// That is the only position tracked for the symbol or, of several, the only one
    /// on the side the fill closes. `None` when more than one fits: a wrong guess
    /// would cancel exits that are still needed.
    #[must_use]
    pub fn position_of_unnamed_fill(&self, order: &Order) -> Option<String> {
        let tracked = self.filled_positions(&order.symbol);
        match tracked.as_slice() {
            [] => Some(format!("{}_position", order.symbol)),
            [(id, _)] => Some(id.clone()),
            _ => {
                let mut closable = tracked
                    .into_iter()
                    .filter(|(_, size)| size.is_sign_negative() == (order.side == Side::Buy));
                let (id, _) = closable.next()?;
                closable.next().is_none().then_some(id)
            }
        }
    }

    /// Add a signed change to a position, returning its signed size before and after.
    pub fn add_to_filled_position(
        &self,
        position_id: &str,
        symbol: &str,
        change: Decimal,
    ) -> (Decimal, Decimal) {
        let before = self
            .filled_positions
            .get(position_id)
            .map_or(Decimal::ZERO, |position| position.size);
        let after = before + change;
        if after.is_zero() {
            self.filled_positions.remove(position_id);
        } else {
            let position = FilledPosition {
                symbol: symbol.to_string(),
                size: after,
            };
            self.filled_positions
                .insert(position_id.to_string(), position);
        }
        (before, after)
    }

    /// Forget an ended order's counted fill once enough others have ended after it.
    fn retire_counted_fill(&self, order_id: &str) {
        let mut ended = self
            .ended_orders
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        ended.push_back(order_id.to_string());
        if ended.len() > ENDED_ORDERS_KEPT
            && let Some(oldest) = ended.pop_front()
        {
            self.counted_fills.remove(&oldest);
        }
    }

    /// Insert or update an order.
    ///
    /// If the order's `oco_group_id` has changed from a previous upsert,
    /// the old group index will be cleaned up automatically. An order without one keeps
    /// the group it was submitted with, as providers often leave it out.
    ///
    /// Uses atomic insert to avoid TOCTOU race conditions.
    pub fn upsert_order(&self, order: &Order) {
        let oco_group_id = order
            .oco_group_id
            .clone()
            .or_else(|| self.submitted_oco_group_id(&order.id));
        let cached = CachedOrder {
            order_id: order.id.clone(),
            symbol: order.symbol.clone(),
            side: order.side,
            quantity: order.quantity,
            filled_quantity: order.filled_quantity,
            status: order.status,
            position_id: order.position_id.clone(),
            oco_group_id: oco_group_id.clone(),
            replaced: false,
            only_submitted: false,
        };

        // Atomic insert-and-return-old eliminates the TOCTOU race with a get-then-insert.
        let old_cached = self.orders.insert(order.id.clone(), cached);

        if let Some(ref old) = old_cached
            && old.oco_group_id != oco_group_id
            && let Some(ref old_group_id) = old.oco_group_id
            && let Some(mut orders) = self.oco_groups.get_mut(old_group_id)
        {
            orders.remove(&order.id);
            if orders.is_empty() {
                drop(orders);
                self.oco_groups.remove(old_group_id);
            }
        }

        if let Some(group_id) = oco_group_id {
            self.note_oco_join(&order.id, self.take_oco_join());
            self.oco_groups
                .entry(group_id)
                .or_default()
                .insert(order.id.clone());
        }
    }

    /// How many times the provider's stream has come up, to be read before a submit for
    /// [`Self::track_submitted_order`].
    #[must_use]
    pub fn connections(&self) -> u64 {
        self.connections.load(Ordering::SeqCst)
    }

    /// Note that the stream is up for the first time, and forget the orders submitted
    /// before.
    ///
    /// None of them is looked up now, and one that has filled has no event to come. Kept,
    /// its fill would be found after a later reconnect, and its exits placed for a
    /// position that may have closed long before. Their OCO groups are kept.
    pub fn start_first_connection(&self) {
        let _ended = self
            .ended_orders
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.connections.fetch_add(1, Ordering::SeqCst);
        self.orders.retain(|_, order| !order.only_submitted);
    }

    /// Note that the stream is back, and return the orders to look up.
    #[must_use]
    pub fn start_reconnection(&self) -> Vec<String> {
        let _ended = self
            .ended_orders
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.connections.fetch_add(1, Ordering::SeqCst);
        self.get_all_order_ids()
    }

    /// Track an order that the provider has just accepted.
    ///
    /// `connections` is [`Self::connections`] from before the submit. If the stream has
    /// come up since, the lookup that would find a missed fill of this order is over, so
    /// it is not tracked, for the reason given at [`Self::start_first_connection`].
    ///
    /// Its events can come first, so an order already tracked or ended is left alone,
    /// and a fill already counted is kept. The status is `Open` whatever the provider
    /// answered: a lookup reports only a change, and no event has told of one yet.
    pub fn track_submitted_order(&self, order_id: &str, request: &OrderRequest, connections: u64) {
        // Held to the end: `remove_order` notes an order as ended before it removes it.
        let ended = self
            .ended_orders
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.connections() != connections || ended.iter().any(|id| id == order_id) {
            return;
        }
        let filled_quantity = self
            .counted_fills
            .get(order_id)
            .map_or(Decimal::ZERO, |counted| counted.filled);
        self.orders
            .entry(order_id.to_string())
            .or_insert_with(|| CachedOrder {
                order_id: order_id.to_string(),
                symbol: request.symbol.clone(),
                side: request.side,
                quantity: request.quantity,
                filled_quantity,
                status: OrderStatus::Open,
                position_id: request.position_id.clone(),
                oco_group_id: self.submitted_oco_group_id(order_id),
                replaced: false,
                only_submitted: true,
            });
    }

    /// Note that the provider reports a tracked order as replaced by another.
    ///
    /// Its status then reads as cancelled, although what was ordered is still working.
    /// For its OCO group it has ended, as it can no longer fill.
    pub fn mark_replaced(&self, order_id: &str) {
        if self.submitted_oco_group_id(order_id).is_some() {
            self.end_oco_order(order_id);
        }
        if let Some(mut entry) = self.orders.get_mut(order_id) {
            entry.replaced = true;
        }
    }

    /// Update order on fill event.
    ///
    /// Note: Does not validate that `filled_qty` <= quantity.
    /// Provider is source of truth for all quantities.
    #[must_use]
    pub fn update_order_fill(
        &self,
        order_id: &str,
        filled_qty: Decimal,
        status: OrderStatus,
    ) -> bool {
        if let Some(mut entry) = self.orders.get_mut(order_id) {
            entry.filled_quantity = filled_qty;
            entry.status = status;
            true
        } else {
            false
        }
    }

    /// Remove order (cancelled, filled, expired).
    #[must_use]
    pub fn remove_order(&self, order_id: &str) -> bool {
        self.retire_counted_fill(order_id);

        let removed = self.orders.remove(order_id).map(|(_, order)| order);
        let was_cached = removed.is_some();

        // A sync drops an order that the provider no longer lists, but not its group.
        let group_id = removed
            .and_then(|order| order.oco_group_id)
            .or_else(|| self.submitted_oco_group_id(order_id));
        if let Some(group_id) = group_id
            && let Some(mut orders) = self.oco_groups.get_mut(&group_id)
        {
            orders.remove(order_id);
            if orders.is_empty() {
                drop(orders); // release lock before removing the group entry
                self.oco_groups.remove(&group_id);
            }
        }
        was_cached
    }

    #[must_use]
    pub fn get_order(&self, order_id: &str) -> Option<CachedOrder> {
        self.orders.get(order_id).map(|r| r.value().clone())
    }

    #[must_use]
    pub fn order_count(&self) -> usize {
        self.orders.len()
    }

    /// Get all tracked order IDs.
    #[must_use]
    pub fn get_all_order_ids(&self) -> Vec<String> {
        self.orders
            .iter()
            .map(|entry| entry.key().clone())
            .collect()
    }

    /// Insert or update a position.
    ///
    /// Uses atomic insert to avoid TOCTOU race conditions.
    pub fn upsert_position(&self, position: &Position) {
        let cached = CachedPosition {
            position_id: position.id.clone(),
            symbol: position.symbol.clone(),
            side: position.side,
            quantity: position.quantity,
        };

        let old_cached = self.positions.insert(position.id.clone(), cached);

        // Clean up the old symbol index only when the symbol changed (rare but possible).
        let key = symbol_key(&position.symbol);
        if let Some(old_key) = old_cached.map(|old| symbol_key(&old.symbol))
            && old_key != key
            && let Some(entry) = self.position_by_symbol.get(&old_key)
            && entry.value() == &position.id
        {
            drop(entry);
            self.position_by_symbol.remove(&old_key);
        }

        // Update symbol index (for netting mode lookups)
        self.position_by_symbol.insert(key, position.id.clone());
    }

    /// Remove position (closed).
    #[must_use]
    pub fn remove_position(&self, position_id: &str) -> bool {
        if let Some((_, position)) = self.positions.remove(position_id) {
            // Remove the symbol index only if this position still owns it (guards a race
            // where a newer position already took over the symbol).
            let key = symbol_key(&position.symbol);
            if let Some(entry) = self.position_by_symbol.get(&key)
                && entry.value() == position_id
            {
                drop(entry); // release read lock before removing
                self.position_by_symbol.remove(&key);
            }

            true
        } else {
            false
        }
    }

    #[must_use]
    pub fn get_position(&self, position_id: &str) -> Option<CachedPosition> {
        self.positions.get(position_id).map(|r| r.value().clone())
    }

    /// For netting mode - one position per symbol
    #[must_use]
    pub fn get_position_by_symbol(&self, symbol: &str) -> Option<CachedPosition> {
        self.position_by_symbol
            .get(&symbol_key(symbol))
            .and_then(|pos_id| self.get_position(&pos_id))
    }

    #[must_use]
    pub fn position_count(&self) -> usize {
        self.positions.len()
    }

    /// Add an order to an OCO group.
    ///
    /// Called when creating orders with `oco_group_id` to register them
    /// in the group index. Orders in the same group will be cancelled
    /// when one fills completely.
    pub fn add_to_oco_group(&self, order_id: &str, group_id: &str) {
        self.add_submitted_to_oco_group(order_id, group_id, self.take_oco_join());
    }

    /// Add an order to an OCO group, as of when its submit began.
    ///
    /// `join` is from [`Self::take_oco_join`], called before the order was sent. A fill of
    /// the group during the submit then counts as one of the same pair.
    pub fn add_submitted_to_oco_group(&self, order_id: &str, group_id: &str, join: u64) {
        self.note_oco_join(order_id, join);
        self.oco_groups
            .entry(group_id.to_string())
            .or_default()
            .insert(order_id.to_string());
        self.submitted_oco_groups
            .insert(order_id.to_string(), group_id.to_string());

        if let Some(mut entry) = self.orders.get_mut(order_id) {
            entry.oco_group_id = Some(group_id.to_string());
        }
    }

    /// Take the number that says when an order joined its OCO group, relative to fills
    /// and to other orders. One that is never used does no harm.
    pub fn take_oco_join(&self) -> u64 {
        self.next_oco_join.fetch_add(1, Ordering::SeqCst)
    }

    fn note_oco_join(&self, order_id: &str, join: u64) {
        self.oco_joins
            .entry(order_id.to_string())
            .and_modify(|earlier| *earlier = join.min(*earlier))
            .or_insert(join);
    }

    /// Add the order that is to replace another to its OCO group.
    ///
    /// The original stays in it until [`Self::mark_replaced`]: a broker can accept a
    /// replace and still fill the original or leave it resting.
    pub fn add_replacement_to_oco_group(
        &self,
        original_id: &str,
        replacement_id: &str,
        group_id: &str,
    ) {
        self.add_to_oco_group(replacement_id, group_id);
        self.oco_replacements
            .insert(replacement_id.to_string(), original_id.to_string());
    }

    /// The order of an OCO group that this one was to replace, if any.
    #[must_use]
    pub fn oco_order_replaced_by(&self, replacement_id: &str) -> Option<String> {
        let original_id = self.oco_replacements.get(replacement_id)?;
        Some(original_id.clone())
    }

    /// Get all sibling order IDs in an OCO group, excluding a specific order.
    ///
    /// Returns the IDs of all other orders in the same OCO group that have not ended.
    /// Used when an order fills to find siblings that need cancellation.
    #[must_use]
    pub fn get_oco_siblings(&self, group_id: &str, exclude_order_id: &str) -> Vec<String> {
        self.oco_groups
            .get(group_id)
            .map(|orders| {
                orders
                    .iter()
                    .filter(|id| *id != exclude_order_id && !self.ended_oco_orders.contains(*id))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The OCO group an order was submitted with, even if it has since ended.
    #[must_use]
    pub fn submitted_oco_group_id(&self, order_id: &str) -> Option<String> {
        let group_id = self.submitted_oco_groups.get(order_id)?;
        Some(group_id.clone())
    }

    #[must_use]
    pub fn get_oco_group_id(&self, order_id: &str) -> Option<String> {
        if let Some(entry) = self.orders.get(order_id)
            && entry.oco_group_id.is_some()
        {
            return entry.oco_group_id.clone();
        }
        // Fall back to the group index — the order may not be in the orders map yet.
        for entry in &self.oco_groups {
            if entry.value().contains(order_id) {
                return Some(entry.key().clone());
            }
        }
        None
    }

    #[must_use]
    pub fn is_in_oco_group(&self, order_id: &str) -> bool {
        self.orders
            .get(order_id)
            .is_some_and(|r| r.oco_group_id.is_some())
    }

    /// Note that an order of an OCO group filled or was rejected.
    ///
    /// Returns `false` if that was already known: the same event can arrive twice.
    pub fn end_oco_order(&self, order_id: &str) -> bool {
        self.ended_oco_orders.insert(order_id.to_string())
    }

    /// Record an OCO fill for double-exit detection.
    ///
    /// Returns `None` if this is the first fill for the group (normal case).
    /// Returns `Some(previous_record)` if a fill was already recorded,
    /// indicating a double-exit has occurred. A fill recorded before this order joined
    /// is of an earlier group of the same ID, and this one takes its place.
    pub fn record_oco_fill(
        &self,
        group_id: &str,
        order_id: &str,
        filled_qty: Decimal,
        symbol: &str,
        side: Side,
    ) -> Option<OcoFillRecord> {
        let new_record = OcoFillRecord {
            first_filled_order_id: order_id.to_string(),
            first_filled_qty: filled_qty,
            symbol: symbol.to_string(),
            side,
            next_join: self.next_oco_join.load(Ordering::SeqCst),
        };

        match self.oco_fills.entry(group_id.to_string()) {
            dashmap::mapref::entry::Entry::Occupied(mut existing) => {
                if self.had_joined_at_fill(existing.get(), order_id) {
                    return Some(existing.get().clone());
                }
                existing.insert(new_record);
                None
            }
            dashmap::mapref::entry::Entry::Vacant(vacant) => {
                vacant.insert(new_record);
                None
            }
        }
    }

    /// Whether an OCO group filled while this order, one of the group, was in it.
    ///
    /// Not so for a fill still recorded from an earlier group of the same ID.
    #[must_use]
    pub fn was_in_oco_group_at_fill(&self, group_id: &str, order_id: &str) -> bool {
        self.oco_fills
            .get(group_id)
            .is_some_and(|fill| self.had_joined_at_fill(&fill, order_id))
    }

    /// Whether an order was in its group at a fill, itself or as the order it replaced.
    ///
    /// One that was never seen to join is taken to have been, as it cannot be told to be
    /// of a later group.
    fn had_joined_at_fill(&self, fill: &OcoFillRecord, order_id: &str) -> bool {
        let joined_later = |id: &str| {
            self.oco_joins
                .get(id)
                .is_some_and(|join| *join >= fill.next_join)
        };
        let mut order_id = order_id.to_string();
        while joined_later(&order_id) {
            let Some(original_id) = self.oco_order_replaced_by(&order_id) else {
                return false;
            };
            order_id = original_id;
        }
        true
    }

    /// Forget the fill of a group that has no order left, now that one ended unfilled.
    ///
    /// The strategy can use the group's ID again, and that fill is not one of the new
    /// group.
    pub fn settle_oco_group(&self, ended_order_id: &str) {
        if let Some(group_id) = self.submitted_oco_group_id(ended_order_id)
            && self.get_oco_siblings(&group_id, ended_order_id).is_empty()
        {
            self.clear_oco_fill(&group_id);
        }
    }

    /// Clear OCO fill tracking for a group (cleanup after resolution).
    pub fn clear_oco_fill(&self, group_id: &str) {
        self.oco_fills.remove(group_id);
    }
}

impl Default for StateManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{OrderType, TimeInForce};
    use chrono::Utc;
    use rust_decimal_macros::dec;

    fn create_test_order(id: &str, symbol: &str, side: Side, quantity: Decimal) -> Order {
        Order {
            id: id.to_string(),
            client_order_id: None,
            symbol: symbol.to_string(),
            side,
            order_type: OrderType::Market,
            quantity,
            filled_quantity: Decimal::ZERO,
            remaining_quantity: quantity,
            limit_price: None,
            stop_price: None,
            stop_loss: None,
            take_profit: None,
            trailing_distance: None,
            trailing_type: None,
            average_fill_price: None,
            status: OrderStatus::Open,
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

    fn create_test_position(
        id: &str,
        symbol: &str,
        side: PositionSide,
        quantity: Decimal,
    ) -> Position {
        Position {
            id: id.to_string(),
            symbol: symbol.to_string(),
            side,
            quantity,
            average_entry_price: dec!(100),
            current_price: dec!(105),
            unrealized_pnl: dec!(500),
            realized_pnl: Decimal::ZERO,
            margin_mode: None,
            leverage: None,
            liquidation_price: None,
            opened_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn test_remove_order_cleans_up_indexes() {
        let state = StateManager::new();
        let mut order = create_test_order("order-1", "AAPL", Side::Buy, dec!(100));
        order.oco_group_id = Some("group-1".to_string());
        state.upsert_order(&order);

        // Verify the index was created
        assert_eq!(
            state.get_oco_group_id("order-1"),
            Some("group-1".to_string())
        );

        let _ = state.remove_order("order-1");

        // Verify the index was cleaned. Once the order is gone from the orders
        // map, `get_oco_group_id` falls back to scanning the group index, so a
        // stale entry left behind would still be found here.
        assert!(state.get_oco_group_id("order-1").is_none());
    }

    #[test]
    fn test_remove_position_only_removes_own_symbol_index() {
        let state = StateManager::new();

        // Add position pos-1 for AAPL
        let position1 = create_test_position("pos-1", "AAPL", PositionSide::Long, dec!(100));
        state.upsert_position(&position1);

        // Replace with position pos-2 for AAPL (simulating position update)
        let position2 = create_test_position("pos-2", "AAPL", PositionSide::Long, dec!(50));
        state.upsert_position(&position2);

        // Now remove pos-1 - should NOT remove AAPL from symbol index
        let removed = state.remove_position("pos-1");
        assert!(removed);

        // AAPL should still resolve to pos-2
        let cached = state
            .get_position_by_symbol("AAPL")
            .expect("should still exist");
        assert_eq!(cached.position_id, "pos-2");
    }

    #[test]
    fn test_remove_position_clears_own_symbol_index() {
        let state = StateManager::new();

        let position = create_test_position("pos-1", "AAPL", PositionSide::Long, dec!(100));
        state.upsert_position(&position);
        assert!(state.position_by_symbol.contains_key("AAPL"));

        let removed = state.remove_position("pos-1");
        assert!(removed);

        // Probe the index directly. `get_position_by_symbol` filters through the
        // positions map, so a key left behind pointing at the removed position
        // would still read as `None` here and hide the leak.
        assert!(!state.position_by_symbol.contains_key("AAPL"));
        assert!(state.get_position_by_symbol("AAPL").is_none());
    }

    #[test]
    fn test_upsert_position_clears_old_symbol_index() {
        let state = StateManager::new();

        let position = create_test_position("pos-1", "AAPL", PositionSide::Long, dec!(100));
        state.upsert_position(&position);

        // Same position id, different symbol - the AAPL key is now orphaned and
        // must go, otherwise it points at a position that no longer holds AAPL.
        let moved = create_test_position("pos-1", "MSFT", PositionSide::Long, dec!(100));
        state.upsert_position(&moved);

        assert!(!state.position_by_symbol.contains_key("AAPL"));
        assert_eq!(
            state
                .position_by_symbol
                .get("MSFT")
                .map(|e| e.value().clone()),
            Some("pos-1".to_string())
        );
    }

    #[test]
    fn test_sync_from_provider_clears_symbol_index() {
        let state = StateManager::new();

        let position = create_test_position("pos-1", "AAPL", PositionSide::Long, dec!(100));
        state.upsert_position(&position);

        // The provider no longer reports AAPL, so its key must go with the
        // wholesale clear. Clearing only `positions` would leave the key behind
        // and the filtered accessor would still read `None`, hiding the leak.
        let fresh = create_test_position("pos-2", "MSFT", PositionSide::Long, dec!(50));
        state.sync_from_provider(vec![], vec![fresh]);

        assert!(!state.position_by_symbol.contains_key("AAPL"));
        assert_eq!(
            state
                .position_by_symbol
                .get("MSFT")
                .map(|e| e.value().clone()),
            Some("pos-2".to_string())
        );
    }

    #[test]
    fn test_sync_from_provider_counts_fills_its_positions_include() {
        let state = StateManager::new();
        let mut order = create_test_order("order-1", "AAPL", Side::Buy, dec!(3));
        order.filled_quantity = dec!(1);
        assert_eq!(state.count_fill(&order), dec!(1));

        // One more filled while disconnected, and is part of the synced position.
        order.filled_quantity = dec!(2);
        let position = create_test_position("pos-1", "AAPL", PositionSide::Short, dec!(2));
        state.sync_from_provider(vec![order.clone()], vec![position]);

        order.filled_quantity = dec!(3);
        assert_eq!(state.count_fill(&order), dec!(1));
        assert_eq!(
            state.add_to_filled_position("pos-1", "AAPL", dec!(1)),
            (dec!(-2), dec!(-1))
        );
    }

    #[test]
    fn test_load_from_provider_keeps_an_oco_group_made_before_it() {
        let state = StateManager::new();
        state.add_to_oco_group("order-1", "group");
        state.add_to_oco_group("order-2", "group");

        let order = create_test_order("order-1", "AAPL", Side::Sell, dec!(1));
        state.load_from_provider(vec![order], vec![]);

        assert_eq!(state.get_oco_siblings("group", "order-2"), ["order-1"]);
    }

    #[test]
    fn test_a_pair_is_one_symbol_with_or_without_its_slash() {
        let state = StateManager::new();
        let position = create_test_position("pos-1", "BTCUSD", PositionSide::Long, dec!(1));
        state.load_from_provider(vec![], vec![position]);

        let held = state.get_position_by_symbol("BTC/USD").expect("held");
        assert_eq!(held.position_id, "pos-1");
        let sell = create_test_order("order-1", "BTC/USD", Side::Sell, dec!(1));
        assert_eq!(
            state.position_of_unnamed_fill(&sell).as_deref(),
            Some("pos-1")
        );
    }

    #[test]
    fn test_counted_fill_outlives_its_order_for_a_while() {
        let state = StateManager::new();
        let mut order = create_test_order("order-1", "AAPL", Side::Buy, dec!(1));
        order.filled_quantity = dec!(1);
        let _ = state.remove_order("order-1");
        assert_eq!(state.count_fill(&order), dec!(1));
        assert_eq!(state.count_fill(&order), dec!(0));

        for i in 0..ENDED_ORDERS_KEPT {
            let _ = state.remove_order(&format!("later-{i}"));
        }

        assert!(state.counted_fills.is_empty());
    }

    #[test]
    fn test_a_submitted_order_is_tracked_unless_its_events_came_first() {
        let state = StateManager::new();
        let request = OrderRequest::market("BTCUSD", Side::Buy, dec!(10));

        state.add_to_oco_group("new", "pair");
        state.track_submitted_order("new", &request, 0);
        let new = state.get_order("new").expect("tracked");
        assert_eq!(new.symbol, "BTCUSD");
        assert_eq!(new.filled_quantity, dec!(0));
        assert_eq!(new.oco_group_id.as_deref(), Some("pair"));

        let mut order = create_test_order("known", "BTCUSD", Side::Buy, dec!(10));
        order.filled_quantity = dec!(4);
        state.upsert_order(&order);
        state.track_submitted_order("known", &request, 0);
        let known = state.get_order("known").expect("tracked");
        assert_eq!(known.filled_quantity, dec!(4));

        let _ = state.remove_order("ended");
        state.track_submitted_order("ended", &request, 0);
        assert!(state.get_order("ended").is_none());
    }

    #[test]
    fn test_concurrent_order_operations() {
        use std::sync::Arc;
        use std::thread;

        let state = Arc::new(StateManager::new());
        let mut handles = vec![];

        // Spawn multiple threads adding orders
        for i in 0..10 {
            let state_clone = Arc::clone(&state);
            let handle = thread::spawn(move || {
                let order = create_test_order(
                    &format!("order-{i}"),
                    "AAPL",
                    Side::Buy,
                    Decimal::from(i + 1),
                );
                state_clone.upsert_order(&order);
            });
            handles.push(handle);
        }

        // Wait for all threads
        for handle in handles {
            handle.join().expect("thread should not panic");
        }

        // Verify all orders were added
        assert_eq!(state.order_count(), 10);
    }

    #[test]
    fn test_concurrent_read_write() {
        use std::sync::Arc;
        use std::thread;

        let state = Arc::new(StateManager::new());

        // Pre-populate
        for i in 0..5 {
            let order = create_test_order(&format!("order-{i}"), "AAPL", Side::Buy, dec!(100));
            state.upsert_order(&order);
        }

        let mut handles = vec![];

        // Readers
        for _ in 0..5 {
            let state_clone = Arc::clone(&state);
            handles.push(thread::spawn(move || {
                for i in 0..5 {
                    let _ = state_clone.get_order(&format!("order-{i}"));
                }
            }));
        }

        // Writers
        for i in 5..10 {
            let state_clone = Arc::clone(&state);
            handles.push(thread::spawn(move || {
                let order = create_test_order(&format!("order-{i}"), "AAPL", Side::Buy, dec!(100));
                state_clone.upsert_order(&order);
            }));
        }

        for handle in handles {
            handle.join().expect("thread should not panic");
        }

        assert_eq!(state.order_count(), 10);
    }

    #[test]
    fn test_concurrent_upsert_remove_same_order() {
        use std::sync::Arc;
        use std::thread;

        let state = Arc::new(StateManager::new());

        // Run multiple iterations to increase chance of hitting race conditions
        for iteration in 0..50 {
            let order_id = format!("order-{iteration}");
            let old_group = format!("group-{iteration}-a");
            let new_group = format!("group-{iteration}-b");

            let mut order = create_test_order(&order_id, "AAPL", Side::Buy, dec!(100));
            order.oco_group_id = Some(old_group.clone());
            state.upsert_order(&order);

            let state_clone1 = Arc::clone(&state);
            let state_clone2 = Arc::clone(&state);
            let order_id_for_upsert = order_id.clone();
            let order_id_for_remove = order_id.clone();

            // Spawn concurrent upsert (OCO group change) and remove
            let upsert_handle = thread::spawn(move || {
                let mut updated =
                    create_test_order(&order_id_for_upsert, "AAPL", Side::Buy, dec!(100));
                updated.oco_group_id = Some(new_group);
                state_clone1.upsert_order(&updated);
            });

            let remove_handle = thread::spawn(move || {
                let _ = state_clone2.remove_order(&order_id_for_remove);
            });

            upsert_handle
                .join()
                .expect("upsert thread should not panic");
            remove_handle
                .join()
                .expect("remove thread should not panic");

            // Verify index consistency: the old group must not still list the order.
            // Deterministic against the current atomic insert-and-return-old, so this
            // guards against a regression to a non-atomic get-then-insert.
            assert!(
                !state
                    .get_oco_siblings(&old_group, "no-such-order")
                    .contains(&order_id),
                "Order should not be in the old OCO group after a group change"
            );
        }
    }

    #[test]
    fn test_record_oco_fill_first_fill_returns_none() {
        let state = StateManager::new();
        let result =
            state.record_oco_fill("group-1", "sl-order-1", dec!(100), "BTCUSD", Side::Sell);
        assert!(result.is_none(), "First fill should return None");
    }

    #[test]
    fn test_record_oco_fill_second_fill_returns_previous() {
        let state = StateManager::new();
        state.record_oco_fill("group-1", "sl-order-1", dec!(100), "BTCUSD", Side::Sell);

        let result =
            state.record_oco_fill("group-1", "tp-order-1", dec!(100), "BTCUSD", Side::Sell);
        let previous = result.expect("Second fill should return Some");
        assert_eq!(previous.first_filled_order_id, "sl-order-1");
        assert_eq!(previous.first_filled_qty, dec!(100));
        assert_eq!(previous.symbol, "BTCUSD");
    }

    #[test]
    fn test_clear_oco_fill_allows_reuse() {
        let state = StateManager::new();
        state.record_oco_fill("group-1", "sl-order-1", dec!(100), "BTCUSD", Side::Sell);

        state.clear_oco_fill("group-1");

        let result = state.record_oco_fill("group-1", "new-order", dec!(50), "BTCUSD", Side::Sell);
        assert!(
            result.is_none(),
            "After clear, first fill should return None"
        );
    }

    #[test]
    fn test_record_oco_fill_different_groups_independent() {
        let state = StateManager::new();
        let r1 = state.record_oco_fill("group-1", "order-a", dec!(100), "BTCUSD", Side::Sell);
        let r2 = state.record_oco_fill("group-2", "order-b", dec!(50), "ETHUSD", Side::Sell);

        assert!(r1.is_none(), "First fill in group-1 should return None");
        assert!(r2.is_none(), "First fill in group-2 should return None");
    }

    #[test]
    fn test_sync_from_provider_clears_oco_fills() {
        let state = StateManager::new();
        state.record_oco_fill("group-1", "order-1", dec!(100), "BTCUSD", Side::Sell);

        state.sync_from_provider(vec![], vec![]);

        let result = state.record_oco_fill("group-1", "order-2", dec!(100), "BTCUSD", Side::Sell);
        assert!(result.is_none(), "After sync, oco_fills should be cleared");
    }

    #[test]
    fn test_upsert_order_cleans_old_oco_group_index() {
        let state = StateManager::new();

        // Insert order in group-1
        let mut order = create_test_order("order-1", "AAPL", Side::Buy, dec!(100));
        order.oco_group_id = Some("group-1".to_string());
        state.upsert_order(&order);

        // Verify it's in the group-1 index
        assert_eq!(
            state.get_oco_siblings("group-1", "no-such-order"),
            vec!["order-1".to_string()]
        );

        // Move the order to group-2
        let mut updated = create_test_order("order-1", "AAPL", Side::Buy, dec!(100));
        updated.oco_group_id = Some("group-2".to_string());
        state.upsert_order(&updated);

        // Verify it's removed from the group-1 index
        assert!(
            state
                .get_oco_siblings("group-1", "no-such-order")
                .is_empty()
        );
        // Verify it's in the group-2 index
        assert_eq!(
            state.get_oco_siblings("group-2", "no-such-order"),
            vec!["order-1".to_string()]
        );
    }
}
