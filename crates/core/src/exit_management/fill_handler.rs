//! Fill handling and order placement for exit orders.

use std::collections::HashSet;
use std::time::Instant;

use chrono::Utc;
use rust_decimal::Decimal;
use smallvec::smallvec;
use tracing::{debug, error, info, warn};

use crate::adapter::TradingAdapter;
use crate::error::GatewayError;
use crate::limit_close::closes;
use crate::models::OrderRequest;

use super::handler::BufferedFill;
use super::{
    ActualOrder, ActualOrderStatus, ErrorCategory, ExitEntry, ExitEntryStatus, ExitLegType,
    PlaceOrderError, PlacementResult, calculate_active_coverage,
};

use super::ExitHandler;

/// How long an order event that matched no pending exits is remembered, in case
/// their registration is still in flight. The window it must survive is one submit
/// round-trip; 30s is generous.
pub(super) const EARLY_EVENT_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// Cap on buffered unmatched fills (every fill of a non-bracket order lands
/// here briefly); the oldest entry is evicted when full.
const MAX_UNMATCHED_FILLS: usize = 256;

/// Largest share of a fill that a refused exit may be short of and still be placed for
/// what is left: 0.5%, twice Alpaca's highest crypto fee, which it takes from the coins
/// bought. More than that is missing for another reason, and the strategy must hear.
const MAX_FEE_SHARE: Decimal = Decimal::from_parts(5, 0, 0, false, 3);

/// Parse available quantity from an insufficient balance error message. `None` if the
/// message does not state one, which is not the same as stating zero.
///
/// Alpaca format: "insufficient balance for X (requested: Y, available: Z)"
fn parse_available_quantity(error_msg: &str) -> Option<Decimal> {
    error_msg
        .split("available:")
        .nth(1)
        .and_then(|s| s.split(')').next())
        .and_then(|s| s.trim().parse::<Decimal>().ok())
}

/// Classify an error for circuit breaker behavior.
///
/// This determines whether a failed order placement should count toward
/// the circuit breaker threshold.
fn classify_error(error: &GatewayError) -> ErrorCategory {
    // Layer 1: Direct variant matching (reliable)
    match error {
        GatewayError::RateLimited { .. } => return ErrorCategory::RateLimited,
        GatewayError::ProviderUnavailable { .. } => return ErrorCategory::ExchangeUnavailable,
        _ => {}
    }

    // Layer 2: String pattern matching (fallback)
    let error_str = error.to_string().to_lowercase();

    // Rate limit text patterns (backup for ProviderError wrapping rate limit)
    if error_str.contains("rate limit") || error_str.contains("too many requests") {
        return ErrorCategory::RateLimited;
    }

    // Exchange unavailable - Alpaca patterns
    if error_str.contains("market is closed")
        || error_str.contains("is not tradable")
        || error_str.contains("symbol is halted")
        || error_str.contains("not accepting orders")
    {
        return ErrorCategory::ExchangeUnavailable;
    }

    // Exchange unavailable - Binance patterns
    if error_str.contains("-1013")
        || error_str.contains("-4014")
        || error_str.contains("maintenance")
    {
        return ErrorCategory::ExchangeUnavailable;
    }

    // Default: infrastructure failure (counts toward breaker)
    ErrorCategory::InfrastructureFailure
}

impl ExitHandler {
    /// Handle a fill event for a primary order.
    ///
    /// Processes all pending exit entries for the given primary order,
    /// placing proportional orders based on the fill quantity. `opened_qty` is the part
    /// of it that opened or added to a position, or `None` when all of it did.
    pub async fn handle_fill_internal(
        &self,
        primary_order_id: &str,
        filled_qty: Decimal,
        total_qty: Decimal,
        opened_qty: Option<Decimal>,
        position_id: Option<&str>,
        adapter: &dyn TradingAdapter,
    ) -> Vec<PlacementResult> {
        let _fill_guard = self.fill_processing_lock.lock().await;
        self.handle_fill_locked(
            primary_order_id,
            filled_qty,
            total_qty,
            opened_qty,
            position_id,
            adapter,
        )
        .await
    }

    /// [`Self::handle_fill_internal`], for a caller holding the fill-processing lock.
    async fn handle_fill_locked(
        &self,
        primary_order_id: &str,
        filled_qty: Decimal,
        total_qty: Decimal,
        opened_qty: Option<Decimal>,
        position_id: Option<&str>,
        adapter: &dyn TradingAdapter,
    ) -> Vec<PlacementResult> {
        // Validate quantities before any branch — the exit-leg path below is
        // destructive and must not run on malformed events.
        if filled_qty <= Decimal::ZERO || total_qty <= Decimal::ZERO {
            warn!(
                primary_order_id,
                %filled_qty, %total_qty, "Ignoring fill with invalid quantities"
            );
            return Vec::new();
        }

        self.restore_replaced_exits(primary_order_id);
        let mut placeholder_ids = self.get_placeholders_for_primary(primary_order_id);

        if placeholder_ids.is_empty() {
            // Not a registered parent. It may be one of our own exit legs
            // filling — resolve the OCO pair off the fill event itself rather
            // than waiting for the position-close event.
            if self
                .handle_exit_leg_fill(primary_order_id, filled_qty >= total_qty, adapter)
                .await
            {
                return Vec::new();
            }

            // Otherwise the fill may have beaten exit registration (the
            // submit path registers only after the broker's submit response).
            // Buffer it for replay by `process_buffered_fill`.
            self.buffer_unmatched_fill(
                primary_order_id,
                filled_qty,
                total_qty,
                opened_qty,
                position_id,
            );

            // Registration may have landed between the lookup above and the
            // buffer insert — in which case the submit task's replay already
            // ran against an empty buffer. Reclaim the fill and process it
            // inline; `remove` is atomic, so exactly one task wins.
            if self.has_pending_for_primary(primary_order_id)
                && self.unmatched_fills.remove(primary_order_id).is_some()
            {
                placeholder_ids = self.get_placeholders_for_primary(primary_order_id);
            } else {
                return Vec::new();
            }
        }

        let is_partial_fill = filled_qty < total_qty;
        let opened_qty = match opened_qty {
            Some(opened) => {
                self.confirm_opened_qty(
                    &placeholder_ids[0],
                    filled_qty,
                    opened,
                    position_id,
                    adapter,
                )
                .await
            }
            None => None,
        };
        if opened_qty.is_some_and(|opened| opened.is_zero()) {
            // Left untouched, the exits still wait for a fill that opens something.
            if !is_partial_fill {
                self.drop_waiting_exits(primary_order_id);
            }
            info!(
                primary_order_id,
                %filled_qty,
                %total_qty,
                "Fill only closed a position — no exits placed for it"
            );
            return Vec::new();
        }

        info!(
            primary_order_id,
            placeholder_count = placeholder_ids.len(),
            %filled_qty,
            %total_qty,
            opened_qty = ?opened_qty,
            is_partial_fill,
            "Processing fill event for exit orders"
        );

        let mut results = Vec::with_capacity(placeholder_ids.len());

        for placeholder_id in placeholder_ids {
            let result = self
                .process_entry_fill(
                    &placeholder_id,
                    filled_qty,
                    total_qty,
                    opened_qty,
                    position_id,
                    adapter,
                )
                .await;
            results.push(result);
        }

        let success_count = results.iter().filter(|r| r.is_success()).count();
        let failed_count = results.iter().filter(|r| r.is_failed()).count();
        let deferred_count = results.iter().filter(|r| r.is_deferred()).count();

        info!(
            primary_order_id,
            success_count, failed_count, deferred_count, is_partial_fill, "Fill handling complete"
        );

        results
    }

