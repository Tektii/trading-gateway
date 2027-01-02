// False positive from utoipa OpenApi derive macro
#![allow(clippy::needless_for_each)]

//! REST API routes and handlers for the gateway.
//!
//! This module provides a router factory and all handler implementations
//! for the unified trading gateway API.

// Errors are documented in utoipa path macro responses, not Rust docs
#![allow(clippy::missing_errors_doc)]

use axum::{
    Json,
    extract::{Path, Query, State},
    response::IntoResponse,
};
use rust_decimal::Decimal;
use tracing::{Instrument, debug, error, info, instrument};
use utoipa::OpenApi;
use utoipa_axum::{router::OpenApiRouter, routes};

use crate::circuit_breaker::CircuitBreakerSnapshot;
use crate::error::{ApiError, ErrorCode, GatewayError};
use crate::exit_management::{ExitEntry, ExitLegType, PlacementResult, ReplaceExitLegError};
use crate::limit_close;
use crate::models::{
    Account, AssetClass, Bar, BarParams, CancelAllResult, CancelOrderResult, Capabilities,
    ClosePositionRequest, ConnectionStatus, DetailedHealthStatus, ExitLegPlacement, HealthStatus,
    MarginMode, ModifyOrderRequest, ModifyOrderResult, ModifyPositionExitsRequest,
    ModifyPositionExitsResult, Order, OrderHandle, OrderQueryParams, OrderRequest, OrderStatus,
    OrderType, OverallStatus, Position, PositionMode, PositionSide, ProviderHealth, Quote,
    ReadyStatus, RejectReason, Side, Timeframe, Trade, TradeQueryParams, TradingPlatform,
    TrailingType,
};
use crate::websocket::messages::{
    AccountEventType, ConnectionEventType, OrderEventType, PingPayload, PositionEventType,
    RateLimitEventType, TradeEventType, WsErrorCode, WsMessage,
};

use super::extractors::{OptionalValidatedJson, ValidatedJson};
use super::state::GatewayState;

/// Query parameters for cancelling all orders.
#[derive(Debug, Clone, Default, serde::Deserialize, utoipa::ToSchema, utoipa::IntoParams)]
pub struct CancelAllOrdersParams {
    /// Filter by symbol (None = cancel all orders)
    pub symbol: Option<String>,
}

/// Request body for get positions with optional symbol filter.
#[derive(Debug, Clone, Default, serde::Deserialize, utoipa::ToSchema, utoipa::IntoParams)]
pub struct GetPositionsParams {
    /// Optional symbol to filter positions.
    pub symbol: Option<String>,
}

/// Query parameters for closing all positions.
#[derive(Debug, Clone, Default, serde::Deserialize, utoipa::ToSchema, utoipa::IntoParams)]
pub struct CloseAllPositionsParams {
    /// Filter by symbol (None = close all positions)
    pub symbol: Option<String>,
}

/// Run a handler's work in its own task, so that it finishes even if the caller stops
/// waiting: that ends the handler, and the broker may already have acted on the request.
async fn run_to_completion<T: Send + 'static>(
    action: &str,
    work: impl Future<Output = Result<T, GatewayError>> + Send + 'static,
) -> Result<T, GatewayError> {
    tokio::spawn(work.in_current_span())
        .await
        .map_err(|e| GatewayError::internal(format!("{action} did not finish: {e}")))?
}

/// Get account information.
///
/// Returns current balances, margin, equity, and buying power.
#[utoipa::path(
    get,
    path = "/account",
    responses(
        (status = 200, description = "Account information", body = Account),
        (status = 503, description = "Provider unavailable", body = ApiError)
    ),
    tag = "account"
)]
#[instrument(skip(state), fields(provider))]
pub async fn get_account(
    State(state): State<GatewayState>,
) -> Result<impl IntoResponse, GatewayError> {
    let platform = state.platform();
    tracing::Span::current().record("platform", platform.to_string());

    let adapter = state.adapter();
    let account = adapter.get_account().await?;
    Ok(Json(account))
}

/// Submit a new order.
///
/// Returns an order handle with the assigned order ID.
#[utoipa::path(
    post,
    path = "/orders",
    request_body = OrderRequest,
    responses(
        (status = 201, description = "Order submitted", body = OrderHandle),
        (status = 400, description = "Invalid request", body = ApiError),
        (status = 422, description = "Order rejected", body = ApiError),
        (status = 501, description = "Operation not supported by provider", body = ApiError),
        (status = 503, description = "Provider unavailable", body = ApiError)
    ),
    tag = "orders"
)]
#[instrument(skip(state, request), fields(provider, symbol, correlation_id))]
pub async fn submit_order(
    State(state): State<GatewayState>,
    ValidatedJson(request): ValidatedJson<OrderRequest>,
) -> Result<impl IntoResponse, GatewayError> {
    request.validate_semantics()?;

    if state.is_shutting_down() {
        return Err(GatewayError::ShuttingDown);
    }

    let platform = state.platform();
    let correlation_id = uuid::Uuid::new_v4().to_string();
    tracing::Span::current().record("platform", platform.to_string());
    tracing::Span::current().record("symbol", &request.symbol);
    tracing::Span::current().record("correlation_id", &correlation_id);

    run_to_completion("Submit", async move {
        let adapter = state.adapter();
        let router = state.provider_registry().get_event_router(platform).await;
        let connections = router.as_ref().map(|r| r.state_manager().connections());

        let start = std::time::Instant::now();
        let result = adapter.submit_order(&request).await;
        let elapsed = start.elapsed().as_secs_f64();

        metrics::histogram!(
            "gateway_order_submit_duration_seconds",
            "platform" => platform.header_value(),
        )
        .record(elapsed);

        let mut handle = result?;

        // Its fill may never be on the broker's stream, if that is down. A tracked order
        // is looked up when the stream is back.
        if let (Some(router), Some(connections)) = (router, connections) {
            router
                .state_manager()
                .track_submitted_order(&handle.id, &request, connections);
        }

        register_pending_exits(&state, &request, &handle.id).await;

        metrics::counter!(
            "gateway_orders_submitted_total",
            "platform" => platform.header_value(),
        )
        .increment(1);

        state.correlation_store().store(&handle.id, &correlation_id);
        handle.correlation_id = Some(correlation_id);

        debug!(
            correlation_id = handle.correlation_id.as_deref().unwrap_or(""),
            order_id = %handle.id,
            symbol = %request.symbol,
            side = ?request.side,
            order_type = ?request.order_type,
            quantity = %request.quantity,
            status = ?handle.status,
            "Order submitted"
        );

        Ok((axum::http::StatusCode::CREATED, Json(handle)))
    })
    .await
}

