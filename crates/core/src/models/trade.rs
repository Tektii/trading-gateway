//! Trade/fill record types.

use std::cmp::Reverse;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::{Side, same_symbol};

/// Individual trade/fill record.
///
/// A trade is the raw execution record: what was filled, at what price, for what
/// fee. It carries no profit and loss — PnL is a property of a position, not of a
/// single fill. For PnL, read `unrealized_pnl` and `realized_pnl` on `Position`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub struct Trade {
    /// Unique trade identifier from provider
    pub id: String,

    /// Order ID this trade belongs to
    pub order_id: String,

    /// Symbol traded
    pub symbol: String,

    /// Trade side (buy or sell)
    pub side: Side,

    /// Fill quantity in base units
    pub quantity: Decimal,

    /// Fill price
    pub price: Decimal,

    /// Commission/fee amount for this trade
    pub commission: Decimal,

    /// Currency of the commission (e.g., "USD", "USDT", "BNB")
    pub commission_currency: String,

    /// Whether this trade was a maker (added liquidity) or taker.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_maker: Option<bool>,

    /// Trade execution timestamp
    pub timestamp: DateTime<Utc>,
}

/// Query parameters for listing trades.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema, utoipa::IntoParams)]
#[serde(rename_all = "snake_case")]
pub struct TradeQueryParams {
    /// Filter by symbol
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,

    /// Filter by order ID
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,

    /// Return trades after this time (inclusive)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<DateTime<Utc>>,

    /// Return trades before this time (exclusive)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<DateTime<Utc>>,

    /// Maximum number of trades to return, newest first
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

impl TradeQueryParams {
    /// The trades that match every filter, newest first, up to the limit.
    #[must_use]
    pub fn select(&self, mut trades: Vec<Trade>) -> Vec<Trade> {
        trades.retain(|trade| self.matches(trade));
        // Ids are random in a backtest, so they only settle what nothing else does.
        let tie_break = |trade: &Trade| {
            (
                trade.symbol.clone(),
                trade.side == Side::Sell,
                trade.price,
                trade.quantity,
                trade.commission,
                trade.order_id.clone(),
                trade.id.clone(),
            )
        };
        trades.sort_by_cached_key(|trade| (Reverse(trade.timestamp), tie_break(trade)));
        trades.truncate(self.limit.map_or(usize::MAX, |limit| limit as usize));
        trades
    }

    fn matches(&self, trade: &Trade) -> bool {
        let symbol = |symbol: &String| same_symbol(&trade.symbol, symbol);

        self.symbol.as_ref().is_none_or(symbol)
            && self
                .order_id
                .as_ref()
                .is_none_or(|id| trade.order_id == *id)
            && self.since.is_none_or(|since| trade.timestamp >= since)
            && self.until.is_none_or(|until| trade.timestamp < until)
    }
}