    /// Check with the broker how much of an order's fills opened or added to a position.
    ///
    /// The gateway's own count is wrong when it does not know of a position, such as
    /// one it could not load when it started. An exit too many is better than a position
    /// without one, so the larger figure is used, and the whole fill if the broker
    /// cannot say.
    /// That can credit this order with what another opened whose fill is still to be
    /// handled. A simulation reports every fill of its run, so there the count is right.
    async fn confirm_opened_qty(
        &self,
        placeholder_id: &str,
        filled_qty: Decimal,
        opened_qty: Decimal,
        position_id: Option<&str>,
        adapter: &dyn TradingAdapter,
    ) -> Option<Decimal> {
        if adapter.market_waits_for_strategy() {
            return Some(opened_qty);
        }
        let entry = self.get_entry(placeholder_id)?;
        let positions = match adapter.get_positions(None).await {
            Ok(positions) => positions,
            Err(e) => {
                warn!(
                    primary_order_id = %entry.primary_order_id,
                    error = %e,
                    "Could not check whether a fill opened a position — placing exits for all of it"
                );
                return None;
            }
        };
        let held: Decimal = positions
            .iter()
            .filter(|position| position_id.is_none_or(|id| position.id == id))
            .filter(|position| closes(&entry.symbol, entry.side, position))
            .map(|position| position.quantity)
            .sum();
        Some(opened_qty.max(held.min(filled_qty)))
    }

    /// Replay what happened to an order before its exits were registered: a fill,
    /// or the order ending unfilled, which releases the exits again.
    ///
    /// Called by the submit path immediately after registering pending exits.
    /// Returns the placement results, or empty when no fill was buffered.
    pub async fn process_buffered_fill(
        &self,
        primary_order_id: &str,
        adapter: &dyn TradingAdapter,
    ) -> Vec<PlacementResult> {
        let results = self.replay_buffered_fill(primary_order_id, adapter).await;

        // After the fill, so legs that cover it are no longer waiting.
        if self.ended_primaries.remove(primary_order_id).is_some() {
            self.release_waiting_exits(primary_order_id, false).await;
        }
        results
    }

    /// Place the exits of an order whose fill was buffered, if one was.
    async fn replay_buffered_fill(
        &self,
        primary_order_id: &str,
        adapter: &dyn TradingAdapter,
    ) -> Vec<PlacementResult> {
        // Copied first, because the buffer may drop an old fill during a long wait
        // for the lock. Removed only under the lock, so that a position close finds
        // the fill either there or recorded on the exits.
        let Some(fill) = self
            .unmatched_fills
            .get(primary_order_id)
            .map(|fill| fill.clone())
        else {
            return Vec::new();
        };
        let _fill_guard = self.fill_processing_lock.lock().await;
        self.unmatched_fills.remove(primary_order_id);
        info!(
            primary_order_id,
            "Replaying fill that arrived before exit registration"
        );
        self.handle_fill_locked(
            primary_order_id,
            fill.filled_qty,
            fill.total_qty,
            fill.opened_qty,
            fill.position_id.as_deref(),
            adapter,
        )
        .await
    }

    /// Buffer a fill that matched no pending exits, in case its registration
    /// is still in flight. Expired fills are swept lazily; the buffer is
    /// capped by evicting the oldest entry.
    fn buffer_unmatched_fill(
        &self,
        primary_order_id: &str,
        filled_qty: Decimal,
        total_qty: Decimal,
        opened_qty: Option<Decimal>,
        position_id: Option<&str>,
    ) {
        self.sweep_unmatched_fills();

        if self.unmatched_fills.len() >= MAX_UNMATCHED_FILLS {
            let oldest = self
                .unmatched_fills
                .iter()
                .min_by_key(|entry| entry.value().buffered_at)
                .map(|entry| entry.key().clone());
            if let Some(key) = oldest {
                self.unmatched_fills.remove(&key);
            }
        }

        debug!(primary_order_id, "Buffering fill with no pending exits");
        self.unmatched_fills.insert(
            primary_order_id.to_string(),
            BufferedFill {
                filled_qty,
                total_qty,
                opened_qty,
                position_id: position_id.map(ToString::to_string),
                buffered_at: Instant::now(),
            },
        );
    }

    /// Drop buffered fills older than the TTL.
    fn sweep_unmatched_fills(&self) {
        self.unmatched_fills
            .retain(|_, fill| fill.buffered_at.elapsed() <= EARLY_EVENT_TTL);
    }

    /// Resolve the OCO pair when one of our placed exit legs fills.
    ///
    /// On a full fill, the filled leg's entry is dropped and the sibling
    /// leg's resting orders are cancelled at the provider. Partial exit fills
    /// leave both legs resting (the position-close path remains the backstop).
    ///
    /// Returns whether `order_id` was recognized as a placed exit leg.
    async fn handle_exit_leg_fill(
        &self,
        order_id: &str,
        is_full_fill: bool,
        adapter: &dyn TradingAdapter,
    ) -> bool {
        let Some((placeholder_id, sibling_id, primary_order_id)) =
            self.find_entry_by_actual_order(order_id)
        else {
            return false;
        };

        if !is_full_fill {
            debug!(
                order_id,
                placeholder_id, "Exit leg partially filled — leaving OCO pair resting"
            );
            return true;
        }

        info!(
            order_id,
            placeholder_id, "Exit leg filled — resolving OCO pair"
        );

        // The filled leg's job is done.
        self.remove_pending_entry(&placeholder_id, &primary_order_id);

        if let Some(sibling_id) = sibling_id {
            self.cancel_exit_leg_orders(&sibling_id, &primary_order_id, adapter)
                .await;
        }
        true
    }

    /// Find the pending entry owning `order_id` as one of its actual orders.
    ///
    /// Returns `(placeholder_id, sibling_id, primary_order_id)`.
    fn find_entry_by_actual_order(
        &self,
        order_id: &str,
    ) -> Option<(String, Option<String>, String)> {
        self.pending_by_placeholder.iter().find_map(|entry| {
            let e = entry.value();
            Self::get_actual_orders_from_entry(e)
                .iter()
                .any(|actual| actual.order_id == order_id)
                .then(|| {
                    (
                        e.placeholder_id.clone(),
                        e.sibling_id.clone(),
                        e.primary_order_id.clone(),
                    )
                })
        })
    }