/// Register attached SL/TP as pending exits when the platform relies on the
/// gateway to synthesize them (`PendingSlTp`).
///
/// Native-bracket/OCO platforms skip registration — the broker manages the
/// exits itself. A registration failure is sent to the strategy as an alert
/// rather than returned: the parent order is already live at the broker, so the
/// submission must still report success. A fill that raced ahead of registration
/// is replayed from the exit handler's unmatched-fill buffer.
async fn register_pending_exits(state: &GatewayState, request: &OrderRequest, order_id: &str) {
    use crate::adapter::BracketStrategy;

    if request.stop_loss.is_none() && request.take_profit.is_none() {
        return;
    }

    let adapter = state.adapter();
    if adapter.capabilities().bracket_strategy(request) != BracketStrategy::PendingSlTp {
        return;
    }

    let platform = state.platform();
    let Some(exit_handler) = state.exit_handler_registry().get(&platform) else {
        error!(
            order_id,
            %platform,
            "No exit handler registered for platform — SL/TP will not be placed"
        );
        return;
    };

    // A broker that dedupes a retried submit can hand back an order id that is
    // already registered; re-registering would double the exit quantity.
    if exit_handler.has_pending_for_primary(order_id) {
        info!(order_id, "Pending exits already registered — skipping");
        return;
    }

    match exit_handler.register(order_id, request) {
        Ok(legs) => {
            info!(
                order_id,
                stop_loss_registered = legs.stop_loss_id.is_some(),
                take_profit_registered = legs.take_profit_id.is_some(),
                "Registered pending SL/TP exits"
            );

            // The fill may have arrived on the event stream before this
            // registration; if so it was buffered — replay it now.
            let replayed = exit_handler
                .process_buffered_fill(order_id, adapter.as_ref())
                .await;
            let failed = replayed.iter().filter(|r| r.is_failed()).count();
            if failed > 0 {
                error!(
                    order_id,
                    failed, "Replayed buffered fill but some exit placements failed"
                );
            } else if !replayed.is_empty() {
                info!(
                    order_id,
                    placed = replayed.len(),
                    "Replayed buffered fill for newly registered exits"
                );
            }
            if let Some(router) = state.provider_registry().get_event_router(platform).await {
                router
                    .broadcast_unprotected_position_if_needed(order_id, &request.symbol, &replayed)
                    .await;
            }
        }
        Err(e) => {
            error!(
                order_id,
                error = %e,
                "Failed to register pending SL/TP exits — position may be unprotected"
            );
            alert_exits_lost(state, order_id, request, &e.to_string()).await;
        }
    }
}

/// Tell the strategy that none of the exits in `request` will be placed for an order
/// that is live at the broker.
async fn alert_exits_lost(
    state: &GatewayState,
    order_id: &str,
    request: &OrderRequest,
    reason: &str,
) {
    let registry = state.provider_registry();
    let Some(router) = registry.get_event_router(state.platform()).await else {
        return;
    };
    let lost: Vec<_> = [
        (ExitLegType::StopLoss, request.stop_loss),
        (ExitLegType::TakeProfit, request.take_profit),
    ]
    .into_iter()
    .filter(|(_, price)| price.is_some())
    // Never registered, so there is no placeholder to name.
    .map(|(leg, _)| PlacementResult::failed(String::new(), leg, reason.to_string(), 0))
    .collect();
    router
        .broadcast_unprotected_position_if_needed(order_id, &request.symbol, &lost)
        .await;
}

/// Fill in the entry order an exit leg protects, leaving an already-resolved
/// link alone.
///
/// Adapters for brokers with native brackets resolve the link during
/// translation, since only they see the broker payload that carries it. The
/// gateway's own `ExitHandler` is the fallback, covering the legs it
/// synthesized. This mirrors the precedence the broadcast path applies, so a
/// REST read and an order event agree on the same value.
fn resolve_parent_order_id(state: &GatewayState, order: &mut Order) {
    if order.parent_order_id.is_none() {
        order.parent_order_id = state.parent_order_id_for(&order.id);
    }
}

/// Add what only the gateway knows about an order the provider reported.
fn add_gateway_fields(state: &GatewayState, order: &mut Order) {
    order.correlation_id = state.correlation_store().get(&order.id);
    if order.oco_group_id.is_none() {
        order.oco_group_id = state.adapter().submitted_oco_group_id(&order.id);
    }
    resolve_parent_order_id(state, order);
}

/// Get order by ID.
#[utoipa::path(
    get,
    path = "/orders/{order_id}",
    params(
        ("order_id" = String, Path, description = "Order ID")
    ),
    responses(
        (status = 200, description = "Order details", body = Order),
        (status = 404, description = "Order not found", body = ApiError),
        (status = 503, description = "Provider unavailable", body = ApiError)
    ),
    tag = "orders"
)]
#[instrument(skip(state), fields(provider))]
pub async fn get_order(
    State(state): State<GatewayState>,
    Path(order_id): Path<String>,
) -> Result<impl IntoResponse, GatewayError> {
    let platform = state.platform();
    tracing::Span::current().record("platform", platform.to_string());

    let adapter = state.adapter();
    let mut order = adapter.get_order(&order_id).await?;
    add_gateway_fields(&state, &mut order);
    Ok(Json(order))
}

