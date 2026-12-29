//! Cancellation and cleanup of exit orders.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use chrono::Utc;
use smallvec::SmallVec;
use tracing::{debug, error, info, warn};

use crate::adapter::TradingAdapter;
use crate::circuit_breaker::without_counting_failures;
use crate::error::GatewayError;
use crate::limit_close::closing_side;
use crate::models::{PositionSide, same_symbol};

use super::fill_handler::EARLY_EVENT_TTL;
use super::{
    ActualOrder, CancelExitResultInternal, CancellationReason, CancelledExitInfo, ExitEntry,
    ExitEntryStatus,
};

use super::ExitHandler;
use super::handler::ReplacedExits;

/// Most time a position close spends following up cancels that failed. The task
/// doing it handles every symbol's events, and one request can hang for 30 s.
const CANCEL_FOLLOW_UP_LIMIT: Duration = Duration::from_secs(5);

impl ExitHandler {
    /// Cancel a pending SL/TP entry by placeholder ID.
    ///
    /// Returns information about what action the caller needs to take:
    /// - `CancelledPending`: Entry was pending, now cancelled (no further action)
    /// - `NeedsCancelAtProvider`: Entry was placed, caller must cancel at exchange
    /// - `NeedsCancelPartiallyTriggered`: Some orders placed, cancel at exchange
    /// - `NeedsCancelFailed`: Failed entry has live orders that need cancellation
    /// - `AlreadyTerminal`: Entry already in terminal state
    pub fn cancel_entry(
        &self,
        placeholder_id: &str,
    ) -> Result<CancelExitResultInternal, GatewayError> {
        // Read entry data and status into locals, releasing the DashMap guard quickly.
        let entry_ref = self
            .pending_by_placeholder
            .get(placeholder_id)
            .ok_or_else(|| GatewayError::OrderNotFound {
                id: placeholder_id.to_string(),
            })?;

        let info = CancelledExitInfo {
            placeholder_id: placeholder_id.to_string(),
            primary_order_id: entry_ref.primary_order_id.clone(),
            leg_type: entry_ref.order_type,
            platform: entry_ref.platform.to_string(),
            symbol: entry_ref.symbol.clone(),
            side: entry_ref.side,
            trigger_price: entry_ref.trigger_price,
            quantity: entry_ref.quantity,
        };
        let status_snapshot = entry_ref.status.clone();
        drop(entry_ref);

        match &status_snapshot {
            ExitEntryStatus::Pending => {
                if let Some(mut entry_ref) = self.pending_by_placeholder.get_mut(placeholder_id) {
                    entry_ref.set_status(ExitEntryStatus::Cancelled {
                        cancelled_at: Utc::now(),
                        reason: CancellationReason::UserRequested,
                    });
                }
                debug!(placeholder_id, "Pending SL/TP entry cancelled");
                Ok(CancelExitResultInternal::CancelledPending(info))
            }

            ExitEntryStatus::PartiallyTriggered { actual_orders, .. } => {
                if actual_orders.is_empty() {
                    if let Some(mut entry_ref) = self.pending_by_placeholder.get_mut(placeholder_id)
                    {
                        entry_ref.set_status(ExitEntryStatus::Cancelled {
                            cancelled_at: Utc::now(),
                            reason: CancellationReason::UserRequested,
                        });
                    }
                    debug!(
                        placeholder_id,
                        "Partially triggered SL/TP cancelled (no orders yet)"
                    );
                    Ok(CancelExitResultInternal::CancelledPending(info))
                } else {
                    let result = CancelExitResultInternal::NeedsCancelPartiallyTriggered {
                        actual_orders: actual_orders.clone(),
                        info,
                    };
                    debug!(
                        placeholder_id,
                        num_orders = actual_orders.len(),
                        "Needs exchange cancellation"
                    );
                    Ok(result)
                }
            }

            ExitEntryStatus::Placed { actual_orders } => {
                let result = CancelExitResultInternal::NeedsCancelAtProvider {
                    actual_orders: actual_orders.clone(),
                    info,
                };
                debug!(
                    placeholder_id,
                    num_orders = actual_orders.len(),
                    "Needs exchange cancellation"
                );
                Ok(result)
            }

            ExitEntryStatus::Failed { actual_orders, .. } if !actual_orders.is_empty() => {
                let result = CancelExitResultInternal::NeedsCancelFailed {
                    actual_orders: actual_orders.clone(),
                    info,
                };
                debug!(
                    placeholder_id,
                    num_orders = actual_orders.len(),
                    "Failed entry has live orders that need exchange cancellation"
                );
                Ok(result)
            }

            status @ (ExitEntryStatus::Failed { .. }
            | ExitEntryStatus::Cancelled { .. }
            | ExitEntryStatus::Expired { .. }) => {
                debug!(placeholder_id, ?status, "Already in terminal state");
                Ok(CancelExitResultInternal::AlreadyTerminal {
                    status: status.clone(),
                })
            }
        }
    }