    /// Remove a pending entry from both maps.
    fn remove_pending_entry(&self, placeholder_id: &str, primary_order_id: &str) {
        self.pending_by_placeholder.remove(placeholder_id);
        let to_remove: HashSet<String> = std::iter::once(placeholder_id.to_string()).collect();
        self.remove_batch_from_secondary_index(primary_order_id, &to_remove);
    }

    /// Cancel a sibling exit leg's resting orders at the provider.
    ///
    /// The entry is dropped only when every active order was cancelled; on
    /// any failure it stays tracked so the position-close path can retry.
    async fn cancel_exit_leg_orders(
        &self,
        placeholder_id: &str,
        primary_order_id: &str,
        adapter: &dyn TradingAdapter,
    ) {
        let Some(entry) = self.get_entry(placeholder_id) else {
            return;
        };

        let mut all_cancelled = true;
        for actual in Self::get_actual_orders_from_entry(&entry) {
            if !actual.is_active() {
                continue;
            }
            match adapter.cancel_order(&actual.order_id).await {
                Ok(_) => info!(
                    placeholder_id,
                    order_id = %actual.order_id,
                    "Cancelled sibling exit leg after OCO fill"
                ),
                Err(e) => {
                    all_cancelled = false;
                    warn!(
                        placeholder_id,
                        order_id = %actual.order_id,
                        error = %e,
                        "Failed to cancel sibling exit leg — entry retained for position-close cleanup"
                    );
                }
            }
        }

        if all_cancelled {
            self.remove_pending_entry(placeholder_id, primary_order_id);
        }
    }

    /// Validate an exit entry is eligible for fill processing.
    ///
    /// Checks that the entry exists, is not in a terminal state, and has not
    /// already been processed for this fill quantity. Returns the cloned entry
    /// on success, or an early-return  on failure.
    fn validate_entry_for_fill(
        &self,
        placeholder_id: &str,
        filled_qty: Decimal,
    ) -> Result<ExitEntry, Box<PlacementResult>> {
        let entry = if let Some(entry_ref) = self.pending_by_placeholder.get(placeholder_id) {
            entry_ref.value().clone()
        } else {
            warn!(placeholder_id, "Entry not found for fill processing");
            return Err(Box::new(PlacementResult::failed(
                placeholder_id.to_string(),
                ExitLegType::StopLoss,
                "Entry not found".to_string(),
                0,
            )));
        };

        let is_terminal = matches!(
            entry.status,
            ExitEntryStatus::Cancelled { .. }
                | ExitEntryStatus::Failed { .. }
                | ExitEntryStatus::Expired { .. }
        );
        if is_terminal {
            debug!(
                placeholder_id,
                status = ?entry.status,
                "Skipping fill for terminal entry"
            );
            return Err(Box::new(PlacementResult::deferred(
                placeholder_id.to_string(),
                entry.order_type,
                format!("Entry in terminal state: {:?}", entry.status),
            )));
        }

        // Duplicate fill detection (wash trade prevention)
        if let Some(last_attempted) = entry.last_attempted_fill_qty
            && filled_qty <= last_attempted
        {
            debug!(
                placeholder_id,
                %filled_qty, %last_attempted, "Skipping duplicate fill attempt"
            );
            return Err(Box::new(PlacementResult::already_processed(
                placeholder_id.to_string(),
                entry.order_type,
            )));
        }

        Ok(entry)
    }

    /// Calculate the exit order quantity after accounting for existing coverage.
    ///
    /// Returns  if an order should be placed, or
    ///  if the quantity is below the dust threshold.
    fn calculate_exit_quantity(
        &self,
        placeholder_id: &str,
        entry: &ExitEntry,
        filled_qty: Decimal,
        total_qty: Decimal,
        opened_qty: Option<Decimal>,
        is_partial_fill: bool,
    ) -> Result<Decimal, Box<PlacementResult>> {
        let existing_orders = Self::get_actual_orders_from_entry(entry);
        let already_covered = calculate_active_coverage(&existing_orders, entry.order_type);

        let target_qty = opened_qty.unwrap_or(if is_partial_fill {
            filled_qty
        } else {
            total_qty
        });

        let qty_to_place = target_qty - already_covered;

        // Judged before the fee, which would otherwise leave the smallest fills without
        // an exit.
        let only_fee_missing = filled_qty - target_qty <= filled_qty * MAX_FEE_SHARE;
        let qty_before_fee = if only_fee_missing {
            filled_qty.max(target_qty) - already_covered
        } else {
            qty_to_place
        };

        if qty_to_place <= Decimal::ZERO || qty_before_fee < self.config.min_exit_order_qty {
            debug!(
                placeholder_id,
                %qty_to_place,
                threshold = %self.config.min_exit_order_qty,
                "Quantity below dust threshold"
            );
            return Err(Box::new(PlacementResult::deferred(
                placeholder_id.to_string(),
                entry.order_type,
                format!(
                    "Quantity {qty_to_place} below minimum {}",
                    self.config.min_exit_order_qty
                ),
            )));
        }

        Ok(qty_to_place)
    }