/// List open orders.
///
/// Filtered by `client_order_id` and not by `status`, it also finds an order that has
/// ended, on a provider that still lists it.
#[utoipa::path(
    get,
    path = "/orders",
    params(OrderQueryParams),
    responses(
        (status = 200, description = "List of orders", body = Vec<Order>),
        (status = 400, description = "Invalid query parameters", body = ApiError),
        (status = 503, description = "Provider unavailable", body = ApiError)
    ),
    tag = "orders"
)]
#[instrument(skip(state), fields(provider))]
pub async fn get_orders(
    State(state): State<GatewayState>,
    Query(params): Query<OrderQueryParams>,
) -> Result<impl IntoResponse, GatewayError> {
    let platform = state.platform();
    tracing::Span::current().record("platform", platform.to_string());

    let adapter = state.adapter();
    let mut orders = adapter.get_orders(&params.largest_page()).await?;
    for order in &mut orders {
        add_gateway_fields(&state, order);
    }
    Ok(Json(params.select(orders)))
}

/// Get order history.
#[utoipa::path(
    get,
    path = "/orders/history",
    params(OrderQueryParams),
    responses(
        (status = 200, description = "Order history", body = Vec<Order>),
        (status = 400, description = "Invalid query parameters", body = ApiError),
        (status = 503, description = "Provider unavailable", body = ApiError)
    ),
    tag = "orders"
)]
#[instrument(skip(state), fields(provider))]
pub async fn get_order_history(
    State(state): State<GatewayState>,
    Query(params): Query<OrderQueryParams>,
) -> Result<impl IntoResponse, GatewayError> {
    let platform = state.platform();
    tracing::Span::current().record("platform", platform.to_string());

    let adapter = state.adapter();
    let mut orders = adapter.get_order_history(&params.largest_page()).await?;
    for order in &mut orders {
        add_gateway_fields(&state, order);
    }
    Ok(Json(params.select(orders)))
}

/// Modify an existing order.
#[utoipa::path(
    patch,
    path = "/orders/{order_id}",
    params(
        ("order_id" = String, Path, description = "Order ID")
    ),
    request_body = ModifyOrderRequest,
    responses(
        (status = 200, description = "Order modified", body = ModifyOrderResult),
        (status = 400, description = "Invalid request", body = ApiError),
        (status = 404, description = "Order not found", body = ApiError),
        (status = 409, description = "Order not modifiable", body = ApiError),
        (status = 503, description = "Provider unavailable", body = ApiError)
    ),
    tag = "orders"
)]
#[instrument(skip(state, request), fields(provider))]
pub async fn modify_order(
    State(state): State<GatewayState>,
    Path(order_id): Path<String>,
    ValidatedJson(request): ValidatedJson<ModifyOrderRequest>,
) -> Result<impl IntoResponse, GatewayError> {
    let platform = state.platform();
    tracing::Span::current().record("platform", platform.to_string());

    // Read before the modify: the original's cancel event releases these, and can
    // arrive before the broker's response does.
    let waiting_exits = state
        .exit_handler_registry()
        .get(&platform)
        .map(|exits| exits.waiting_exits(&order_id))
        .unwrap_or_default();

    run_to_completion("Modify", async move {
        let result = state.adapter().modify_order(&order_id, &request).await?;
        if result.order.id != order_id {
            move_exits_to_replacement(&state, &order_id, &waiting_exits, &request, &result.order)
                .await;
        }
        Ok(Json(result))
    })
    .await
}

/// Move the exits waiting on a modified order to the new order that replaced it,
/// with any new exit prices from the request applied.
async fn move_exits_to_replacement(
    state: &GatewayState,
    original_id: &str,
    waiting_exits: &[ExitEntry],
    request: &ModifyOrderRequest,
    replacement: &Order,
) {
    let Some(exit_handler) = state.exit_handler_registry().get(&state.platform()) else {
        return;
    };
    let already_filled = exit_handler.has_filled(original_id);
    let original_exits = if already_filled {
        exit_handler
            .get_placeholders_for_primary(original_id)
            .iter()
            .filter_map(|placeholder_id| exit_handler.get_entry(placeholder_id))
            .collect()
    } else {
        waiting_exits.to_vec()
    };

    // An unusable price must not cost the order the exit it already has.
    let price = |requested: Option<Decimal>, leg_type| {
        requested
            .filter(|price| *price > Decimal::ZERO)
            .or_else(|| {
                let mut exits = original_exits.iter();
                exits
                    .find(|exit| exit.order_type == leg_type)
                    .map(|exit| exit.trigger_price)
            })
    };
    // Position events are matched to exits by the symbol the entry was submitted with.
    let symbol = original_exits
        .first()
        .map_or(&replacement.symbol, |exit| &exit.symbol);
    let mut order = OrderRequest::market(symbol, replacement.side, replacement.quantity);
    order
        .client_order_id
        .clone_from(&replacement.client_order_id);
    order.stop_loss = price(request.stop_loss, ExitLegType::StopLoss);
    order.take_profit = price(request.take_profit, ExitLegType::TakeProfit);

    // The exits stay with the original, because they cover what it filled.
    if already_filled {
        let reason = format!("order {original_id} had already filled at least in part");
        error!(
            original_id,
            replacement_id = %replacement.id,
            "Modified order had already filled at least in part — its replacement has no SL/TP"
        );
        alert_exits_lost(state, &replacement.id, &order, &reason).await;
        return;
    }

    // Registered before anything waits, as on submit, so that a position close in the
    // meantime finds the replacement's exits.
    register_pending_exits(state, &order, &replacement.id).await;
    exit_handler
        .detach_replaced_exits(original_id, &replacement.id)
        .await;
}

