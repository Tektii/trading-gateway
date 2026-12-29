//! Moving a resting exit leg to a new trigger price.
//!
//! Prefers the provider's native modify, which is atomic at the broker. Where
//! that is unsupported or not atomic the leg is cancelled and re-placed, and a
//! rejected replacement is followed by restoring the original exit -- so a failed
//! move leaves the position as protected as it was, or reports that it is not.

use rust_decimal::Decimal;
use smallvec::SmallVec;
use tracing::{error, info, warn};

use super::coverage::calculate_active_coverage;
use super::handler::ExitHandler;
use super::types::{
    ActualOrder, ActualOrderStatus, CancellationReason, ExitEntry, ExitEntryStatus, ExitLegType,
    PlacementResult,
};
use crate::adapter::TradingAdapter;
use crate::error::GatewayError;
use crate::models::{ExitLegPlacement, ModifyOrderRequest};

/// Why a leg could not be moved, and whether the position still has cover.
#[derive(Debug)]
pub enum ReplaceExitLegError {
    /// The move failed with the original exit still live at the provider.
    StillProtected(GatewayError),
    /// The original was cancelled and neither the replacement nor the restore
    /// was accepted -- the position has no exit order covering this leg.
    Unprotected {
        /// The exit order that was cancelled and could not be re-established.
        cancelled_order_id: String,
        /// Why the replacement was rejected.
        source: GatewayError,
        /// Why restoring the original failed.
        restore_error: GatewayError,
    },
}

impl ExitHandler {
    /// The live exit leg of `leg_type` protecting `position_id`, if tracked.
    ///
    /// A leg only becomes resolvable by position once its entry order has
    /// filled and the provider reported a position id.
    #[must_use]
    pub fn live_exit_leg(&self, position_id: &str, leg_type: ExitLegType) -> Option<ExitEntry> {
        self.pending_by_placeholder.iter().find_map(|entry| {
            let entry = entry.value();
            let matches = entry.position_id.as_deref() == Some(position_id)
                && entry.order_type == leg_type
                && matches!(
                    entry.status,
                    ExitEntryStatus::Placed { .. } | ExitEntryStatus::PartiallyTriggered { .. }
                )
                && entry
                    .status
                    .actual_orders()
                    .iter()
                    .any(ActualOrder::is_active);
            matches.then(|| entry.clone())
        })
    }

    /// Holds the fill-processing lock for the whole read-modify-write span:
    /// fill routing cancels and removes these same orders on an OCO fill, and
    /// interleaving the two would leave a replacement live but untracked.
    pub async fn replace_exit_leg(
        &self,
        placeholder_id: &str,
        new_trigger_price: Decimal,
        adapter: &dyn TradingAdapter,
    ) -> Result<ExitLegPlacement, ReplaceExitLegError> {
        let _fill_guard = self.fill_processing_lock.lock().await;

        let entry = self.get_entry(placeholder_id).ok_or_else(|| {
            ReplaceExitLegError::StillProtected(GatewayError::OrderNotFound {
                id: placeholder_id.to_string(),
            })
        })?;

        // A leg spans one order per partial fill; leaving any of them at the old
        // trigger would report a move that only partly happened.
        let resting: Vec<ActualOrder> = entry
            .status
            .actual_orders()
            .iter()
            .filter(|order| order.is_active())
            .cloned()
            .collect();

        if resting.is_empty() {
            return Err(ReplaceExitLegError::StillProtected(
                GatewayError::OrderNotModifiable {
                    order_id: placeholder_id.to_string(),
                    reason: format!("{} leg has no resting order to move", entry.order_type),
                },
            ));
        }

        let mut order_ids = Vec::with_capacity(resting.len());
        if adapter.modify_is_atomic() {
            for order in &resting {
                order_ids.push(
                    self.move_resting_order(
                        placeholder_id,
                        &entry,
                        order,
                        new_trigger_price,
                        adapter,
                    )
                    .await?,
                );
            }
        } else {
            // A failed modify may already have cancelled the exit, and its error
            // does not say so.
            let position_qty = self.position_to_cover(&entry, &resting, adapter).await?;
            for order in &resting {
                let covered = self.covered_by_others(&entry, std::slice::from_ref(order));
                let quantity = order.remaining_qty().min(position_qty - covered);
                if quantity <= Decimal::ZERO {
                    // The leg's later orders cover all that is left of the position.
                    self.cancel_surplus(placeholder_id, order, adapter).await?;
                    continue;
                }
                order_ids.push(
                    self.cancel_and_replace(
                        placeholder_id,
                        &entry,
                        order,
                        quantity,
                        new_trigger_price,
                        adapter,
                    )
                    .await?,
                );
            }
        }

        Ok(ExitLegPlacement {
            order_ids,
            trigger_price: new_trigger_price,
        })
    }

