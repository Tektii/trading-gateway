//! Closing a position at a limit price.
//!
//! The close waits at the broker as an ordinary limit order, so it outlives the
//! position when a stop or another close gets there first. Left alone it could
//! then fill and open a position nobody asked for. Every limit close therefore
//! carries a marker in its client order ID, and [`cancel_orphans`] cancels those
//! whose position is gone. The marker lives at the broker, so a restart of the
//! gateway does not lose track of them.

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

/// Most open orders to ask for: the largest page Alpaca serves.
const OPEN_ORDERS_LIMIT: u32 = 500;

/// A new client order ID that marks its order as a limit close.
#[must_use]
pub fn new_client_order_id() -> String {
    format!("{CLIENT_ORDER_ID_PREFIX}{}", Uuid::new_v4())
}

/// Whether `order` was placed to close a position at a limit price.
#[must_use]
pub fn is_limit_close(order: &Order) -> bool {
    order
        .client_order_id
        .as_deref()
        .is_some_and(|id| id.starts_with(CLIENT_ORDER_ID_PREFIX))
}

const fn closing_side(position: PositionSide) -> Side {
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
    adapter
        .submit_order(&OrderRequest {
            client_order_id: Some(new_client_order_id()),
            reduce_only: true,
            ..OrderRequest::limit(position.symbol, side, quantity, limit_price)
        })
        .await
}

/// Run [`cancel_orphans`] in the background, for providers that rest limit closes.
pub fn cancel_orphans_in_background(adapter: &Arc<dyn TradingAdapter>) {
    if adapter.supports_limit_close() {
        let adapter = Arc::clone(adapter);
        tokio::spawn(async move { cancel_orphans(adapter.as_ref()).await });
    }
}

/// Cancel the limit closes whose position is gone.
pub async fn cancel_orphans(adapter: &dyn TradingAdapter) {
    let mut last_error = None;
    for delay in LOOK_DELAYS {
        tokio::time::sleep(delay).await;
        match without_counting_failures(cancel_orphans_once(adapter)).await {
            Ok(false) => return,
            Ok(true) => last_error = None,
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

    let positions = adapter.get_positions(None).await?;
    let mut result = Ok(true);
    for order in waiting {
        if positions.iter().any(|position| closes(&order, position)) {
            continue;
        }
        match adapter.cancel_order(&order.id).await {
            Ok(_) => info!(
                order_id = %order.id,
                symbol = %order.symbol,
                "Cancelled a limit close whose position is gone"
            ),
            Err(e) => result = Err(e),
        }
    }
    result
}

fn closes(order: &Order, position: &Position) -> bool {
    // Alpaca writes a crypto pair as BTC/USD on orders and BTCUSD on positions.
    let same_symbol = order.symbol.replace('/', "") == position.symbol.replace('/', "");
    same_symbol && order.side == closing_side(position.side)
}
