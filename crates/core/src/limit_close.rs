//! Closing a position at a limit price.
//!
//! The close waits at the broker as an ordinary limit order, so it outlives the
//! position when a stop or another close gets there first. Left alone it could
//! then fill and open a position nobody asked for. Every limit close therefore
//! carries a marker in its client order ID, and the gateway cancels those that
//! would sell or buy more than is left of their position. The marker lives at
//! the broker, so a restart of the gateway does not lose track of them.

use std::sync::Arc;
use std::time::Duration;

use rust_decimal::Decimal;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::adapter::TradingAdapter;
use crate::circuit_breaker::without_counting_failures;
use crate::error::{GatewayError, GatewayResult};
use crate::models::{
    Order, OrderHandle, OrderQueryParams, OrderRequest, OrderStatus, Position, PositionSide, Side,
};

const CLIENT_ORDER_ID_PREFIX: &str = "limit-close-";

/// Waits before each look for orphans. Later looks cover a cancel that failed,
/// and a broker that still reports the position just after the fill that closed it.
const LOOK_DELAYS: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_secs(1),
    Duration::from_secs(3),
];

/// Most open orders to ask for: the largest page Alpaca and Oanda serve.
const OPEN_ORDERS_LIMIT: u32 = 500;

/// A new client order ID that marks its order as a limit close.
#[must_use]
pub fn new_client_order_id() -> String {
    format!("{CLIENT_ORDER_ID_PREFIX}{}", Uuid::new_v4())
}

/// Whether [`new_client_order_id`] made this ID.
///
/// The UUID is checked too, so that a strategy's own `limit-close-1` is not
/// taken for one.
#[must_use]
pub fn is_marker(client_order_id: &str) -> bool {
    client_order_id
        .strip_prefix(CLIENT_ORDER_ID_PREFIX)
        .is_some_and(|id| Uuid::parse_str(id).is_ok())
}

/// Whether `order` was placed to close a position at a limit price.
#[must_use]
pub fn is_limit_close(order: &Order) -> bool {
    order.client_order_id.as_deref().is_some_and(is_marker)
}

pub(crate) const fn closing_side(position: PositionSide) -> Side {
    match position {
        PositionSide::Long => Side::Sell,
        PositionSide::Short => Side::Buy,
    }
}

/// Place a limit order that closes `quantity` of a position, or all of it.
///
/// The position's exits are left alone. If the broker refuses the order because
/// one is live, that refusal is returned.
pub async fn submit(
    adapter: &dyn TradingAdapter,
    position_id: &str,
    quantity: Option<Decimal>,
    limit_price: Decimal,
) -> GatewayResult<OrderHandle> {
    let order = order_for(adapter, position_id, quantity, limit_price).await?;
    adapter.submit_order(&order).await
}

/// The order that [`submit`] places, for an adapter that places it itself.
pub async fn order_for(
    adapter: &dyn TradingAdapter,
    position_id: &str,
    quantity: Option<Decimal>,
    limit_price: Decimal,
) -> GatewayResult<OrderRequest> {
    let position = adapter.get_position(position_id).await?;
    let quantity = quantity.unwrap_or(position.quantity);
    if quantity <= Decimal::ZERO || quantity > position.quantity {
        return Err(GatewayError::InvalidValue {
            field: "quantity".to_string(),
            message: format!(
                "must be positive and no more than the {} held",
                position.quantity
            ),
            provided: Some(quantity.to_string()),
        });
    }

    let side = closing_side(position.side);
    Ok(OrderRequest {
        client_order_id: Some(new_client_order_id()),
        position_id: Some(position.id),
        reduce_only: true,
        ..OrderRequest::limit(position.symbol, side, quantity, limit_price)
    })
}

/// Cancel limit closes orphaned by an order that ended, before the strategy is
/// told that it did.
///
/// A live broker's events are not held up for this: the work goes on in the
/// background. A simulation moves on once the strategy acknowledges the event,
/// and its next price could fill the orphan, so there the first look is awaited.
pub async fn cancel_orphans_of_ended_order(adapter: &Arc<dyn TradingAdapter>) {
    if adapter.supports_limit_close() && adapter.market_waits_for_strategy() {
        match without_counting_failures(cancel_orphans_once(adapter.as_ref())).await {
            Ok(_) => return,
            Err(e) => warn!(error = %e, "Failed to check for orphaned limit closes"),
        }
    }
    cancel_orphans_in_background(adapter);
}

/// Cancel orphaned limit closes in the background, if the provider rests any.
pub fn cancel_orphans_in_background(adapter: &Arc<dyn TradingAdapter>) {
    spawn_cancel_orphans(adapter, false);
}

/// As [`cancel_orphans_in_background`], just after trying to place a limit close.
///
/// The position may have closed while the order was on its way. The broker may
/// not list the order yet, so finding none waiting does not end the search.
pub fn cancel_orphans_after_placing(adapter: &Arc<dyn TradingAdapter>) {
    spawn_cancel_orphans(adapter, true);
}