/// Cancel an order.
#[utoipa::path(
    delete,
    path = "/orders/{order_id}",
    params(
        ("order_id" = String, Path, description = "Order ID")
    ),
    responses(
        (status = 200, description = "Order cancelled", body = CancelOrderResult),
        (status = 404, description = "Order not found", body = ApiError),
        (status = 503, description = "Provider unavailable", body = ApiError)
    ),
    tag = "orders"
)]
#[instrument(skip(state), fields(provider))]
pub async fn cancel_order(
    State(state): State<GatewayState>,
    Path(order_id): Path<String>,
) -> Result<impl IntoResponse, GatewayError> {
    let platform = state.platform();
    tracing::Span::current().record("platform", platform.to_string());

    let adapter = state.adapter();
    let result = adapter.cancel_order(&order_id).await?;
    Ok(Json(result))
}

/// Cancel all orders.
///
/// Cancels all open orders, optionally filtered by symbol.
#[utoipa::path(
    delete,
    path = "/orders",
    params(CancelAllOrdersParams),
    responses(
        (status = 200, description = "Orders cancelled", body = CancelAllResult),
        (status = 400, description = "Invalid request", body = ApiError),
        (status = 503, description = "Provider unavailable", body = ApiError)
    ),
    tag = "orders"
)]
#[instrument(skip(state), fields(provider, symbol))]
pub async fn cancel_all_orders(
    State(state): State<GatewayState>,
    Query(params): Query<CancelAllOrdersParams>,
) -> Result<impl IntoResponse, GatewayError> {
    let platform = state.platform();
    tracing::Span::current().record("platform", platform.to_string());

    if let Some(ref s) = params.symbol {
        tracing::Span::current().record("symbol", s.as_str());
    }

    let adapter = state.adapter();
    let result = adapter.cancel_all_orders(params.symbol.as_deref()).await?;
    Ok(Json(result))
}

/// Get trade history.
#[utoipa::path(
    get,
    path = "/trades",
    params(TradeQueryParams),
    responses(
        (status = 200, description = "List of trades", body = Vec<Trade>),
        (status = 400, description = "Invalid query parameters", body = ApiError),
        (status = 503, description = "Provider unavailable", body = ApiError)
    ),
    tag = "trades"
)]
#[instrument(skip(state), fields(provider))]
pub async fn get_trades(
    State(state): State<GatewayState>,
    Query(params): Query<TradeQueryParams>,
) -> Result<impl IntoResponse, GatewayError> {
    let platform = state.platform();
    tracing::Span::current().record("platform", platform.to_string());

    let adapter = state.adapter();
    let trades = adapter.get_trades(&params).await?;
    Ok(Json(params.select(trades)))
}

/// Get open positions.
#[utoipa::path(
    get,
    path = "/positions",
    params(GetPositionsParams),
    responses(
        (status = 200, description = "List of positions", body = Vec<Position>),
        (status = 503, description = "Provider unavailable", body = ApiError)
    ),
    tag = "positions"
)]
#[instrument(skip(state), fields(provider))]
pub async fn get_positions(
    State(state): State<GatewayState>,
    Query(params): Query<GetPositionsParams>,
) -> Result<impl IntoResponse, GatewayError> {
    let platform = state.platform();
    tracing::Span::current().record("platform", platform.to_string());

    let adapter = state.adapter();
    let positions = adapter.get_positions(params.symbol.as_deref()).await?;
    Ok(Json(positions))
}

/// Get position by ID.
#[utoipa::path(
    get,
    path = "/positions/{position_id}",
    params(
        ("position_id" = String, Path, description = "Position ID")
    ),
    responses(
        (status = 200, description = "Position details", body = Position),
        (status = 404, description = "Position not found", body = ApiError),
        (status = 503, description = "Provider unavailable", body = ApiError)
    ),
    tag = "positions"
)]
#[instrument(skip(state), fields(provider))]
pub async fn get_position(
    State(state): State<GatewayState>,
    Path(position_id): Path<String>,
) -> Result<impl IntoResponse, GatewayError> {
    let platform = state.platform();
    tracing::Span::current().record("platform", platform.to_string());

    let adapter = state.adapter();
    let position = adapter.get_position(&position_id).await?;
    Ok(Json(position))
}

/// Close a position, at market or at a limit price.
///
/// A limit close waits at the broker as a limit order, and the position's
/// stop-loss and take-profit stay live while it does. If the broker refuses it
/// because one of them is live, that refusal is returned.
///
/// The gateway cancels the waiting order if the position closes some other way
/// first, or if less is left of it than the order would close. Oanda refuses
/// `LIMIT` as unsupported for one of several trades on the same side.
#[utoipa::path(
    delete,
    path = "/positions/{position_id}",
    params(
        ("position_id" = String, Path, description = "Position ID")
    ),
    request_body(content = Option<ClosePositionRequest>, description = "Optional close parameters"),
    responses(
        (status = 200, description = "Position close order created", body = OrderHandle),
        (status = 400, description = "Invalid close request", body = ApiError),
        (status = 404, description = "Position not found", body = ApiError),
        (status = 422, description = "Close order refused by the broker", body = ApiError),
        (status = 501, description = "Provider does not support this order type for a close", body = ApiError),
        (status = 503, description = "Provider unavailable", body = ApiError)
    ),
    tag = "positions"
)]
#[instrument(skip(state, request), fields(provider))]
pub async fn close_position(
    State(state): State<GatewayState>,
    Path(position_id): Path<String>,
    OptionalValidatedJson(request): OptionalValidatedJson<ClosePositionRequest>,
) -> Result<impl IntoResponse, GatewayError> {
    let platform = state.platform();
    tracing::Span::current().record("platform", platform.to_string());

    let adapter = state.adapter();
    let close_request = request.unwrap_or_default();
    let result = adapter.close_position(&position_id, &close_request).await;
    if close_request.order_type == Some(OrderType::Limit) {
        // On an error too: the broker may have placed the order all the same.
        limit_close::cancel_orphans_after_placing(adapter);
    }
    Ok(Json(result?))
}