    /// Release the exits waiting on a primary order that ended without opening a
    /// position.
    ///
    /// Only untouched `Pending` legs are dropped. A leg that has seen a fill, or
    /// has orders at the provider, stays tracked: it covers a real position.
    /// If the order was `rejected` and was to replace another, that one gets its
    /// exits back. Returns the placeholder IDs that were dropped.
    pub(super) async fn release_waiting_exits(
        &self,
        primary_order_id: &str,
        rejected: bool,
    ) -> Vec<String> {
        // Recorded before the lookup: the submit path registers exits first and
        // checks for this record second, so one of the two always sees the other.
        self.ended_primaries
            .retain(|_, ended_at| ended_at.elapsed() <= EARLY_EVENT_TTL);
        self.ended_primaries
            .insert(primary_order_id.to_string(), Instant::now());
        // An order that could be modified was live, so a rejection of it is not
        // taken as its end.
        if !rejected {
            self.replaced_exits.remove(primary_order_id);
        }

        // Checked before locking so an unrelated order's event never waits. With a
        // buffered fill, the submit path replays the fill first and then this.
        if !self.has_pending_for_primary(primary_order_id)
            || self.unmatched_fills.contains_key(primary_order_id)
        {
            return Vec::new();
        }

        // A fill in progress may be about to place these legs.
        let _fill_guard = self.fill_processing_lock.lock().await;
        self.ended_primaries.remove(primary_order_id);

        let released = self.drop_waiting_exits(primary_order_id);
        info!(
            primary_order_id,
            released_count = released.len(),
            "Primary order ended without opening a position — released its waiting exits"
        );
        if rejected {
            let original_id = self
                .replaced_exits
                .iter()
                .find(|replaced| replaced.replacement_id == primary_order_id)
                .map(|replaced| replaced.key().clone());
            if let Some(original_id) = original_id {
                self.restore_replaced_exits(&original_id);
            }
        }
        released.into_iter().collect()
    }

    /// Stop tracking a primary order's exits that no fill has touched, returning their
    /// placeholder IDs. The caller holds the fill-processing lock.
    pub(super) fn drop_waiting_exits(&self, primary_order_id: &str) -> HashSet<String> {
        let dropped: HashSet<String> = self
            .get_placeholders_for_primary(primary_order_id)
            .into_iter()
            .filter(|placeholder_id| {
                self.pending_by_placeholder
                    .remove_if(placeholder_id, |_, entry| entry.is_awaiting_first_fill())
                    .is_some()
            })
            .collect();
        self.remove_batch_from_secondary_index(primary_order_id, &dropped);
        dropped
    }

    /// Whether no fill of the exit's entry order has opened a position, not even one still
    /// buffered because it came before the exit was registered.
    fn is_entry_order_unfilled(&self, entry: &ExitEntry) -> bool {
        entry.is_awaiting_first_fill()
            && !self.unmatched_fills.contains_key(&entry.primary_order_id)
    }