fn spawn_cancel_orphans(adapter: &Arc<dyn TradingAdapter>, just_placed: bool) {
    if adapter.supports_limit_close() {
        let adapter = Arc::clone(adapter);
        tokio::spawn(async move { look_for_orphans(adapter.as_ref(), just_placed).await });
    }
}

/// As [`cancel_orphans_in_background`], but returns once every look is done, for
/// a provider that must not start another meanwhile.
pub async fn cancel_orphans(adapter: &dyn TradingAdapter) {
    look_for_orphans(adapter, false).await;
}

async fn look_for_orphans(adapter: &dyn TradingAdapter, just_placed: bool) {
    tokio::time::sleep(adapter.position_settle_delay()).await;
    let mut last_error = None;
    for delay in LOOK_DELAYS {
        tokio::time::sleep(delay).await;
        match without_counting_failures(cancel_orphans_once(adapter)).await {
            Ok(false) if !just_placed => return,
            Ok(_) => last_error = None,
            Err(e) => {
                warn!(error = %e, "Failed to check for orphaned limit closes");
                last_error = Some(e);
            }
        }
    }
    if let Some(error) = last_error {
        error!(
            %error,
            "A limit close may still be live after its position closed — cancel it at the broker"
        );
    }
}

/// One look for orphans. Returns whether any limit close was waiting.
async fn cancel_orphans_once(adapter: &dyn TradingAdapter) -> GatewayResult<bool> {
    let open = OrderQueryParams {
        status: Some(vec![
            OrderStatus::Pending,
            OrderStatus::Open,
            OrderStatus::PartiallyFilled,
        ]),
        limit: Some(OPEN_ORDERS_LIMIT),
        ..OrderQueryParams::default()
    };
    let mut waiting = adapter.get_orders(&open).await?;
    waiting.retain(is_limit_close);
    if waiting.is_empty() {
        return Ok(false);
    }
    // The oldest has first call on the position.
    waiting.sort_by_key(|order| order.created_at);

    let mut positions = adapter.get_positions(None).await?;
    let mut result = Ok(true);
    for listed in waiting {
        if let Err(e) = cancel_if_orphaned(&listed.id, &mut positions, adapter).await {
            result = Err(e);
        }
    }
    result
}

/// Cancel a limit close for more than is left of its position. Otherwise take
/// what it will close off `positions`, so the next one cannot count on it too.
async fn cancel_if_orphaned(
    order_id: &str,
    positions: &mut [Position],
    adapter: &dyn TradingAdapter,
) -> GatewayResult<()> {
    // Read after the positions: a fill of this order in between would otherwise
    // make it look too large for what is left.
    let order = match adapter.get_order(order_id).await {
        // A broker can refuse a second cancel. If the first comes to nothing, a
        // later look finds the order live again.
        Ok(order) if order.status == OrderStatus::PendingCancel => return Ok(()),
        Ok(order) if !order.status.is_terminal() => order,
        // Saxo no longer lists an order once it has ended.
        Ok(_) | Err(GatewayError::OrderNotFound { .. }) => return Ok(()),
        Err(e) => return Err(e),
    };
    // A listed position that the order names is the only one it can close.
    let named = order
        .position_id
        .as_deref()
        .filter(|id| positions.iter().any(|held| held.id == *id));
    let held = positions.iter().position(|held| {
        named.is_none_or(|id| held.id == id)
            && closes(&order.symbol, order.side, held)
            && order.remaining_quantity <= held.quantity
    });
    if let Some(held) = held
        && named_position_covers(&order, positions, adapter).await?
    {
        positions[held].quantity -= order.remaining_quantity;
        return Ok(());
    }

    if let Err(e) = adapter.cancel_order(order_id).await {
        // Refused because it filled, or another look cancelled it, is not a failure.
        return match adapter.get_order(order_id).await {
            Ok(order) if order.status.is_terminal() => Ok(()),
            Ok(order) if order.status == OrderStatus::PendingCancel => Ok(()),
            Err(GatewayError::OrderNotFound { .. }) => Ok(()),
            _ => Err(e),
        };
    }
    info!(
        order_id,
        symbol = %order.symbol,
        "Cancelled a limit close for more than is left of its position"
    );
    Ok(())
}

/// Whether the position `order` names, if it names one, still holds enough.
///
/// Oanda can hold several trades on one symbol and side, and lists them as one
/// position. An order for a trade that closed must not close another instead.
async fn named_position_covers(
    order: &Order,
    listed: &[Position],
    adapter: &dyn TradingAdapter,
) -> GatewayResult<bool> {
    let Some(id) = &order.position_id else {
        return Ok(true);
    };
    if listed.iter().any(|position| position.id == *id) {
        return Ok(true);
    }
    match adapter.get_position(id).await {
        Ok(position) => Ok(order.remaining_quantity <= position.quantity),
        Err(GatewayError::PositionNotFound { .. }) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether an order in `symbol` on `side` would close `position`.
pub(crate) fn closes(symbol: &str, side: Side, position: &Position) -> bool {
    // Alpaca writes a crypto pair as BTC/USD on orders and BTCUSD on positions.
    let same_symbol = symbol.replace('/', "") == position.symbol.replace('/', "");
    same_symbol && side == closing_side(position.side)
}