/// Move a position's resting stop-loss or take-profit.
///
/// Moves the exit orders the gateway placed for this position when its entry
/// filled. The gateway uses the provider's native order modify where it exists,
/// and otherwise cancels and re-places the leg; if the replacement is rejected
/// the original exit is restored, so a failed call leaves the position as
/// protected as it was. A `502` means the original could not be restored and the
/// position is genuinely uncovered for that leg -- the same condition reported
/// on the WebSocket as `POSITION_UNPROTECTED`.
///
/// Only legs already tracked for the position can be moved; this does not
/// attach an exit to a position that has none. A leg that filled in parts rests
/// as several orders, and all of them move together.
///
/// Legs are moved one at a time and are not rolled back as a set: if a request
/// names both legs and the second fails, the first stays at its new price and
/// the call still reports the failure. Re-read the position to see where each
/// leg ended up.
#[utoipa::path(
    patch,
    path = "/positions/{position_id}",
    params(
        ("position_id" = String, Path, description = "Position ID")
    ),
    request_body = ModifyPositionExitsRequest,
    responses(
        (status = 200, description = "Exit legs moved", body = ModifyPositionExitsResult),
        (status = 400, description = "Request moves neither leg", body = ApiError),
        (status = 404, description = "Position not found", body = ApiError),
        (status = 409, description = "Leg not tracked, or move rejected and the original exit restored", body = ApiError),
        (status = 502, description = "Exit cancelled and could not be re-established — position unprotected", body = ApiError),
        (status = 503, description = "Provider unavailable", body = ApiError)
    ),
    tag = "positions"
)]
#[instrument(skip(state, request), fields(provider))]
pub async fn modify_position_exits(
    State(state): State<GatewayState>,
    Path(position_id): Path<String>,
    ValidatedJson(request): ValidatedJson<ModifyPositionExitsRequest>,
) -> Result<impl IntoResponse, GatewayError> {
    let platform = state.platform();
    tracing::Span::current().record("platform", platform.to_string());

    // Not part of the task: nothing has started yet, and a move whose caller has left
    // must not land after a newer one.
    state.adapter().get_position(&position_id).await?;

    run_to_completion("Exit move", async move {
        let adapter = state.adapter();
        let handler = state
            .exit_handler_registry()
            .get(&platform)
            .ok_or_else(|| GatewayError::unsupported("exit management", platform.to_string()))?;

        let mut result = ModifyPositionExitsResult {
            position_id: position_id.clone(),
            stop_loss: None,
            take_profit: None,
        };

        for (leg_type, new_price) in [
            (ExitLegType::StopLoss, request.stop_loss),
            (ExitLegType::TakeProfit, request.take_profit),
        ] {
            let Some(new_price) = new_price else {
                continue;
            };

            let entry = handler
                .live_exit_leg(&position_id, leg_type)
                .ok_or_else(|| GatewayError::OrderNotModifiable {
                    order_id: position_id.clone(),
                    reason: format!("position has no resting {leg_type} leg to move"),
                })?;

            let placement = match handler
                .replace_exit_leg(&entry.placeholder_id, new_price, adapter.as_ref())
                .await
            {
                Ok(placement) => placement,
                Err(e) => return Err(unprotected_or(&state, &position_id, leg_type, e).await),
            };

            match leg_type {
                ExitLegType::StopLoss => result.stop_loss = Some(placement),
                ExitLegType::TakeProfit => result.take_profit = Some(placement),
            }
        }

        Ok(Json(result))
    })
    .await
}

/// Convert a failed leg move into a `GatewayError`, broadcasting to connected
/// strategies first when the position was left without cover.
async fn unprotected_or(
    state: &GatewayState,
    position_id: &str,
    leg_type: ExitLegType,
    error: ReplaceExitLegError,
) -> GatewayError {
    match error {
        ReplaceExitLegError::StillProtected(e) => e,
        ReplaceExitLegError::Unprotected {
            cancelled_order_id,
            source,
            restore_error,
        } => {
            let message = format!(
                "{leg_type} for position {position_id} was cancelled and could not be \
                 re-established — the position is unprotected"
            );
            let details = serde_json::json!({
                "position_id": position_id,
                "leg_type": leg_type.to_string(),
                "cancelled_order_id": cancelled_order_id,
                "error": source.to_string(),
                "restore_error": restore_error.to_string(),
            });

            state
                .ws_connection_manager()
                .broadcast(WsMessage::error_with_details(
                    WsErrorCode::PositionUnprotected,
                    message.clone(),
                    details,
                ))
                .await;

            GatewayError::ProviderError {
                message,
                provider: None,
                source: None,
            }
        }
    }
}

/// Close all positions.
///
/// Closes all open positions, optionally filtered by symbol.
#[utoipa::path(
    delete,
    path = "/positions",
    params(CloseAllPositionsParams),
    responses(
        (status = 200, description = "Close orders created", body = Vec<OrderHandle>),
        (status = 503, description = "Provider unavailable", body = ApiError)
    ),
    tag = "positions"
)]
#[instrument(skip(state), fields(provider, symbol))]
pub async fn close_all_positions(
    State(state): State<GatewayState>,
    Query(params): Query<CloseAllPositionsParams>,
) -> Result<impl IntoResponse, GatewayError> {
    let platform = state.platform();
    tracing::Span::current().record("platform", platform.to_string());

    if let Some(ref s) = params.symbol {
        tracing::Span::current().record("symbol", s.as_str());
    }

    let adapter = state.adapter();
    let handles = match adapter.close_all_positions(params.symbol.as_deref()).await {
        Ok(handles) => handles,
        // Normalize: if position not found, return empty array instead of 404
        Err(GatewayError::PositionNotFound { .. }) => vec![],
        Err(e) => return Err(e),
    };
    Ok(Json(handles))
}