    /// Process a single entry for a fill event.
    pub(super) async fn process_entry_fill(
        &self,
        placeholder_id: &str,
        filled_qty: Decimal,
        total_qty: Decimal,
        opened_qty: Option<Decimal>,
        position_id: Option<&str>,
        adapter: &dyn TradingAdapter,
    ) -> PlacementResult {
        let is_partial_fill = filled_qty < total_qty;

        let entry = match self.validate_entry_for_fill(placeholder_id, filled_qty) {
            Ok(entry) => entry,
            Err(result) => return *result,
        };

        self.update_last_attempted_fill_qty(placeholder_id, &filled_qty);
        // Before anything can defer the placement: the leg protects this position
        // either way.
        self.record_position_id(placeholder_id, position_id);

        let qty_to_place = match self.calculate_exit_quantity(
            placeholder_id,
            &entry,
            filled_qty,
            total_qty,
            opened_qty,
            is_partial_fill,
        ) {
            Ok(result) => result,
            Err(result) => return *result,
        };

        if self.is_circuit_breaker_open_internal().await {
            warn!(placeholder_id, "Circuit breaker open - deferring placement");
            return PlacementResult::deferred(
                placeholder_id.to_string(),
                entry.order_type,
                "Circuit breaker open".to_string(),
            );
        }

        let mut order_request = Self::build_exit_order_request(
            &entry,
            qty_to_place,
            entry.orders_placed(),
            position_id,
        );
        let mut placement_result = self
            .place_order_with_retry(&order_request, adapter, placeholder_id, &entry)
            .await;

        if let Err((
            PlaceOrderError::InsufficientBalance {
                requested_quantity: requested,
                available_quantity: Some(available),
                ..
            },
            _,
        )) = &placement_result
            && available < requested
            && *requested - *available <= filled_qty * MAX_FEE_SHARE
        {
            if *available > Decimal::ZERO {
                info!(
                    placeholder_id,
                    %requested,
                    %available,
                    "Fee left less than was filled — placing the exit for what is available"
                );
                order_request.quantity = *available;
                placement_result = self
                    .place_order_with_retry(&order_request, adapter, placeholder_id, &entry)
                    .await;
            } else if entry
                .status
                .actual_orders()
                .iter()
                .any(ActualOrder::is_active)
            {
                info!(
                    placeholder_id,
                    %requested,
                    "Only the fee is left to cover — the exit's live orders cover the rest"
                );
                if !is_partial_fill {
                    self.update_entry_to_placed(placeholder_id, None);
                }
                return PlacementResult::already_processed(
                    placeholder_id.to_string(),
                    entry.order_type,
                );
            }
        }

        match placement_result {
            Ok((placed_order, _retry_count)) => {
                let partial_fill = if is_partial_fill {
                    Some((filled_qty, total_qty))
                } else {
                    None
                };
                self.handle_successful_placement(placeholder_id, &entry, placed_order, partial_fill)
            }
            Err((err, retry_count)) => {
                self.handle_placement_error(
                    placeholder_id,
                    &entry,
                    err,
                    retry_count,
                    is_partial_fill,
                )
                .await
            }
        }
    }

    /// Handle a successful order placement by updating the entry state.
    ///
    /// The sibling leg is left untouched: SL and TP must rest simultaneously,
    /// and the surviving leg is cancelled by `cancel_for_position_close` when
    /// the position exits.
    ///
    /// `partial_fill` is `Some((filled_qty, total_qty))` for partial fills, `None` for full fills.
    fn handle_successful_placement(
        &self,
        placeholder_id: &str,
        entry: &ExitEntry,
        placed_order: crate::models::Order,
        partial_fill: Option<(Decimal, Decimal)>,
    ) -> PlacementResult {
        let order_id = &placed_order.id;
        let placed_qty = placed_order.quantity;

        info!(
            placeholder_id,
            order_id = %order_id,
            placed_qty = %placed_qty,
            entry_type = ?entry.order_type,
            "Successfully placed exit order"
        );

        let new_order = ActualOrder {
            order_id: order_id.clone(),
            quantity: placed_qty,
            placed_at: Utc::now(),
            status: ActualOrderStatus::Open,
            leg_type: entry.order_type,
        };

        if let Some((filled_qty, total_qty)) = partial_fill {
            self.update_entry_partial_fill(placeholder_id, new_order, filled_qty, total_qty);
        } else {
            self.update_entry_to_placed(placeholder_id, Some(new_order));
        }

        PlacementResult::success(placeholder_id.to_string(), entry.order_type, placed_order)
    }

    /// Handle a placement error by classifying it and returning the appropriate result.
    async fn handle_placement_error(
        &self,
        placeholder_id: &str,
        entry: &ExitEntry,
        err: PlaceOrderError,
        retry_count: u32,
        is_partial_fill: bool,
    ) -> PlacementResult {
        match err {
            PlaceOrderError::InsufficientBalance { message, .. } => self.handle_refusal(
                placeholder_id,
                entry,
                format!("Insufficient balance: {message}"),
                retry_count,
                is_partial_fill,
            ),
            PlaceOrderError::WashTrade { message } => self.handle_refusal(
                placeholder_id,
                entry,
                format!("Wash trade prevention: {message}"),
                retry_count,
                is_partial_fill,
            ),
            PlaceOrderError::Failed {
                message, category, ..
            } => {
                if category.should_count_toward_breaker() {
                    self.circuit_breaker.write().await.record_failure();
                    warn!(
                        placeholder_id,
                        retry_count, "Exit order failed, counted toward circuit breaker"
                    );
                } else {
                    info!(
                        placeholder_id,
                        ?category,
                        retry_count,
                        "Exit order failed (not counted toward circuit breaker)"
                    );
                }

                self.update_entry_to_failed(placeholder_id, &message, retry_count);

                error!(
                    placeholder_id,
                    error = %message,
                    "Failed to place exit order"
                );
                PlacementResult::failed(
                    placeholder_id.to_string(),
                    entry.order_type,
                    message,
                    retry_count,
                )
            }
        }
    }

    /// Handle the broker refusing an exit for its size or as a wash trade.
    ///
    /// Reported as failed either way, so the strategy hears that the position is
    /// unprotected. After a partial fill the entry keeps its status, because the
    /// next fill places it again; after a full fill nothing would, so it is `Failed`.
    fn handle_refusal(
        &self,
        placeholder_id: &str,
        entry: &ExitEntry,
        error: String,
        retry_count: u32,
        is_partial_fill: bool,
    ) -> PlacementResult {
        warn!(
            placeholder_id,
            error = %error,
            retry_on_next_fill = is_partial_fill,
            "Exit order refused (not counted toward circuit breaker)"
        );
        if !is_partial_fill {
            self.update_entry_to_failed(placeholder_id, &error, retry_count);
        }
        PlacementResult::failed(
            placeholder_id.to_string(),
            entry.order_type,
            error,
            retry_count,
        )
    }