    /// See [`ExitHandling::trim_exits`](super::ExitHandling::trim_exits).
    pub(super) async fn trim_exits_internal(
        &self,
        primary_order_id: &str,
        position_id: &str,
        closed_qty: Decimal,
        position_qty: Decimal,
        adapter: &dyn TradingAdapter,
    ) -> Vec<PlacementResult> {
        let _fill_guard = self.fill_processing_lock.lock().await;
        let mut lost = Vec::new();
        for placeholder_id in self.get_placeholders_for_primary(primary_order_id) {
            let Some(entry) = self
                .get_entry(&placeholder_id)
                .filter(|entry| entry.position_id.as_deref() == Some(position_id))
            else {
                continue;
            };
            // Not worked out from what all exits of the position cover: another order may
            // have none, or have lost a lot that is still to be handled.
            let orders = entry.status.actual_orders();
            let covered = calculate_active_coverage(orders, entry.order_type);
            let mut surplus = closed_qty.max(covered - position_qty);
            for order in orders {
                if surplus <= Decimal::ZERO {
                    break;
                }
                let quantity = order.remaining_qty();
                let keep = (quantity - surplus).max(Decimal::ZERO);
                surplus -= quantity - keep;
                let trimmed = if quantity.is_zero() {
                    continue;
                } else if keep.is_zero() {
                    self.cancel_surplus(&placeholder_id, order, adapter).await
                } else {
                    let price = entry.trigger_price;
                    self.cancel_and_replace(&placeholder_id, &entry, order, keep, price, adapter)
                        .await
                        .map(|_| ())
                };
                match trimmed {
                    Ok(()) => {}
                    Err(ReplaceExitLegError::StillProtected(e)) => error!(
                        placeholder_id,
                        order_id = %order.order_id,
                        error = %e,
                        "Exit order may still cover a part of the position that closed"
                    ),
                    Err(ReplaceExitLegError::Unprotected { source, .. }) => {
                        lost.push(PlacementResult::failed(
                            placeholder_id.clone(),
                            entry.order_type,
                            source.to_string(),
                            0,
                        ));
                    }
                }
            }
            self.finish_if_all_cancelled(&placeholder_id);
        }
        lost
    }

    /// Mark a placed exit as cancelled once it has no order left, so it is forgotten.
    fn finish_if_all_cancelled(&self, placeholder_id: &str) {
        if let Some(mut entry) = self.pending_by_placeholder.get_mut(placeholder_id)
            && let ExitEntryStatus::Placed { actual_orders } = &entry.status
            && actual_orders.iter().all(ActualOrder::is_terminal)
        {
            entry.set_status(ExitEntryStatus::Cancelled {
                cancelled_at: chrono::Utc::now(),
                reason: CancellationReason::PositionClosed,
            });
        }
    }

    /// Move one resting order, returning the order id now holding it.
    async fn move_resting_order(
        &self,
        placeholder_id: &str,
        entry: &ExitEntry,
        resting: &ActualOrder,
        new_trigger_price: Decimal,
        adapter: &dyn TradingAdapter,
    ) -> Result<String, ReplaceExitLegError> {
        match adapter
            .modify_order(
                &resting.order_id,
                &modify_request(entry.order_type, new_trigger_price),
            )
            .await
        {
            Ok(result) => {
                let order_id = result.order.id;
                info!(
                    placeholder_id,
                    order_id = %order_id,
                    new_trigger_price = %new_trigger_price,
                    "Moved exit leg via provider modify"
                );
                self.record_moved_leg(
                    placeholder_id,
                    resting,
                    order_id.clone(),
                    resting.remaining_qty(),
                    new_trigger_price,
                );
                Ok(order_id)
            }
            Err(GatewayError::UnsupportedOperation { .. }) => {
                // Only the unfilled remainder still needs covering -- re-placing the
                // order's original size would over-hedge a partially filled exit.
                self.cancel_and_replace(
                    placeholder_id,
                    entry,
                    resting,
                    resting.remaining_qty(),
                    new_trigger_price,
                    adapter,
                )
                .await
            }
            Err(e) => Err(ReplaceExitLegError::StillProtected(e)),
        }
    }