/// Get quote for a symbol.
#[utoipa::path(
    get,
    path = "/quotes/{symbol}",
    params(
        ("symbol" = String, Path, description = "Symbol in the provider's native format (e.g., F:EURUSD, AAPL)")
    ),
    responses(
        (status = 200, description = "Quote data", body = Quote),
        (status = 404, description = "Symbol not found", body = ApiError),
        (status = 503, description = "Provider unavailable", body = ApiError)
    ),
    tag = "market_data"
)]
#[instrument(skip(state), fields(provider))]
pub async fn get_quote(
    State(state): State<GatewayState>,
    Path(symbol): Path<String>,
) -> Result<impl IntoResponse, GatewayError> {
    let platform = state.platform();
    tracing::Span::current().record("platform", platform.to_string());

    let adapter = state.adapter();
    let quote = adapter.get_quote(&symbol).await?;
    Ok(Json(quote))
}

/// Get historical bars for a symbol.
///
/// Returns OHLCV candlestick data for the specified symbol and timeframe.
#[utoipa::path(
    get,
    path = "/bars/{symbol}",
    params(
        ("symbol" = String, Path, description = "Symbol (e.g., S:AAPL, F:EURUSD)"),
        BarParams
    ),
    responses(
        (status = 200, description = "Historical bar data", body = Vec<Bar>),
        (status = 400, description = "Invalid request (bad timeframe or symbol)", body = ApiError),
        (status = 404, description = "Symbol not found", body = ApiError),
        (status = 503, description = "Provider unavailable", body = ApiError)
    ),
    tag = "market_data"
)]
#[instrument(skip(state), fields(provider, symbol))]
pub async fn get_bars(
    State(state): State<GatewayState>,
    Path(symbol): Path<String>,
    Query(params): Query<BarParams>,
) -> Result<impl IntoResponse, GatewayError> {
    let platform = state.platform();
    tracing::Span::current().record("platform", platform.to_string());
    tracing::Span::current().record("symbol", &symbol);

    let adapter = state.adapter();
    let bars = adapter.get_bars(&symbol, &params).await?;
    Ok(Json(bars))
}

/// Get provider capabilities.
#[utoipa::path(
    get,
    path = "/capabilities",
    responses(
        (status = 200, description = "Provider capabilities", body = Capabilities),
        (status = 503, description = "Provider unavailable", body = ApiError)
    ),
    tag = "system"
)]
#[instrument(skip(state), fields(provider))]
pub async fn get_capabilities(
    State(state): State<GatewayState>,
) -> Result<impl IntoResponse, GatewayError> {
    let platform = state.platform();
    tracing::Span::current().record("platform", platform.to_string());

    let adapter = state.adapter();
    let caps = adapter.get_capabilities().await?;
    Ok(Json(caps))
}

/// Get connection status.
#[utoipa::path(
    get,
    path = "/status",
    responses(
        (status = 200, description = "Connection status", body = ConnectionStatus),
        (status = 503, description = "Provider unavailable", body = ApiError)
    ),
    tag = "system"
)]
#[instrument(skip(state), fields(provider))]
pub async fn get_connection_status(
    State(state): State<GatewayState>,
) -> Result<impl IntoResponse, GatewayError> {
    let platform = state.platform();
    tracing::Span::current().record("platform", platform.to_string());

    let adapter = state.adapter();
    let status = adapter.get_connection_status().await?;
    Ok(Json(status))
}

/// Status of both circuit breakers.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct CircuitBreakerStatusResponse {
    /// Adapter circuit breaker (provider outage detection).
    pub adapter: CircuitBreakerSnapshot,
    /// Exit order circuit breaker (SL/TP placement failure detection).
    pub exit_order: CircuitBreakerSnapshot,
}

/// Get the status of both circuit breakers.
#[utoipa::path(
    get,
    path = "/circuit-breakers",
    responses(
        (status = 200, description = "Circuit breaker status", body = CircuitBreakerStatusResponse)
    ),
    tag = "operations"
)]
#[instrument(skip(state))]
pub async fn get_circuit_breaker_status(
    State(state): State<GatewayState>,
) -> Result<impl IntoResponse, GatewayError> {
    let adapter_snapshot = state
        .adapter()
        .circuit_breaker_status()
        .await
        .unwrap_or_else(CircuitBreakerSnapshot::closed);

    let exit_snapshot = exit_order_snapshot(&state).await;

    Ok(Json(CircuitBreakerStatusResponse {
        adapter: adapter_snapshot,
        exit_order: exit_snapshot,
    }))
}

/// Reset both circuit breakers to closed state.
///
/// Returns 409 Conflict if either breaker is in cooldown (re-tripped within 60s of last reset).
#[utoipa::path(
    post,
    path = "/circuit-breakers/reset",
    responses(
        (status = 200, description = "Circuit breakers reset", body = CircuitBreakerStatusResponse),
        (status = 409, description = "Reset rejected — cooldown active", body = ApiError)
    ),
    tag = "operations"
)]
#[instrument(skip(state))]
pub async fn reset_circuit_breakers(
    State(state): State<GatewayState>,
) -> Result<impl IntoResponse, GatewayError> {
    let adapter = state.adapter();
    let platform = state.platform();

    let adapter_had_breaker = adapter.circuit_breaker_status().await.is_some();
    if adapter_had_breaker {
        let failure_count = adapter
            .circuit_breaker_status()
            .await
            .map_or(0, |s| s.failure_count);
        adapter.reset_adapter_circuit_breaker().await?;
        tracing::warn!(
            target = "adapter",
            failure_count_at_reset = failure_count,
            %platform,
            "Circuit breaker manually reset via API"
        );
    }

    if let Some(exit_handler) = state.exit_handler_registry().get(&platform) {
        let failure_count = exit_handler.circuit_breaker_failure_count().await;
        exit_handler
            .reset_circuit_breaker()
            .await
            .map_err(|msg| GatewayError::ResetCooldown {
                message: msg.to_string(),
            })?;
        tracing::warn!(
            target = "exit_order",
            failure_count_at_reset = failure_count,
            %platform,
            "Circuit breaker manually reset via API"
        );
    }

    metrics::counter!("gateway_circuit_breaker_resets_total").increment(1);

    let adapter_snapshot = adapter
        .circuit_breaker_status()
        .await
        .unwrap_or_else(CircuitBreakerSnapshot::closed);
    let exit_snapshot = exit_order_snapshot(&state).await;

    Ok(Json(CircuitBreakerStatusResponse {
        adapter: adapter_snapshot,
        exit_order: exit_snapshot,
    }))
}