    /// The exits still waiting for a primary order's first fill, including any set
    /// aside by an earlier modify: an order modified again was not replaced.
    #[must_use]
    pub fn waiting_exits(&self, primary_order_id: &str) -> Vec<ExitEntry> {
        let placeholder_ids = self.get_placeholders_for_primary(primary_order_id);
        if placeholder_ids.is_empty() {
            return self
                .replaced_exits
                .get(primary_order_id)
                .map(|replaced| replaced.exits.clone())
                .unwrap_or_default();
        }
        placeholder_ids
            .iter()
            .filter_map(|placeholder_id| self.get_entry(placeholder_id))
            .filter(ExitEntry::is_awaiting_first_fill)
            .collect()
    }

    /// Whether an order with tracked exits has filled at all, even if that fill is
    /// still buffered.
    #[must_use]
    pub fn has_filled(&self, primary_order_id: &str) -> bool {
        self.get_placeholders_for_primary(primary_order_id)
            .iter()
            .filter_map(|placeholder_id| self.get_entry(placeholder_id))
            .any(|entry| {
                entry.last_attempted_fill_qty.is_some()
                    || self.unmatched_fills.contains_key(primary_order_id)
            })
    }

    /// Take the exits off an order once its replacement's are registered.
    ///
    /// They stay if the order has filled at all, as they then cover a real position,
    /// or if the replacement has already ended. Otherwise they are set aside, because
    /// a broker can accept a replace and still fill the original or leave it resting.
    pub async fn detach_replaced_exits(&self, primary_order_id: &str, replacement_id: &str) {
        let _fill_guard = self.fill_processing_lock.lock().await;
        self.restore_replaced_exits(primary_order_id);

        if self.has_filled(primary_order_id) || !self.has_pending_for_primary(replacement_id) {
            return;
        }

        let placeholder_ids = self.get_placeholders_for_primary(primary_order_id);
        let waiting: Vec<ExitEntry> = placeholder_ids
            .iter()
            .filter_map(|placeholder_id| self.pending_by_placeholder.remove(placeholder_id))
            .map(|(_, entry)| entry)
            .filter(ExitEntry::is_awaiting_first_fill)
            .collect();
        self.remove_batch_from_secondary_index(
            primary_order_id,
            &placeholder_ids.into_iter().collect(),
        );

        // While the replacement's own exits are tracked, it may yet be rejected.
        self.replaced_exits.retain(|_, replaced| {
            replaced.detached_at.elapsed() <= EARLY_EVENT_TTL
                || self.has_pending_for_primary(&replaced.replacement_id)
        });
        if !waiting.is_empty() {
            self.replaced_exits.insert(
                primary_order_id.to_string(),
                ReplacedExits {
                    exits: waiting,
                    replacement_id: replacement_id.to_string(),
                    detached_at: Instant::now(),
                },
            );
        }
    }

    /// Put back the exits of a modified order that turned out not to be replaced.
    pub(super) fn restore_replaced_exits(&self, primary_order_id: &str) {
        if let Some((_, replaced)) = self.replaced_exits.remove(primary_order_id) {
            info!(
                primary_order_id,
                replacement_id = %replaced.replacement_id,
                "Modified order was not replaced — restoring its exits"
            );
            for entry in replaced.exits {
                self.insert_entry_inner(entry);
            }
        }
    }

    /// Whether the exit may protect the position that closed: it is in the symbol, would
    /// reduce that side, and is not known to protect another position. The position of
    /// an entry fill still buffered counts as known.
    fn may_protect(
        &self,
        entry: &ExitEntry,
        symbol: &str,
        side: PositionSide,
        position_id: Option<&str>,
    ) -> bool {
        if !same_symbol(&entry.symbol, symbol) || entry.side != closing_side(side) {
            return false;
        }
        let buffered = self.unmatched_fills.get(&entry.primary_order_id);
        let protected = entry
            .position_id
            .as_ref()
            .or_else(|| buffered.as_ref()?.position_id.as_ref());
        match (protected, position_id) {
            (Some(protected), Some(closed)) => protected == closed,
            _ => true,
        }
    }