    /// Size of the position this leg protects, read before anything is cancelled.
    ///
    /// The position may have been partly closed since the exit was placed. A
    /// reduce-only order for more than is left can be refused, and restoring the
    /// original would be refused with it, which would lose the exit.
    async fn position_to_cover(
        &self,
        entry: &ExitEntry,
        resting: &[ActualOrder],
        adapter: &dyn TradingAdapter,
    ) -> Result<Decimal, ReplaceExitLegError> {
        let Some(position_id) = entry.position_id.as_deref() else {
            return Ok(resting.iter().map(ActualOrder::remaining_qty).sum());
        };
        let position = adapter
            .get_position(position_id)
            .await
            .map_err(ReplaceExitLegError::StillProtected)?;

        if position.quantity <= self.covered_by_others(entry, resting) {
            return Err(ReplaceExitLegError::StillProtected(
                GatewayError::OrderNotModifiable {
                    order_id: entry.placeholder_id.clone(),
                    reason: format!(
                        "other {} orders already cover the whole position",
                        entry.order_type
                    ),
                },
            ));
        }
        Ok(position.quantity)
    }

    /// How much of the position orders of the same type cover, leaving out `except`.
    fn covered_by_others(&self, entry: &ExitEntry, except: &[ActualOrder]) -> Decimal {
        self.pending_by_placeholder
            .iter()
            .filter(|other| other.position_id.is_some() && other.position_id == entry.position_id)
            .map(|other| {
                let mut orders = other.status.actual_orders().to_vec();
                orders.retain(|order| except.iter().all(|e| e.order_id != order.order_id));
                calculate_active_coverage(&orders, entry.order_type)
            })
            .sum()
    }

    /// Cancel an order whose share of the position has already been closed.
    async fn cancel_surplus(
        &self,
        placeholder_id: &str,
        resting: &ActualOrder,
        adapter: &dyn TradingAdapter,
    ) -> Result<(), ReplaceExitLegError> {
        adapter
            .cancel_order(&resting.order_id)
            .await
            .map_err(ReplaceExitLegError::StillProtected)?;
        info!(
            placeholder_id,
            order_id = %resting.order_id,
            "Cancelled an exit order the smaller position no longer needs"
        );
        self.record_cancelled_order(placeholder_id, &resting.order_id);
        Ok(())
    }

    /// Move a resting order on a provider that cannot modify in place atomically.
    ///
    /// The exit is off the book between the cancel and the replacement being
    /// accepted; a rejected replacement is followed by re-placing the original,
    /// and only a failed restore leaves the position uncovered.
    async fn cancel_and_replace(
        &self,
        placeholder_id: &str,
        entry: &ExitEntry,
        resting: &ActualOrder,
        quantity: Decimal,
        new_trigger_price: Decimal,
        adapter: &dyn TradingAdapter,
    ) -> Result<String, ReplaceExitLegError> {
        adapter
            .cancel_order(&resting.order_id)
            .await
            .map_err(ReplaceExitLegError::StillProtected)?;

        let mut moved = entry.clone();
        moved.trigger_price = new_trigger_price;
        let replacement = Self::build_exit_order_request(
            &moved,
            quantity,
            self.placed_count(placeholder_id),
            entry.position_id.as_deref(),
        );

        let replace_error = match adapter.submit_order(&replacement).await {
            Ok(handle) => {
                info!(
                    placeholder_id,
                    order_id = %handle.id,
                    previous_order_id = %resting.order_id,
                    new_trigger_price = %new_trigger_price,
                    "Moved exit leg via cancel-and-replace"
                );
                self.record_moved_leg(
                    placeholder_id,
                    resting,
                    handle.id.clone(),
                    quantity,
                    new_trigger_price,
                );
                return Ok(handle.id);
            }
            Err(e) => e,
        };

        warn!(
            placeholder_id,
            error = %replace_error,
            "Exit leg replacement rejected — restoring the original exit"
        );

        let restore = Self::build_exit_order_request(
            entry,
            quantity,
            self.placed_count(placeholder_id),
            entry.position_id.as_deref(),
        );

        match adapter.submit_order(&restore).await {
            Ok(handle) => {
                info!(
                    placeholder_id,
                    order_id = %handle.id,
                    "Original exit restored after a rejected replacement"
                );
                self.record_moved_leg(
                    placeholder_id,
                    resting,
                    handle.id,
                    quantity,
                    entry.trigger_price,
                );
                Err(ReplaceExitLegError::StillProtected(
                    GatewayError::OrderNotModifiable {
                        order_id: resting.order_id.clone(),
                        reason: format!(
                            "replacement rejected ({replace_error}); the original exit was restored"
                        ),
                    },
                ))
            }
            Err(restore_error) => {
                error!(
                    placeholder_id,
                    order_id = %resting.order_id,
                    error = %replace_error,
                    restore_error = %restore_error,
                    "Position unprotected — exit leg cancelled and could not be re-established"
                );
                self.update_entry_to_failed(placeholder_id, &restore_error.to_string(), 0);
                self.record_cancelled_order(placeholder_id, &resting.order_id);
                Err(ReplaceExitLegError::Unprotected {
                    cancelled_order_id: resting.order_id.clone(),
                    source: replace_error,
                    restore_error,
                })
            }
        }
    }

