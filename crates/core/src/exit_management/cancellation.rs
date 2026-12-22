//! Cancellation and cleanup of exit orders.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use chrono::Utc;
use tracing::{debug, info, warn};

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

    /// Cancel all pending SL/TP orders for a symbol before closing position.
    ///
    /// This prevents "insufficient balance" errors when SL/TP orders reserve balance.
    pub async fn cancel_for_position_close_internal(
        &self,
        symbol: &str,
        adapter: &dyn TradingAdapter,
    ) -> Vec<CancelledExitInfo> {
        let entries_to_cancel: Vec<(String, String, Vec<ActualOrder>)> = self
            .pending_by_placeholder
            .iter()
            .filter_map(|entry| {
                let e = entry.value();
                if e.symbol != symbol {
                    return None;
                }

                match &e.status {
                    ExitEntryStatus::Pending => {
                        Some((entry.key().clone(), e.primary_order_id.clone(), Vec::new()))
                    }
                    ExitEntryStatus::Placed { actual_orders }
                    | ExitEntryStatus::PartiallyTriggered { actual_orders, .. } => Some((
                        entry.key().clone(),
                        e.primary_order_id.clone(),
                        actual_orders.iter().cloned().collect(),
                    )),
                    ExitEntryStatus::Failed { actual_orders, .. } if !actual_orders.is_empty() => {
                        Some((
                            entry.key().clone(),
                            e.primary_order_id.clone(),
                            actual_orders.iter().cloned().collect(),
                        ))
                    }
                    _ => None,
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

        for (placeholder_id, _primary_id, actual_orders) in entries_to_cancel {
            for actual_order in &actual_orders {
                match adapter.cancel_order(&actual_order.order_id).await {
                    Ok(_result) => {
                        debug!(
                            placeholder_id,
                            order_id = %actual_order.order_id,
                            "Successfully cancelled SL/TP at exchange"
                        );
                    }
                    Err(e) => {
                        warn!(
                            placeholder_id,
                            order_id = %actual_order.order_id,
                            error = %e,
                            "Failed to cancel SL/TP at exchange (may be already filled)"
                        );
                    }
                }
            }

            if let Some(mut entry) = self.pending_by_placeholder.get_mut(&placeholder_id) {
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

    /// Remove all entries in `Failed` status from both indexes.
    ///
    /// Called after re-broadcasting `PositionUnprotected` on reconnect so that
    /// stale failed entries do not accumulate indefinitely.
    pub fn clear_failed_entries_internal(&self) -> usize {
        let failed_placeholders: Vec<String> = self
            .pending_by_placeholder
            .iter()
            .filter(|entry| matches!(entry.value().status, ExitEntryStatus::Failed { .. }))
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