    /// Cancel every SL/TP order for a symbol whose position on `side` closed.
    ///
    /// Exits that would not reduce that side are left alone: they protect a position
    /// the other way.
    /// With a `position_id`, exits known to protect another position are left alone.
    ///
    /// Exits whose own entry order has not filled yet are left alone: they protect a
    /// position that does not exist yet, not the one that closed.
    ///
    /// An exit is marked `Cancelled`, and returned, only once none of its orders can
    /// still be live. Otherwise it stays tracked with the orders that may be, so the
    /// next close of a position on that side tries them again.
    ///
    /// Holds the fill-processing lock, so no order is placed for these exits between
    /// reading which orders to cancel and recording the outcome.
    pub async fn cancel_for_position_close_internal(
        &self,
        symbol: &str,
        side: PositionSide,
        position_id: Option<&str>,
        adapter: &dyn TradingAdapter,
    ) -> Vec<CancelledExitInfo> {
        let _fill_guard = self.fill_processing_lock.lock().await;

        // A failed exit with nothing to cancel is over too. Left `Failed`, the next
        // reconnect would announce a position that no longer exists as unprotected.
        for mut entry in self.pending_by_placeholder.iter_mut() {
            let failed = matches!(entry.status, ExitEntryStatus::Failed { .. });
            if failed
                && entry.status.finished_at().is_some()
                && self.may_protect(&entry, symbol, side, position_id)
            {
                entry.set_status(ExitEntryStatus::Cancelled {
                    cancelled_at: Utc::now(),
                    reason: CancellationReason::PositionClosed,
                });
            }
        }

        let entries_to_cancel: Vec<(String, Vec<String>)> = self
            .pending_by_placeholder
            .iter()
            .filter(|entry| self.may_protect(entry, symbol, side, position_id))
            .filter_map(|entry| {
                let e = entry.value();
                if self.is_entry_order_unfilled(e) {
                    return None;
                }

                let order_ids: Vec<String> = e
                    .status
                    .actual_orders()
                    .iter()
                    .filter(|order| !order.is_terminal())
                    .map(|order| order.order_id.clone())
                    .collect();
                match &e.status {
                    ExitEntryStatus::Cancelled { .. } | ExitEntryStatus::Expired { .. } => None,
                    _ => Some((entry.key().clone(), order_ids)),
                }
            })
            .collect();

        if entries_to_cancel.is_empty() {
            info!(
                symbol,
                "No pending SL/TP orders to cancel for position close"
            );
            return Vec::new();
        }

        info!(
            symbol,
            count = entries_to_cancel.len(),
            "Cancelling SL/TP orders before position close"
        );

        let mut cancelled_entries = Vec::new();

        let order_ids: Vec<&str> = entries_to_cancel
            .iter()
            .flat_map(|(_, order_ids)| order_ids.iter().map(String::as_str))
            .collect();
        let finished = self.cancel_orders_with_retry(&order_ids, adapter).await;

        for (placeholder_id, _) in entries_to_cancel {
            if let Some(mut entry) = self.pending_by_placeholder.get_mut(&placeholder_id) {
                let live_orders: SmallVec<[ActualOrder; 4]> = entry
                    .status
                    .actual_orders()
                    .iter()
                    .filter(|order| !order.is_terminal() && !finished.contains(&order.order_id))
                    .cloned()
                    .collect();

                if !live_orders.is_empty() {
                    error!(
                        placeholder_id,
                        symbol,
                        order_ids = ?live_orders.iter().map(|o| &o.order_id).collect::<Vec<_>>(),
                        "Exit orders may still be live after their position closed — \
                         cancel them at the broker"
                    );
                    // The exit's job is done, so further fills of its parent must not
                    // place more orders, just as when the cancel succeeds.
                    entry.last_attempted_fill_qty = Some(entry.quantity);
                    entry.set_status(ExitEntryStatus::Placed {
                        actual_orders: live_orders,
                    });
                    continue;
                }

                cancelled_entries.push(CancelledExitInfo {
                    placeholder_id: placeholder_id.clone(),
                    primary_order_id: entry.primary_order_id.clone(),
                    leg_type: entry.order_type,
                    platform: entry.platform.to_string(),
                    symbol: entry.symbol.clone(),
                    side: entry.side,
                    trigger_price: entry.trigger_price,
                    quantity: entry.quantity,
                });

                entry.set_status(ExitEntryStatus::Cancelled {
                    cancelled_at: Utc::now(),
                    reason: CancellationReason::PositionClosed,
                });
            }
        }

        info!(
            symbol,
            cancelled_count = cancelled_entries.len(),
            "Position close SL/TP cancellation complete"
        );

        cancelled_entries
    }

