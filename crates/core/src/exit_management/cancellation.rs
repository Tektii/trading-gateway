//! Cancellation and cleanup of exit orders.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use chrono::Utc;
use smallvec::SmallVec;
use tracing::{debug, error, info, warn};

use crate::adapter::TradingAdapter;
use crate::error::GatewayError;

use super::fill_handler::EARLY_EVENT_TTL;
use super::{
    ActualOrder, CancelExitResultInternal, CancellationReason, CancelledExitInfo, ExitEntryStatus,
};

use super::ExitHandler;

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

    /// Release the exits waiting on a primary order that ended without filling.
    ///
    /// Only untouched `Pending` legs are dropped. A leg that has seen a fill, or
    /// has orders at the provider, stays tracked: it covers a real position.
    /// Returns the placeholder IDs that were dropped.
    pub(super) async fn release_waiting_exits(&self, primary_order_id: &str) -> Vec<String> {
        // Recorded before the lookup: the submit path registers exits first and
        // checks for this record second, so one of the two always sees the other.
        self.ended_primaries
            .retain(|_, ended_at| ended_at.elapsed() <= EARLY_EVENT_TTL);
        self.ended_primaries
            .insert(primary_order_id.to_string(), Instant::now());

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

        let released: HashSet<String> = self
            .get_placeholders_for_primary(primary_order_id)
            .into_iter()
            .filter(|placeholder_id| {
                self.pending_by_placeholder
                    .remove_if(placeholder_id, |_, entry| {
                        entry.status == ExitEntryStatus::Pending
                            && entry.last_attempted_fill_qty.is_none()
                    })
                    .is_some()
            })
            .collect();
        self.remove_batch_from_secondary_index(primary_order_id, &released);

        info!(
            primary_order_id,
            released_count = released.len(),
            "Primary order ended unfilled — released its waiting exits"
        );
        released.into_iter().collect()
    }

    /// Cancel every SL/TP order for a symbol whose position closed.
    ///
    /// An exit is marked `Cancelled`, and returned, only once none of its orders can
    /// still be live. Otherwise it stays tracked with the orders that may be, so the
    /// next position close for the symbol tries them again.
    pub async fn cancel_for_position_close_internal(
        &self,
        symbol: &str,
        adapter: &dyn TradingAdapter,
    ) -> Vec<CancelledExitInfo> {
        let entries_to_cancel: Vec<(String, Vec<String>)> = self
            .pending_by_placeholder
            .iter()
            .filter_map(|entry| {
                let e = entry.value();
                if e.symbol != symbol {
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
                    ExitEntryStatus::Failed { .. } if order_ids.is_empty() => None,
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

        let finished = self
            .cancel_orders_with_retry(
                entries_to_cancel
                    .iter()
                    .flat_map(|(_, order_ids)| order_ids.iter().cloned())
                    .collect(),
                adapter,
            )
            .await;

        for (placeholder_id, _) in entries_to_cancel {
            if let Some(mut entry) = self.pending_by_placeholder.get_mut(&placeholder_id) {
                // Read again, not from the snapshot: an order placed meanwhile is live.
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

    /// Cancel orders at the provider, retrying those that may still be live.
    ///
    /// Returns the orders known to be finished. Every order is tried once before any
    /// is retried, so the total wait is bounded by the configured retry delays.
    async fn cancel_orders_with_retry(
        &self,
        order_ids: Vec<String>,
        adapter: &dyn TradingAdapter,
    ) -> HashSet<String> {
        let mut finished = HashSet::new();
        let mut unfinished = order_ids;
        let mut delays = self.config.retry_delays.iter();

        loop {
            let mut still_live = Vec::new();
            for order_id in unfinished {
                if Self::cancel_or_confirm_finished(&order_id, adapter).await {
                    finished.insert(order_id);
                } else {
                    still_live.push(order_id);
                }
            }
            if still_live.is_empty() {
                return finished;
            }
            let Some(delay) = delays.next() else {
                return finished;
            };
            tokio::time::sleep(*delay).await;
            unfinished = still_live;
        }
    }

    /// Cancel one order. If that fails, ask the provider whether it is finished anyway.
    async fn cancel_or_confirm_finished(order_id: &str, adapter: &dyn TradingAdapter) -> bool {
        let Err(cancel_error) = adapter.cancel_order(order_id).await else {
            debug!(order_id, "Successfully cancelled SL/TP at exchange");
            return true;
        };

        let order = adapter.get_order(order_id).await;
        let finished = match &order {
            Ok(order) => order.status.is_terminal(),
            Err(e) => matches!(e, GatewayError::OrderNotFound { .. }),
        };
        warn!(
            order_id,
            error = %cancel_error,
            status = ?order.map(|o| o.status),
            finished,
            "Failed to cancel SL/TP at exchange"
        );
        finished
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