    /// Place an order with retry logic.
    async fn place_order_with_retry(
        &self,
        order: &OrderRequest,
        adapter: &dyn TradingAdapter,
        placeholder_id: &str,
        _entry: &ExitEntry,
    ) -> Result<(crate::models::Order, u32), (PlaceOrderError, u32)> {
        let max_attempts = self.config.retry_delays.len() + 1;
        let mut retry_count: u32 = 0;

        for attempt in 0..max_attempts {
            match adapter.submit_order(order).await {
                Ok(order_handle) => match adapter.get_order(&order_handle.id).await {
                    Ok(full_order) => {
                        return Ok((full_order, retry_count));
                    }
                    Err(e) => {
                        // Build a minimal order from the handle if we can't fetch details
                        let fallback_order = crate::models::Order {
                            id: order_handle.id.clone(),
                            client_order_id: order.client_order_id.clone(),
                            symbol: order.symbol.clone(),
                            side: order.side,
                            order_type: order.order_type,
                            quantity: order.quantity,
                            filled_quantity: Decimal::ZERO,
                            remaining_quantity: order.quantity,
                            limit_price: order.limit_price,
                            stop_price: order.stop_price,
                            stop_loss: order.stop_loss,
                            take_profit: order.take_profit,
                            trailing_distance: order.trailing_distance,
                            trailing_type: order.trailing_type,
                            average_fill_price: None,
                            status: order_handle.status,
                            reject_reason: None,
                            position_id: order.position_id.clone(),
                            parent_order_id: None,
                            reduce_only: Some(order.reduce_only),
                            post_only: Some(order.post_only),
                            hidden: Some(order.hidden),
                            display_quantity: order.display_quantity,
                            oco_group_id: order.oco_group_id.clone(),
                            correlation_id: None,
                            time_in_force: order.time_in_force,
                            created_at: Utc::now(),
                            updated_at: Utc::now(),
                        };
                        warn!(
                            placeholder_id,
                            order_id = %order_handle.id,
                            error = %e,
                            "Order placed but could not fetch full details"
                        );
                        return Ok((fallback_order, retry_count));
                    }
                },
                Err(e) => {
                    if let Some((place_err, count)) = self.classify_and_handle_placement_error(
                        &e,
                        order,
                        attempt,
                        placeholder_id,
                        retry_count,
                    ) {
                        return Err((place_err, count));
                    }
                    // If None was returned, the error was retryable and we should continue
                    retry_count = u32::try_from(attempt + 1).unwrap_or(u32::MAX);
                    let delay = self.config.retry_delays[attempt];
                    warn!(
                        placeholder_id,
                        attempt = attempt + 1,
                        max_attempts,
                        delay_ms = delay.as_millis(),
                        error = %e,
                        "Order placement failed, retrying"
                    );
                    tokio::time::sleep(delay).await;
                }
            }
        }

        // If we get here, we've somehow exhausted the loop without returning.
        Err((
            PlaceOrderError::Failed {
                message: "Exhausted all retry attempts".to_string(),
                retry_count,
                category: ErrorCategory::InfrastructureFailure,
            },
            retry_count,
        ))
    }

    /// Classify a placement error and return early if it is non-retryable.
    ///
    /// Returns `Some((error, retry_count))` if the caller should return immediately,
    /// or `None` if the error is retryable and the loop should continue.
    fn classify_and_handle_placement_error(
        &self,
        e: &GatewayError,
        order: &OrderRequest,
        attempt: usize,
        _placeholder_id: &str,
        retry_count: u32,
    ) -> Option<(PlaceOrderError, u32)> {
        let error_str = e.to_string();
        let error_str_lower = error_str.to_lowercase();

        if error_str_lower.contains("insufficient")
            || error_str_lower.contains("balance")
            || error_str_lower.contains("not enough")
        {
            let available_quantity = parse_available_quantity(&error_str);

            return Some((
                PlaceOrderError::InsufficientBalance {
                    message: error_str,
                    requested_quantity: order.quantity,
                    available_quantity,
                },
                retry_count,
            ));
        }

        if error_str_lower.contains("wash") || error_str_lower.contains("self-trade") {
            return Some((
                PlaceOrderError::WashTrade {
                    message: e.to_string(),
                },
                retry_count,
            ));
        }

        // If this was the last attempt, classify and return the error
        if attempt >= self.config.retry_delays.len() {
            let current_retry_count = u32::try_from(attempt + 1).unwrap_or(u32::MAX);
            let category = classify_error(e);
            return Some((
                PlaceOrderError::Failed {
                    message: e.to_string(),
                    retry_count: current_retry_count,
                    category,
                },
                current_retry_count,
            ));
        }

        // Retryable -- caller should continue the loop
        None
    }

    /// Build an exit order request with the specified quantity.
    ///
    /// `existing_order_count` is the number of actual orders already placed for
    /// this exit entry. Used to generate unique-but-deterministic `client_order_id`
    /// values across partial fills while preserving idempotency within retries.
    pub(super) fn build_exit_order_request(
        entry: &ExitEntry,
        quantity: Decimal,
        existing_order_count: usize,
        position_id: Option<&str>,
    ) -> OrderRequest {
        use crate::models::{OrderType, TimeInForce};

        let (order_type, stop_price, limit_price) = match entry.order_type {
            ExitLegType::StopLoss => entry.limit_price.map_or(
                (OrderType::Stop, Some(entry.trigger_price), None),
                |limit| (OrderType::StopLimit, Some(entry.trigger_price), Some(limit)),
            ),
            ExitLegType::TakeProfit => (OrderType::Limit, None, Some(entry.trigger_price)),
        };

        // Seed the wire client_order_id from the parent's client-assigned id when
        // it carried one, so the exit id is deterministic and identical across
        // legs regardless of the per-leg server-assigned `primary_order_id`. Fall
        // back to the server id when the parent had no (or an empty) client id.
        let id_seed = entry
            .parent_client_order_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .unwrap_or(&entry.primary_order_id);
        let suffix = entry.order_type.client_order_suffix();
        let client_order_id = if existing_order_count == 0 {
            format!("{id_seed}-{suffix}")
        } else {
            format!("{id_seed}-{suffix}-{existing_order_count}")
        };

        OrderRequest {
            symbol: entry.symbol.clone(),
            side: entry.side,
            quantity,
            order_type,
            time_in_force: TimeInForce::Gtc,
            limit_price,
            stop_price,
            client_order_id: Some(client_order_id),
            trailing_distance: None,
            trailing_type: None,
            stop_loss: None,
            take_profit: None,
            position_id: position_id.map(ToString::to_string),
            display_quantity: None,
            margin_mode: None,
            leverage: None,
            oco_group_id: None,
            hidden: false,
            post_only: false,
            // Only meaningful alongside a position: a hedging provider rejects a
            // reduce-only order that names no position to reduce. This assumes
            // any provider reporting a position id also accepts reduce_only --
            // there is no capability gate for the pair.
            reduce_only: position_id.is_some(),
        }
    }

    /// Record the position this leg protects, learned from the entry's fill.
    ///
    /// Kept on the entry so a later `PATCH /positions/{id}` can resolve which
    /// resting order to move.
    fn record_position_id(&self, placeholder_id: &str, position_id: Option<&str>) {
        let Some(position_id) = position_id else {
            return;
        };
        if let Some(mut entry) = self.pending_by_placeholder.get_mut(placeholder_id) {
            entry.position_id = Some(position_id.to_string());
        }
    }

    /// Update last attempted fill quantity for wash trade prevention.
    pub(super) fn update_last_attempted_fill_qty(&self, placeholder_id: &str, fill_qty: &Decimal) {
        if let Some(mut entry) = self.pending_by_placeholder.get_mut(placeholder_id) {
            entry.last_attempted_fill_qty = Some(*fill_qty);
            entry.updated_at = Some(Utc::now());
        }
    }