    /// Cancel orders at the provider and return those known to be finished.
    ///
    /// Every order gets one cancel. Those that fail are then followed up, for a
    /// limited time and without counting toward the adapter's circuit breaker.
    async fn cancel_orders_with_retry(
        &self,
        order_ids: &[&str],
        adapter: &dyn TradingAdapter,
    ) -> HashSet<String> {
        let mut finished = HashSet::new();
        Self::cancel_unfinished(order_ids, &mut finished, adapter).await;

        let follow_up = self.follow_up_failed_cancels(order_ids, &mut finished, adapter);
        if tokio::time::timeout(CANCEL_FOLLOW_UP_LIMIT, without_counting_failures(follow_up))
            .await
            .is_err()
        {
            warn!("Ran out of time following up failed SL/TP cancels");
        }
        finished
    }

    /// Look up the orders whose cancel failed, and retry those not finished anyway.
    async fn follow_up_failed_cancels(
        &self,
        order_ids: &[&str],
        finished: &mut HashSet<String>,
        adapter: &dyn TradingAdapter,
    ) {
        let mut delays = self.config.retry_delays.iter();
        loop {
            for order_id in order_ids {
                if !finished.contains(*order_id) && Self::is_finished(order_id, adapter).await {
                    finished.insert((*order_id).to_string());
                }
            }
            if order_ids.iter().all(|id| finished.contains(*id)) {
                return;
            }
            let Some(delay) = delays.next() else {
                return;
            };
            tokio::time::sleep(*delay).await;
            Self::cancel_unfinished(order_ids, finished, adapter).await;
        }
    }

    /// Try once to cancel each order not in `finished`, adding those that succeed.
    async fn cancel_unfinished(
        order_ids: &[&str],
        finished: &mut HashSet<String>,
        adapter: &dyn TradingAdapter,
    ) {
        for order_id in order_ids {
            if finished.contains(*order_id) {
                continue;
            }
            match adapter.cancel_order(order_id).await {
                Ok(_) => {
                    debug!(order_id, "Successfully cancelled SL/TP at exchange");
                    finished.insert((*order_id).to_string());
                }
                Err(e) => warn!(order_id, error = %e, "Failed to cancel SL/TP at exchange"),
            }
        }
    }

    /// Whether the provider says the order is over. No answer is not a yes.
    async fn is_finished(order_id: &str, adapter: &dyn TradingAdapter) -> bool {
        match adapter.get_order(order_id).await {
            Ok(order) => order.status.is_terminal(),
            Err(GatewayError::OrderNotFound { .. }) => true,
            Err(e) => {
                warn!(order_id, error = %e, "Failed to look up SL/TP after a failed cancel");
                false
            }
        }
    }