    /// [`ExitEntry::orders_placed`], read live so successive moves count.
    fn placed_count(&self, placeholder_id: &str) -> usize {
        self.pending_by_placeholder
            .get(placeholder_id)
            .map_or(0, |entry| entry.value().orders_placed())
    }

    /// Record that a leg's order was cancelled, so it no longer counts as live.
    fn record_cancelled_order(&self, placeholder_id: &str, order_id: &str) {
        if let Some(mut entry) = self.pending_by_placeholder.get_mut(placeholder_id)
            && let ExitEntryStatus::Failed { actual_orders, .. }
            | ExitEntryStatus::Placed { actual_orders }
            | ExitEntryStatus::PartiallyTriggered { actual_orders, .. } = &mut entry.status
            && let Some(order) = actual_orders.iter_mut().find(|o| o.order_id == order_id)
        {
            order.status = ActualOrderStatus::Cancelled {
                cancelled_at: chrono::Utc::now(),
            };
        }
    }

    /// Point the entry at the order now holding the leg, at its new trigger.
    ///
    /// Without this a later cancel-on-close would chase the replaced order id.
    fn record_moved_leg(
        &self,
        placeholder_id: &str,
        previous: &ActualOrder,
        new_order_id: String,
        quantity: Decimal,
        trigger_price: Decimal,
    ) {
        let Some(mut entry) = self.pending_by_placeholder.get_mut(placeholder_id) else {
            warn!(
                placeholder_id,
                order_id = %new_order_id,
                "Exit entry vanished mid-move — the replacement order is live but untracked"
            );
            return;
        };
        let entry = entry.value_mut();

        let mut orders: SmallVec<[ActualOrder; 4]> =
            entry.status.actual_orders().iter().cloned().collect();
        let replacement = ActualOrder {
            order_id: new_order_id,
            quantity,
            placed_at: chrono::Utc::now(),
            status: ActualOrderStatus::Open,
            leg_type: previous.leg_type,
        };
        if let Some(slot) = orders
            .iter_mut()
            .find(|order| order.order_id == previous.order_id)
        {
            *slot = replacement;
        } else {
            warn!(
                placeholder_id,
                previous_order_id = %previous.order_id,
                "Replaced order was no longer tracked — recording the replacement anyway"
            );
            orders.push(replacement);
        }

        entry.moves += 1;
        entry.trigger_price = trigger_price;
        entry.status = match &entry.status {
            ExitEntryStatus::PartiallyTriggered {
                filled_qty,
                total_qty,
                ..
            } => ExitEntryStatus::PartiallyTriggered {
                filled_qty: *filled_qty,
                total_qty: *total_qty,
                actual_orders: orders,
            },
            ExitEntryStatus::Failed {
                error,
                retry_count,
                failed_at,
                ..
            } => ExitEntryStatus::Failed {
                error: error.clone(),
                retry_count: *retry_count,
                failed_at: *failed_at,
                actual_orders: orders,
            },
            _ => ExitEntryStatus::Placed {
                actual_orders: orders,
            },
        };
        entry.increment_version();
    }
}

/// A stop-loss leg rests as a stop order and a take-profit as a limit order, so
/// each carries its trigger in a different field.
fn modify_request(leg_type: ExitLegType, trigger_price: Decimal) -> ModifyOrderRequest {
    match leg_type {
        ExitLegType::StopLoss => ModifyOrderRequest {
            stop_price: Some(trigger_price),
            ..Default::default()
        },
        ExitLegType::TakeProfit => ModifyOrderRequest {
            limit_price: Some(trigger_price),
            ..Default::default()
        },
    }
}