/// Helper to build a snapshot of the exit order circuit breaker.
async fn exit_order_snapshot(state: &GatewayState) -> CircuitBreakerSnapshot {
    let platform = state.platform();
    if let Some(exit_handler) = state.exit_handler_registry().get(&platform) {
        let cb_state = exit_handler.circuit_breaker_state().await;
        let failure_count = exit_handler.circuit_breaker_failure_count().await;
        CircuitBreakerSnapshot {
            state: match cb_state {
                crate::exit_management::circuit_breaker::CircuitState::Closed => {
                    "closed".to_string()
                }
                crate::exit_management::circuit_breaker::CircuitState::Open => "open".to_string(),
            },
            failure_count,
        }
    } else {
        CircuitBreakerSnapshot::closed()
    }
}

/// Liveness probe endpoint.
///
/// Returns 200 OK if the process is up. Use for Kubernetes liveness probes.
/// This endpoint does not check provider connections or other dependencies.
#[utoipa::path(
    get,
    path = "/livez",
    responses(
        (status = 200, description = "Service is alive", body = HealthStatus)
    ),
    tag = "health"
)]
pub async fn get_livez() -> impl IntoResponse {
    Json(HealthStatus::ok())
}

/// Readiness probe endpoint.
///
/// Returns 200 OK if the adapter is configured and the gateway is not shutting down.
/// Returns 503 Service Unavailable otherwise. Use for Kubernetes readiness probes.
#[utoipa::path(
    get,
    path = "/readyz",
    responses(
        (status = 200, description = "Service is ready", body = ReadyStatus),
        (status = 503, description = "Service not ready", body = ReadyStatus)
    ),
    tag = "health"
)]
#[instrument(skip(state))]
pub async fn get_readyz(State(state): State<GatewayState>) -> impl IntoResponse {
    if state.is_shutting_down() {
        let status = ReadyStatus::not_ready("Gateway is shutting down");
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, Json(status));
    }

    let platform = state.platform();
    let status = ReadyStatus::ready(vec![platform.to_string()]);
    (axum::http::StatusCode::OK, Json(status))
}

/// Detailed health endpoint.
///
/// Returns per-provider connection status. A single provider with stale
/// data is reported as "degraded", not unhealthy — this avoids k8s
/// restart loops from transient broker blips.
///
/// Always returns 200; degraded status is informational.
#[utoipa::path(
    get,
    path = "/health",
    responses(
        (status = 200, description = "Gateway health details", body = DetailedHealthStatus)
    ),
    tag = "health"
)]
pub async fn get_health(State(state): State<GatewayState>) -> impl IntoResponse {
    let platform = state.platform();
    let provider_registry = state.provider_registry();

    let stale = provider_registry
        .get_staleness(platform)
        .await
        .unwrap_or_default();
    let connected = stale.is_empty();

    let provider = ProviderHealth {
        platform: platform.to_string(),
        connected,
        stale_instruments: stale,
    };

    let status = if connected {
        OverallStatus::Connected
    } else {
        OverallStatus::Degraded
    };

    Json(DetailedHealthStatus {
        status,
        version: env!("CARGO_PKG_VERSION").to_string(),
        git_sha: crate::models::build_git_sha(),
        providers: vec![provider],
    })
}

/// `OpenAPI` documentation for the gateway API.
#[derive(OpenApi)]
#[openapi(
    components(schemas(
        Side,
        PositionSide,
        OrderType,
        OrderStatus,
        TrailingType,
        MarginMode,
        AssetClass,
        PositionMode,
        RejectReason,
        Account,
        Order,
        OrderHandle,
        OrderRequest,
        OrderQueryParams,
        ModifyOrderRequest,
        ModifyOrderResult,
        CancelOrderResult,
        CancelAllResult,
        CancelAllOrdersParams,
        Position,
        ClosePositionRequest,
        ModifyPositionExitsRequest,
        ModifyPositionExitsResult,
        ExitLegPlacement,
        CloseAllPositionsParams,
        GetPositionsParams,
        Trade,
        TradeQueryParams,
        Quote,
        Bar,
        BarParams,
        Timeframe,
        Capabilities,
        ConnectionStatus,
        CircuitBreakerSnapshot,
        CircuitBreakerStatusResponse,
        HealthStatus,
        ReadyStatus,
        DetailedHealthStatus,
        ProviderHealth,
        OverallStatus,
        TradingPlatform,
        ApiError, ErrorCode,
        WsMessage,
        PingPayload,
        OrderEventType,
        PositionEventType,
        AccountEventType,
        ConnectionEventType,
        RateLimitEventType,
        TradeEventType,
        WsErrorCode,
    )),
    tags(
        (name = "account", description = "Account information"),
        (name = "orders", description = "Order management"),
        (name = "positions", description = "Position management"),
        (name = "trades", description = "Trade history"),
        (name = "market_data", description = "Market data"),
        (name = "system", description = "System status and capabilities"),
        (name = "operations", description = "Operational controls (circuit breakers)"),
        (name = "health", description = "Health and readiness probes")
    ),
    info(
        title = "Tektii Gateway API",
        version = "1.0.0",
        description = "Unified trading gateway API for multiple providers",
        license(name = "Elastic License 2.0", url = "https://www.elastic.co/licensing/elastic-license")
    )
)]
pub struct GatewayApiDoc;