    /// Update entry state for partial fill.
    pub(super) fn update_entry_partial_fill(
        &self,
        placeholder_id: &str,
        new_order: ActualOrder,
        filled_qty: Decimal,
        total_qty: Decimal,
    ) {
        if let Some(mut entry) = self.pending_by_placeholder.get_mut(placeholder_id) {
            let entry = entry.value_mut();

            match &mut entry.status {
                ExitEntryStatus::Pending => {
                    entry.status = ExitEntryStatus::PartiallyTriggered {
                        filled_qty,
                        total_qty,
                        actual_orders: smallvec![new_order],
                    };
                }
                ExitEntryStatus::PartiallyTriggered {
                    filled_qty: existing_filled,
                    actual_orders,
                    ..
                } => {
                    *existing_filled = filled_qty;
                    actual_orders.push(new_order);
                }
                _ => {
                    debug!(
                        placeholder_id,
                        "Ignoring partial fill update to terminal state"
                    );
                }
            }
            entry.updated_at = Some(Utc::now());
        }
    }

    /// Update entry state to Placed (full fill complete). `new_order` is `None` when the
    /// orders already live cover the last fill.
    fn update_entry_to_placed(&self, placeholder_id: &str, new_order: Option<ActualOrder>) {
        if let Some(mut entry) = self.pending_by_placeholder.get_mut(placeholder_id) {
            let entry = entry.value_mut();

            let mut all_orders = match &entry.status {
                ExitEntryStatus::PartiallyTriggered { actual_orders, .. } => actual_orders.clone(),
                _ => smallvec![],
            };
            all_orders.extend(new_order);

            entry.status = ExitEntryStatus::Placed {
                actual_orders: all_orders,
            };
            entry.updated_at = Some(Utc::now());
        }
    }

