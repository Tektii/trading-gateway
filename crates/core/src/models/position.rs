//! Position-related models.

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use validator::Validate;

use super::order::{reject_unexpected, require_positive};
use super::{MarginMode, OrderType, PositionSide};
use crate::error::GatewayError;

/// Position details.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub struct Position {
    /// Position ID (may be synthetic for stock brokers)
    pub id: String,

    /// Trading symbol
    pub symbol: String,

    /// Position direction (long or short)
    pub side: PositionSide,

    /// Current position quantity
    pub quantity: Decimal,

    /// Weighted average entry price
    pub average_entry_price: Decimal,

    /// Current market price
    pub current_price: Decimal,

    /// Unrealized profit/loss
    pub unrealized_pnl: Decimal,

    /// Realized profit/loss (from partial closes)
    pub realized_pnl: Decimal,

    /// Margin mode (for leveraged positions)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub margin_mode: Option<MarginMode>,

    /// Leverage multiplier
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leverage: Option<Decimal>,

    /// Liquidation price (for leveraged positions)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub liquidation_price: Option<Decimal>,

    /// When the position was opened
    pub opened_at: DateTime<Utc>,

    /// When the position was last modified
    pub updated_at: DateTime<Utc>,
}

/// Request to close a position.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema, Validate)]
#[serde(rename_all = "snake_case")]
pub struct ClosePositionRequest {
    /// Order type for close: `MARKET` (default) or `LIMIT`. A provider that
    /// cannot close at a limit price refuses `LIMIT` as unsupported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_type: Option<OrderType>,

    /// Limit price (required if `order_type` is LIMIT)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_price: Option<Decimal>,

    /// Quantity to close (None = close entire position)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<Decimal>,
}

impl ClosePositionRequest {
    /// The limit price to close at, or `None` to close at market.
    ///
    /// # Errors
    ///
    /// Refuses a request that would otherwise close at a price the caller did
    /// not ask for: a missing or stray `limit_price`, or another order type.
    pub fn close_limit_price(&self, provider: &str) -> Result<Option<Decimal>, GatewayError> {
        let price = self.limit_price.as_ref();
        match self.order_type.unwrap_or(OrderType::Market) {
            OrderType::Market => reject_unexpected("Market", "limit_price", price).map(|()| None),
            OrderType::Limit => require_positive("Limit", "limit_price", price).map(Some),
            other => Err(GatewayError::unsupported(
                format!("close_position with order type {other:?}"),
                provider,
            )),
        }
    }

    /// Refuse anything but a market close, for a provider with no limit close.
    ///
    /// # Errors
    ///
    /// As [`Self::close_limit_price`], and refuses `LIMIT` as unsupported.
    pub fn require_market_close(&self, provider: &str) -> Result<(), GatewayError> {
        match self.close_limit_price(provider)? {
            None => Ok(()),
            Some(_) => Err(GatewayError::unsupported(
                "close_position at a limit price",
                provider,
            )),
        }
    }
}

/// Request to move a position's resting stop-loss or take-profit.
///
/// Each field names the new trigger price for that leg; omitting a field leaves
/// that leg untouched. Only legs the gateway already placed for this position
/// can be moved -- this does not attach an exit to an unprotected position.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema, Validate)]
#[serde(rename_all = "snake_case")]
#[validate(schema(function = "validate_moves_a_leg"))]
pub struct ModifyPositionExitsRequest {
    /// New stop-loss trigger price
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_loss: Option<Decimal>,

    /// New take-profit trigger price
    #[serde(skip_serializing_if = "Option::is_none")]
    pub take_profit: Option<Decimal>,
}

fn validate_moves_a_leg(
    request: &ModifyPositionExitsRequest,
) -> Result<(), validator::ValidationError> {
    if request.stop_loss.is_none() && request.take_profit.is_none() {
        return Err(validator::ValidationError::new(
            "at least one of stop_loss or take_profit is required",
        ));
    }
    Ok(())
}

/// The orders now holding an exit leg, after it was moved.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub struct ExitLegPlacement {
    /// Provider order IDs resting at the new price. A leg spans more than one
    /// order when the entry filled in parts. IDs differ from the previous ones
    /// where the provider could not modify in place and the gateway replaced
    /// the order.
    pub order_ids: Vec<String>,

    /// The price the leg now triggers at
    pub trigger_price: Decimal,
}

/// Result of moving a position's exit legs.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub struct ModifyPositionExitsResult {
    /// The position whose exits were moved
    pub position_id: String,

    /// The stop-loss leg, if the request moved it
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_loss: Option<ExitLegPlacement>,

    /// The take-profit leg, if the request moved it
    #[serde(skip_serializing_if = "Option::is_none")]
    pub take_profit: Option<ExitLegPlacement>,
}

/// Result of closing all positions.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub struct CloseAllPositionsResult {
    /// Order handles for each closing order created
    pub orders: Vec<super::OrderHandle>,
}