/// Create the gateway API router.
///
/// Returns an `OpenApiRouter` ready to have state attached.
/// Use `.split_for_parts()` to get both the router and the `OpenAPI` specification.
///
/// # Example
///
/// ```ignore
/// use tektii_gateway_core::api::routes::{create_gateway_router, GatewayApiDoc};
/// use tektii_gateway_core::api::state::GatewayState;
///
/// let state = GatewayState::new(registry);
/// let (router, openapi) = create_gateway_router().split_for_parts();
/// let app = router.with_state(state);
/// ```
pub fn create_gateway_router() -> OpenApiRouter<GatewayState> {
    let api_routes = OpenApiRouter::new()
        .routes(routes!(get_account))
        // Orders - note: specific routes must come before parameterized routes
        .routes(routes!(get_order_history))
        .routes(routes!(submit_order, get_orders, cancel_all_orders))
        .routes(routes!(get_order, modify_order, cancel_order))
        .routes(routes!(get_positions, close_all_positions))
        .routes(routes!(get_position, close_position, modify_position_exits))
        .routes(routes!(get_trades))
        .routes(routes!(get_quote))
        .routes(routes!(get_bars))
        .routes(routes!(get_capabilities))
        .routes(routes!(get_connection_status))
        .routes(routes!(get_circuit_breaker_status))
        .routes(routes!(reset_circuit_breakers));

    OpenApiRouter::with_openapi(GatewayApiDoc::openapi())
        .nest("/v1", api_routes)
        .routes(routes!(get_livez))
        .routes(routes!(get_readyz))
        .routes(routes!(get_health))
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    use super::*;
    use crate::test_helpers::test_gateway_state;

    /// Build a minimal router with state for testing.
    fn test_app(state: GatewayState) -> axum::Router {
        let (router, _api) = create_gateway_router().split_for_parts();
        router.with_state(state)
    }

    #[tokio::test]
    async fn livez_returns_200_ok() {
        let state = test_gateway_state();
        let app = test_app(state);

        let resp = app
            .oneshot(Request::get("/livez").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn readyz_returns_200_when_adapter_configured() {
        let state = test_gateway_state();
        let app = test_app(state);

        let resp = app
            .oneshot(Request::get("/readyz").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn readyz_returns_503_when_shutting_down() {
        let state = test_gateway_state();
        state.set_shutting_down();
        let app = test_app(state);

        let resp = app
            .oneshot(Request::get("/readyz").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["ready"], false);
        assert_eq!(json["message"], "Gateway is shutting down");
    }

    #[tokio::test]
    async fn submit_order_returns_503_when_shutting_down() {
        let state = test_gateway_state();
        state.set_shutting_down();
        let app = test_app(state);

        let resp = app
            .oneshot(
                Request::post("/v1/orders")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"symbol":"AAPL","side":"BUY","order_type":"MARKET","quantity":"1"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["code"], "SHUTTING_DOWN");
    }

    #[tokio::test]
    async fn health_returns_connected_with_single_provider() {
        let state = test_gateway_state();
        let app = test_app(state);

        let resp = app
            .oneshot(Request::get("/health").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["status"], "connected");
        assert_eq!(json["version"], env!("CARGO_PKG_VERSION"));
        // GIT_SHA is unset under test, so the field falls back to "unknown".
        assert!(json["git_sha"].is_string());
        assert_eq!(json["providers"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn openapi_spec_has_v1_prefix_for_api_routes() {
        let (_router, api) = create_gateway_router().split_for_parts();
        let paths: Vec<&str> = api.paths.paths.keys().map(|s| s.as_str()).collect();

        assert!(
            paths.contains(&"/v1/account"),
            "expected /v1/account in spec, got: {paths:?}"
        );
        assert!(
            paths.contains(&"/v1/orders"),
            "expected /v1/orders in spec, got: {paths:?}"
        );
        assert!(
            paths.contains(&"/v1/positions"),
            "expected /v1/positions in spec, got: {paths:?}"
        );

        assert!(
            paths.contains(&"/livez"),
            "expected /livez at root, got: {paths:?}"
        );
        assert!(
            paths.contains(&"/readyz"),
            "expected /readyz at root, got: {paths:?}"
        );
        assert!(
            paths.contains(&"/health"),
            "expected /health at root, got: {paths:?}"
        );
    }

    #[tokio::test]
    async fn health_returns_200_always() {
        // Even when shutting down, /health returns 200 (degraded is informational)
        let state = test_gateway_state();
        state.set_shutting_down();
        let app = test_app(state);

        let resp = app
            .oneshot(Request::get("/health").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn get_circuit_breaker_status_returns_closed_by_default() {
        let state = test_gateway_state();
        let app = test_app(state);

        let resp = app
            .oneshot(
                Request::get("/v1/circuit-breakers")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["adapter"]["state"], "closed");
        assert_eq!(json["adapter"]["failure_count"], 0);
        assert_eq!(json["exit_order"]["state"], "closed");
        assert_eq!(json["exit_order"]["failure_count"], 0);
    }

    #[tokio::test]
    async fn reset_circuit_breakers_returns_200() {
        let state = test_gateway_state();
        let app = test_app(state);

        let resp = app
            .oneshot(
                Request::post("/v1/circuit-breakers/reset")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["adapter"]["state"], "closed");
        assert_eq!(json["exit_order"]["state"], "closed");
    }
}