    /// Remove `Failed` entries with nothing live at the provider from both indexes.
    ///
    /// Called after re-broadcasting `PositionUnprotected` on reconnect so that
    /// stale failed entries do not accumulate indefinitely. One whose order may be
    /// live is kept, and so announced again on the next reconnect, because that order
    /// still has to be cancelled when the position closes.
    pub fn clear_failed_entries_internal(&self) -> usize {
        let failed_placeholders: Vec<String> = self
            .pending_by_placeholder
            .iter()
            .filter(|entry| {
                let status = &entry.value().status;
                matches!(status, ExitEntryStatus::Failed { .. }) && status.finished_at().is_some()
            })
            .map(|entry| entry.key().clone())
            .collect();

        if failed_placeholders.is_empty() {
            return 0;
        }

        let mut primary_order_removals: HashMap<String, Vec<String>> = HashMap::new();

        for placeholder_id in &failed_placeholders {
            if let Some((_, entry)) = self.pending_by_placeholder.remove(placeholder_id) {
                primary_order_removals
                    .entry(entry.primary_order_id.clone())
                    .or_default()
                    .push(placeholder_id.clone());
            }
        }

        for (primary_order_id, removed_ids) in &primary_order_removals {
            let removed_set: HashSet<String> = removed_ids.iter().cloned().collect();
            self.remove_batch_from_secondary_index(primary_order_id, &removed_set);
        }

        let cleared_count = failed_placeholders.len();
        info!(
            cleared_count,
            "Cleared failed exit entries after rebroadcast"
        );
        cleared_count
    }

    /// Forget entries that finished more than `entry_ttl` ago.
    ///
    /// See [`ExitEntryStatus::finished_at`] for which entries count. Holds the
    /// fill-processing lock so an entry whose exit order is being placed right now
    /// is not dropped before that order is recorded on it.
    pub async fn cleanup_expired_entries(&self, entry_ttl: Duration) -> usize {
        let _fill_guard = self.fill_processing_lock.lock().await;
        let now = Utc::now();
        let mut expired_placeholders = Vec::new();

        for entry in &self.pending_by_placeholder {
            let finished_for = entry
                .status
                .finished_at()
                .and_then(|finished_at| (now - finished_at).to_std().ok());
            if finished_for.is_some_and(|age| age > entry_ttl) {
                expired_placeholders.push(entry.placeholder_id.clone());
            }
        }

        if expired_placeholders.is_empty() {
            return 0;
        }

        info!(count = expired_placeholders.len(), "Found expired entries");

        let mut primary_order_expirations: HashMap<String, Vec<String>> = HashMap::new();

        for placeholder_id in &expired_placeholders {
            if let Some((_, entry)) = self.pending_by_placeholder.remove(placeholder_id) {
                primary_order_expirations
                    .entry(entry.primary_order_id.clone())
                    .or_default()
                    .push(placeholder_id.clone());
            }
        }

        for (primary_order_id, expired_ids) in &primary_order_expirations {
            let expired_set: HashSet<String> = expired_ids.iter().cloned().collect();
            self.remove_batch_from_secondary_index(primary_order_id, &expired_set);
        }

        let cleaned_count = expired_placeholders.len();
        info!(cleaned_count, "TTL cleanup complete");
        cleaned_count
    }
}

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;
    use crate::models::{OrderRequest, Side, TradingPlatform};

    /// A modify of any order sweeps the exits set aside by earlier ones.
    #[tokio::test]
    async fn sweep_keeps_set_aside_exits_until_the_replacement_is_resolved() {
        let handler = ExitHandler::with_defaults(TradingPlatform::AlpacaPaper);
        let mut order = OrderRequest::limit("BTC/USD", Side::Buy, dec!(1), dec!(100));
        order.stop_loss = Some(dec!(90));

        handler.register("original", &order).unwrap();
        handler.register("new", &order).unwrap();
        handler.detach_replaced_exits("original", "new").await;
        let long_ago = Instant::now().checked_sub(EARLY_EVENT_TTL * 2).unwrap();
        handler
            .replaced_exits
            .get_mut("original")
            .unwrap()
            .detached_at = long_ago;

        handler.register("other-new", &order).unwrap();
        handler.detach_replaced_exits("other", "other-new").await;
        assert_eq!(handler.waiting_exits("original").len(), 1);

        handler.release_waiting_exits("new", false).await;
        handler.detach_replaced_exits("other", "other-new").await;
        assert!(handler.waiting_exits("original").is_empty());
    }
}