    /// Update entry state to Failed, preserving any existing actual orders.
    pub(super) fn update_entry_to_failed(
        &self,
        placeholder_id: &str,
        error_message: &str,
        retry_count: u32,
    ) {
        if let Some(mut entry) = self.pending_by_placeholder.get_mut(placeholder_id) {
            let existing_orders = match &entry.status {
                ExitEntryStatus::PartiallyTriggered { actual_orders, .. }
                | ExitEntryStatus::Placed { actual_orders } => actual_orders.clone(),
                _ => smallvec![],
            };
            entry.set_status(ExitEntryStatus::Failed {
                error: error_message.to_string(),
                retry_count,
                failed_at: Utc::now(),
                actual_orders: existing_orders,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exit_management::ExitEntryParams;
    use crate::models::{Side, TradingPlatform};
    use rust_decimal_macros::dec;

    #[test]
    fn test_classify_network_error_default() {
        let error = GatewayError::ProviderError {
            message: "Connection refused".to_string(),
            provider: Some("alpaca".to_string()),
            source: None,
        };
        assert_eq!(classify_error(&error), ErrorCategory::InfrastructureFailure);
    }

    #[test]
    fn test_error_category_should_count_infrastructure() {
        assert!(ErrorCategory::InfrastructureFailure.should_count_toward_breaker());
    }

    #[test]
    fn test_error_category_should_not_count_rate_limited() {
        assert!(!ErrorCategory::RateLimited.should_count_toward_breaker());
    }

    #[test]
    fn test_error_category_should_not_count_exchange_unavailable() {
        assert!(!ErrorCategory::ExchangeUnavailable.should_count_toward_breaker());
    }

    #[test]
    fn test_build_exit_order_sets_client_order_id_for_stop_loss() {
        let entry = ExitEntry::new(ExitEntryParams {
            primary_order_id: "primary-order-123".to_string(),
            parent_client_order_id: None,
            order_type: ExitLegType::StopLoss,
            symbol: "BTC/USDT".to_string(),
            side: Side::Sell,
            trigger_price: dec!(50000),
            limit_price: None,
            quantity: dec!(1),
            platform: TradingPlatform::BinanceSpotLive,
        });

        let order = ExitHandler::build_exit_order_request(&entry, dec!(1), 0, None);

        assert_eq!(
            order.client_order_id,
            Some("primary-order-123-sl".to_string()),
            "Stop-loss exit order should have deterministic client_order_id"
        );
    }

    #[test]
    fn test_build_exit_order_sets_client_order_id_for_take_profit() {
        let entry = ExitEntry::new(ExitEntryParams {
            primary_order_id: "primary-order-456".to_string(),
            parent_client_order_id: None,
            order_type: ExitLegType::TakeProfit,
            symbol: "BTC/USDT".to_string(),
            side: Side::Sell,
            trigger_price: dec!(60000),
            limit_price: None,
            quantity: dec!(1),
            platform: TradingPlatform::BinanceSpotLive,
        });

        let order = ExitHandler::build_exit_order_request(&entry, dec!(1), 0, None);

        assert_eq!(
            order.client_order_id,
            Some("primary-order-456-tp".to_string()),
            "Take-profit exit order should have deterministic client_order_id"
        );
    }

    #[test]
    fn test_build_exit_order_client_order_id_is_deterministic() {
        let entry = ExitEntry::new(ExitEntryParams {
            primary_order_id: "order-789".to_string(),
            parent_client_order_id: None,
            order_type: ExitLegType::StopLoss,
            symbol: "ETH/USDT".to_string(),
            side: Side::Sell,
            trigger_price: dec!(3000),
            limit_price: None,
            quantity: dec!(2),
            platform: TradingPlatform::AlpacaLive,
        });

        let order1 = ExitHandler::build_exit_order_request(&entry, dec!(2), 0, None);
        let order2 = ExitHandler::build_exit_order_request(&entry, dec!(2), 0, None);

        assert_eq!(
            order1.client_order_id, order2.client_order_id,
            "Same inputs must produce same client_order_id for idempotency"
        );
    }

    #[test]
    fn test_build_exit_order_partial_fills_get_unique_client_order_ids() {
        let entry = ExitEntry::new(ExitEntryParams {
            primary_order_id: "order-999".to_string(),
            parent_client_order_id: None,
            order_type: ExitLegType::StopLoss,
            symbol: "BTC/USDT".to_string(),
            side: Side::Sell,
            trigger_price: dec!(50000),
            limit_price: None,
            quantity: dec!(1),
            platform: TradingPlatform::BinanceSpotLive,
        });

        let first = ExitHandler::build_exit_order_request(&entry, dec!(0.5), 0, None);
        let second = ExitHandler::build_exit_order_request(&entry, dec!(0.3), 1, None);
        let third = ExitHandler::build_exit_order_request(&entry, dec!(0.2), 2, None);

        assert_eq!(
            first.client_order_id,
            Some("order-999-sl".to_string()),
            "First exit order uses base format"
        );
        assert_eq!(
            second.client_order_id,
            Some("order-999-sl-1".to_string()),
            "Second partial fill appends sequence number"
        );
        assert_eq!(
            third.client_order_id,
            Some("order-999-sl-2".to_string()),
            "Third partial fill appends sequence number"
        );

        // All three must be unique to avoid provider duplicate rejection
        assert_ne!(first.client_order_id, second.client_order_id);
        assert_ne!(second.client_order_id, third.client_order_id);
        assert_ne!(first.client_order_id, third.client_order_id);
    }

    #[test]
    fn test_build_exit_order_seeds_client_order_id_from_parent_client_id() {
        // Parent carried a client-assigned id; the synthesized exit must derive
        // its wire client_order_id from that, NOT from the server-assigned
        // primary_order_id, so the id matches across legs.
        let entry = ExitEntry::new(ExitEntryParams {
            primary_order_id: "server-assigned-987".to_string(),
            parent_client_order_id: Some("canary-1-phase-2-3".to_string()),
            order_type: ExitLegType::TakeProfit,
            symbol: "EUR/USD".to_string(),
            side: Side::Sell,
            trigger_price: dec!(1.2),
            limit_price: None,
            quantity: dec!(1000),
            platform: TradingPlatform::OandaLive,
        });

        let order = ExitHandler::build_exit_order_request(&entry, dec!(1000), 0, None);

        assert_eq!(
            order.client_order_id,
            Some("canary-1-phase-2-3-tp".to_string()),
            "Exit id must derive from the parent's client_order_id, not the server order id"
        );
    }

    #[test]
    fn test_build_exit_order_parent_client_id_independent_of_server_id() {
        // Two legs with different server order ids but the same parent client id
        // must produce the same exit client_order_id.
        let leg_a = ExitEntry::new(ExitEntryParams {
            primary_order_id: "live-server-id".to_string(),
            parent_client_order_id: Some("canary-7-phase-0-1".to_string()),
            order_type: ExitLegType::StopLoss,
            symbol: "EUR/USD".to_string(),
            side: Side::Sell,
            trigger_price: dec!(1.1),
            limit_price: None,
            quantity: dec!(500),
            platform: TradingPlatform::OandaLive,
        });
        let leg_b = ExitEntry::new(ExitEntryParams {
            primary_order_id: "backtest-server-id".to_string(),
            parent_client_order_id: Some("canary-7-phase-0-1".to_string()),
            order_type: ExitLegType::StopLoss,
            symbol: "EUR/USD".to_string(),
            side: Side::Sell,
            trigger_price: dec!(1.1),
            limit_price: None,
            quantity: dec!(500),
            platform: TradingPlatform::Tektii,
        });

        let order_a = ExitHandler::build_exit_order_request(&leg_a, dec!(500), 0, None);
        let order_b = ExitHandler::build_exit_order_request(&leg_b, dec!(500), 0, None);

        assert_eq!(
            order_a.client_order_id,
            Some("canary-7-phase-0-1-sl".to_string())
        );
        assert_eq!(
            order_a.client_order_id, order_b.client_order_id,
            "Exit id must be identical across legs when the parent client id matches"
        );
    }

    #[test]
    fn test_build_exit_order_falls_back_to_server_id_without_parent_client_id() {
        // No parent client id -> preserve today's server-id-based behaviour.
        let entry = ExitEntry::new(ExitEntryParams {
            primary_order_id: "server-only-555".to_string(),
            parent_client_order_id: None,
            order_type: ExitLegType::StopLoss,
            symbol: "BTC/USDT".to_string(),
            side: Side::Sell,
            trigger_price: dec!(50000),
            limit_price: None,
            quantity: dec!(1),
            platform: TradingPlatform::BinanceSpotLive,
        });

        let order = ExitHandler::build_exit_order_request(&entry, dec!(1), 0, None);

        assert_eq!(
            order.client_order_id,
            Some("server-only-555-sl".to_string()),
            "Without a parent client id, the exit id falls back to the server order id"
        );
    }

    #[test]
    fn test_build_exit_order_empty_parent_client_id_falls_back_to_server_id() {
        // An empty client_order_id is treated as absent, so it must not produce a
        // degenerate "-sl" seed -- fall back to the server order id instead.
        let entry = ExitEntry::new(ExitEntryParams {
            primary_order_id: "server-fallback-42".to_string(),
            parent_client_order_id: Some(String::new()),
            order_type: ExitLegType::StopLoss,
            symbol: "BTC/USDT".to_string(),
            side: Side::Sell,
            trigger_price: dec!(50000),
            limit_price: None,
            quantity: dec!(1),
            platform: TradingPlatform::BinanceSpotLive,
        });

        let order = ExitHandler::build_exit_order_request(&entry, dec!(1), 0, None);

        assert_eq!(
            order.client_order_id,
            Some("server-fallback-42-sl".to_string()),
            "Empty parent client id must fall back to the server order id, not yield '-sl'"
        );
    }

    #[test]
    fn test_build_exit_order_parent_client_id_preserves_partial_fill_suffix() {
        // Partial-fill uniqueness suffixing must still hold when seeded from the
        // parent client id.
        let entry = ExitEntry::new(ExitEntryParams {
            primary_order_id: "server-id-irrelevant".to_string(),
            parent_client_order_id: Some("canary-3-phase-1-0".to_string()),
            order_type: ExitLegType::StopLoss,
            symbol: "BTC/USDT".to_string(),
            side: Side::Sell,
            trigger_price: dec!(50000),
            limit_price: None,
            quantity: dec!(1),
            platform: TradingPlatform::BinanceSpotLive,
        });

        let first = ExitHandler::build_exit_order_request(&entry, dec!(0.5), 0, None);
        let second = ExitHandler::build_exit_order_request(&entry, dec!(0.3), 1, None);
        let third = ExitHandler::build_exit_order_request(&entry, dec!(0.2), 2, None);

        assert_eq!(
            first.client_order_id,
            Some("canary-3-phase-1-0-sl".to_string())
        );
        assert_eq!(
            second.client_order_id,
            Some("canary-3-phase-1-0-sl-1".to_string())
        );
        assert_eq!(
            third.client_order_id,
            Some("canary-3-phase-1-0-sl-2".to_string())
        );
        assert_ne!(first.client_order_id, second.client_order_id);
        assert_ne!(second.client_order_id, third.client_order_id);
    }

    fn create_test_handler() -> ExitHandler {
        ExitHandler::with_defaults(TradingPlatform::BinanceSpotLive)
    }

    fn create_test_entry_with_status(
        primary_order_id: &str,
        order_type: ExitLegType,
        symbol: &str,
        status: ExitEntryStatus,
    ) -> ExitEntry {
        let mut entry = ExitEntry::new(ExitEntryParams {
            primary_order_id: primary_order_id.to_string(),
            parent_client_order_id: None,
            order_type,
            symbol: symbol.to_string(),
            side: Side::Sell,
            trigger_price: dec!(50000),
            limit_price: None,
            quantity: dec!(1),
            platform: TradingPlatform::BinanceSpotLive,
        });
        entry.set_status(status);
        entry
    }

    #[test]
    fn test_update_entry_to_failed_preserves_actual_orders_from_partially_triggered() {
        let handler = create_test_handler();

        let existing_order = ActualOrder {
            order_id: "exit-order-123".to_string(),
            quantity: dec!(0.5),
            placed_at: Utc::now(),
            status: ActualOrderStatus::Open,
            leg_type: ExitLegType::StopLoss,
        };

        let entry = create_test_entry_with_status(
            "primary-1",
            ExitLegType::StopLoss,
            "BTCUSDT",
            ExitEntryStatus::PartiallyTriggered {
                filled_qty: dec!(0.5),
                total_qty: dec!(1.0),
                actual_orders: smallvec![existing_order],
            },
        );

        let placeholder_id = entry.placeholder_id.clone();
        handler.insert_entry(entry);

        // Transition to Failed
        handler.update_entry_to_failed(&placeholder_id, "Connection timeout", 3);

        // Verify the Failed state preserves actual_orders
        let status = handler
            .get_status(&placeholder_id)
            .expect("entry should exist");
        match status {
            ExitEntryStatus::Failed {
                actual_orders,
                error,
                retry_count,
                ..
            } => {
                assert_eq!(
                    actual_orders.len(),
                    1,
                    "Should preserve the 1 existing order"
                );
                assert_eq!(actual_orders[0].order_id, "exit-order-123");
                assert_eq!(actual_orders[0].quantity, dec!(0.5));
                assert_eq!(error, "Connection timeout");
                assert_eq!(retry_count, 3);
            }
            other => panic!("Expected Failed status, got: {other:?}"),
        }
    }

    #[test]
    fn test_update_entry_to_failed_from_pending_has_empty_actual_orders() {
        let handler = create_test_handler();

        let entry = create_test_entry_with_status(
            "primary-2",
            ExitLegType::TakeProfit,
            "ETHUSDT",
            ExitEntryStatus::Pending,
        );

        let placeholder_id = entry.placeholder_id.clone();
        handler.insert_entry(entry);

        handler.update_entry_to_failed(&placeholder_id, "Network error", 2);

        let status = handler
            .get_status(&placeholder_id)
            .expect("entry should exist");
        match status {
            ExitEntryStatus::Failed {
                actual_orders,
                error,
                ..
            } => {
                assert!(
                    actual_orders.is_empty(),
                    "Pending entry has no orders to preserve"
                );
                assert_eq!(error, "Network error");
            }
            other => panic!("Expected Failed status, got: {other:?}"),
        }
    }

    #[test]
    fn test_get_actual_orders_from_entry_returns_orders_from_failed() {
        let _handler = create_test_handler();

        let existing_order = ActualOrder {
            order_id: "exit-order-456".to_string(),
            quantity: dec!(0.3),
            placed_at: Utc::now(),
            status: ActualOrderStatus::Open,
            leg_type: ExitLegType::StopLoss,
        };

        let entry = create_test_entry_with_status(
            "primary-3",
            ExitLegType::StopLoss,
            "BTCUSDT",
            ExitEntryStatus::Failed {
                error: "Some error".to_string(),
                retry_count: 1,
                failed_at: Utc::now(),
                actual_orders: smallvec![existing_order],
            },
        );

        let orders = ExitHandler::get_actual_orders_from_entry(&entry);
        assert_eq!(orders.len(), 1, "Should return orders from Failed state");
        assert_eq!(orders[0].order_id, "exit-order-456");
        assert_eq!(
            orders[0].quantity,
            dec!(0.3),
            "Quantity should be preserved"
        );
        assert_eq!(
            orders[0].leg_type,
            ExitLegType::StopLoss,
            "Leg type should be preserved"
        );
    }

    #[test]
    fn test_update_entry_to_failed_preserves_actual_orders_from_placed() {
        let handler = create_test_handler();

        let existing_order = ActualOrder {
            order_id: "exit-order-789".to_string(),
            quantity: dec!(1.0),
            placed_at: Utc::now(),
            status: ActualOrderStatus::Open,
            leg_type: ExitLegType::TakeProfit,
        };

        let entry = create_test_entry_with_status(
            "primary-4",
            ExitLegType::TakeProfit,
            "ETHUSDT",
            ExitEntryStatus::Placed {
                actual_orders: smallvec![existing_order],
            },
        );

        let placeholder_id = entry.placeholder_id.clone();
        handler.insert_entry(entry);

        handler.update_entry_to_failed(&placeholder_id, "Late confirmation failure", 2);

        let status = handler
            .get_status(&placeholder_id)
            .expect("entry should exist");
        match status {
            ExitEntryStatus::Failed {
                actual_orders,
                error,
                ..
            } => {
                assert_eq!(
                    actual_orders.len(),
                    1,
                    "Should preserve the order from Placed state"
                );
                assert_eq!(actual_orders[0].order_id, "exit-order-789");
                assert_eq!(error, "Late confirmation failure");
            }
            other => panic!("Expected Failed status, got: {other:?}"),
        }
    }

    #[test]
    fn test_update_entry_to_failed_preserves_multiple_actual_orders() {
        let handler = create_test_handler();

        let orders = smallvec![
            ActualOrder {
                order_id: "exit-order-a".to_string(),
                quantity: dec!(0.3),
                placed_at: Utc::now(),
                status: ActualOrderStatus::Open,
                leg_type: ExitLegType::StopLoss,
            },
            ActualOrder {
                order_id: "exit-order-b".to_string(),
                quantity: dec!(0.4),
                placed_at: Utc::now(),
                status: ActualOrderStatus::Open,
                leg_type: ExitLegType::StopLoss,
            },
            ActualOrder {
                order_id: "exit-order-c".to_string(),
                quantity: dec!(0.3),
                placed_at: Utc::now(),
                status: ActualOrderStatus::Open,
                leg_type: ExitLegType::StopLoss,
            },
        ];

        let entry = create_test_entry_with_status(
            "primary-5",
            ExitLegType::StopLoss,
            "BTCUSDT",
            ExitEntryStatus::PartiallyTriggered {
                filled_qty: dec!(1.0),
                total_qty: dec!(1.0),
                actual_orders: orders,
            },
        );

        let placeholder_id = entry.placeholder_id.clone();
        handler.insert_entry(entry);

        handler.update_entry_to_failed(&placeholder_id, "Network timeout on 4th fill", 5);

        let status = handler
            .get_status(&placeholder_id)
            .expect("entry should exist");
        match status {
            ExitEntryStatus::Failed { actual_orders, .. } => {
                assert_eq!(
                    actual_orders.len(),
                    3,
                    "Should preserve all 3 orders from PartiallyTriggered"
                );
                assert_eq!(actual_orders[0].order_id, "exit-order-a");
                assert_eq!(actual_orders[1].order_id, "exit-order-b");
                assert_eq!(actual_orders[2].order_id, "exit-order-c");
            }
            other => panic!("Expected Failed status, got: {other:?}"),
        }
    }
}
