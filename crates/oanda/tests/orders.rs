mod helpers;

use std::sync::Arc;

use helpers::{
    oanda_account_json, oanda_ioc_cancel_json, oanda_market_fill_json, oanda_order_json,
    oanda_pending_order_json, oanda_reject_json, test_adapter,
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::json;
use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::error::GatewayError;
use tektii_gateway_core::models::{
    ModifyOrderRequest, OrderQueryParams, OrderRequest, OrderStatus, OrderType, Side, TimeInForce,
};
use tektii_gateway_core::websocket::messages::{
    AccountEventType, OrderEventType, TradeEventType, WsMessage,
};
use tektii_gateway_test_support::harness::spawn_test_gateway_with_adapter;
use tektii_gateway_test_support::models::test_order_request;
use tektii_gateway_test_support::wiremock_helpers::{mount_json, start_mock_server};
use tokio::sync::mpsc;

fn forex_order(symbol: &str, side: Side, order_type: OrderType, qty: Decimal) -> OrderRequest {
    OrderRequest {
        symbol: symbol.to_string(),
        side,
        quantity: qty,
        order_type,
        ..test_order_request()
    }
}

#[tokio::test]
async fn submit_market_order_fill() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_market_fill_json(&json!({})),
    )
    .await;

    let request = forex_order("EUR_USD", Side::Buy, OrderType::Market, dec!(10000));
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "456");
    assert_eq!(handle.status, OrderStatus::Filled);
}

/// The gateway does not link orders on OANDA, so both orders of a pair could fill.
#[tokio::test]
async fn an_order_with_an_oco_group_is_refused_before_anything_is_sent() {
    let (server, base_url) = start_mock_server().await;
    let orders = "/v3/accounts/test-account-123/orders";
    let filled = oanda_market_fill_json(&json!({}));
    mount_json(&server, "POST", orders, 201, filled).await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    let order =
        forex_order("EUR_USD", Side::Buy, OrderType::Market, dec!(10000)).with_oco_group("pair");
    let response = reqwest::Client::new()
        .post(format!("{}/orders", gateway.base_url()))
        .json(&order)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 400);
    let body = response.text().await.unwrap();
    assert!(body.contains("oco_group_id"), "{body}");
    let sent = server.received_requests().await.unwrap();
    assert!(sent.is_empty(), "nothing goes to OANDA: {sent:?}");
}

#[tokio::test]
async fn submit_market_order_fill_uses_wire_order_id() {
    // OANDA spells the wire field `orderID` (capital ID). The handle and the
    // emitted fill event must both carry that order id — which is the create
    // transaction id — not the ORDER_FILL transaction id.
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.provider_event_tx_handle().write().await = Some(tx);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_market_fill_json(&json!({"orderID": "455"})),
    )
    .await;

    let request = forex_order("EUR_USD", Side::Buy, OrderType::Market, dec!(10000));
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "455", "handle carries the wire order id");
    assert_eq!(handle.status, OrderStatus::Filled);

    let event = rx.try_recv().expect("fill event published");
    let WsMessage::Order {
        event: event_type,
        order,
        ..
    } = event.msg
    else {
        panic!("expected an order event");
    };
    assert_eq!(event_type, OrderEventType::OrderFilled);
    assert_eq!(order.id, "455", "fill event carries the wire order id");
}

#[tokio::test]
async fn submit_market_order_fill_emits_account_snapshot() {
    // A synchronous REST fill must be followed by exactly one account
    // snapshot on the strategy stream: balance from the fill's own
    // accountBalance, equity/margin/unrealized from the summary fetch.
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.provider_event_tx_handle().write().await = Some(tx);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_market_fill_json(&json!({"accountBalance": "100123.45"})),
    )
    .await;
    mount_json(
        &server,
        "GET",
        "/v3/accounts/test-account-123/summary",
        200,
        oanda_account_json(),
    )
    .await;

    let request = forex_order("EUR_USD", Side::Buy, OrderType::Market, dec!(10000));
    adapter.submit_order(&request).await.unwrap();

    let first = rx.try_recv().expect("fill event published");
    let WsMessage::Order {
        event: event_type, ..
    } = first.msg
    else {
        panic!("expected an order event first");
    };
    assert_eq!(event_type, OrderEventType::OrderFilled);

    let second = rx.try_recv().expect("trade frame follows the fill");
    assert!(matches!(second.msg, WsMessage::Trade { .. }));

    let third = rx.try_recv().expect("account snapshot follows the fill");
    let WsMessage::Account {
        event,
        account,
        timestamp,
    } = third.msg
    else {
        panic!("expected an account event after the fill");
    };
    assert_eq!(event, AccountEventType::BalanceUpdated);
    assert_eq!(
        timestamp,
        "2024-01-15T10:30:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap(),
        "snapshot timestamp comes from the fill transaction time"
    );
    assert_eq!(account.balance, dec!(100123.45));
    assert_eq!(account.equity, dec!(100500.00));
    assert_eq!(account.margin_used, dec!(5000.00));
    assert_eq!(account.margin_available, dec!(95000.00));
    assert_eq!(account.unrealized_pnl, dec!(500.00));
    assert_eq!(account.currency, "USD");
    assert!(rx.try_recv().is_err(), "exactly three events expected");
}

#[tokio::test]
async fn submit_market_order_fill_emits_trade_and_financing_frames() {
    // Frame parity with the transaction stream: whichever path publishes a
    // fill, strategies receive the same shape — Order, Trade (carrying the
    // per-fill commission), Financing (when the fill settles carry), then
    // the account snapshot.
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.provider_event_tx_handle().write().await = Some(tx);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_market_fill_json(&json!({
            "orderID": "455",
            "commission": "1.25",
            "financing": "-0.50"
        })),
    )
    .await;
    mount_json(
        &server,
        "GET",
        "/v3/accounts/test-account-123/summary",
        200,
        oanda_account_json(),
    )
    .await;

    let request = forex_order("EUR_USD", Side::Buy, OrderType::Market, dec!(10000));
    adapter.submit_order(&request).await.unwrap();

    let first = rx.try_recv().expect("fill event published");
    assert!(matches!(
        first.msg,
        WsMessage::Order {
            event: OrderEventType::OrderFilled,
            ..
        }
    ));

    let second = rx.try_recv().expect("trade frame follows the fill");
    let WsMessage::Trade { event, trade, .. } = second.msg else {
        panic!("expected a trade event after the fill");
    };
    assert_eq!(event, TradeEventType::TradeFilled);
    assert_eq!(trade.id, "456", "trade id is the fill transaction id");
    assert_eq!(trade.order_id, "455");
    assert_eq!(trade.symbol, "EUR_USD");
    assert_eq!(trade.side, Side::Buy);
    assert_eq!(trade.quantity, dec!(10000));
    assert_eq!(trade.price, dec!(1.10000));
    assert_eq!(trade.commission, dec!(1.25));

    let third = rx.try_recv().expect("financing frame follows the trade");
    let WsMessage::Financing { symbol, amount, .. } = third.msg else {
        panic!("expected a financing event after the trade");
    };
    assert_eq!(symbol, "EUR_USD");
    assert_eq!(amount, dec!(-0.50));

    let fourth = rx
        .try_recv()
        .expect("account snapshot follows the fill frames");
    assert!(matches!(fourth.msg, WsMessage::Account { .. }));

    assert!(rx.try_recv().is_err(), "exactly four events expected");
}

#[tokio::test]
async fn submit_fill_without_financing_emits_no_financing_frame() {
    // Zero/absent financing books no cash flow — no Financing frame, same as
    // the stream conversion.
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.provider_event_tx_handle().write().await = Some(tx);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_market_fill_json(&json!({"commission": "0.0000", "financing": "0.0000"})),
    )
    .await;

    let request = forex_order("EUR_USD", Side::Buy, OrderType::Market, dec!(10000));
    adapter.submit_order(&request).await.unwrap();

    let first = rx.try_recv().expect("fill event published");
    assert!(matches!(first.msg, WsMessage::Order { .. }));
    let second = rx.try_recv().expect("trade frame follows the fill");
    let WsMessage::Trade { trade, .. } = second.msg else {
        panic!("expected a trade event after the fill");
    };
    assert_eq!(trade.commission, Decimal::ZERO);
    assert!(
        rx.try_recv().is_err(),
        "no financing frame and no snapshot (summary not mounted)"
    );
}

#[tokio::test]
async fn submit_fill_snapshot_balance_falls_back_to_summary() {
    // OANDA omits accountBalance on some fill responses; the snapshot then
    // carries the summary's balance instead of being dropped.
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.provider_event_tx_handle().write().await = Some(tx);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_market_fill_json(&json!({})),
    )
    .await;
    mount_json(
        &server,
        "GET",
        "/v3/accounts/test-account-123/summary",
        200,
        oanda_account_json(),
    )
    .await;

    let request = forex_order("EUR_USD", Side::Buy, OrderType::Market, dec!(10000));
    adapter.submit_order(&request).await.unwrap();

    let first = rx.try_recv().expect("fill event published");
    assert!(matches!(first.msg, WsMessage::Order { .. }));

    let second = rx.try_recv().expect("trade frame follows the fill");
    assert!(matches!(second.msg, WsMessage::Trade { .. }));

    let third = rx.try_recv().expect("account snapshot follows the fill");
    let WsMessage::Account { account, .. } = third.msg else {
        panic!("expected an account event after the fill");
    };
    assert_eq!(account.balance, dec!(100000.00));
    assert!(rx.try_recv().is_err(), "exactly three events expected");
}

#[tokio::test]
async fn submit_fill_skips_account_snapshot_when_summary_fails() {
    // A failed summary fetch must drop the snapshot, never emit zeros --
    // and must not block the fill event or the order handle.
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.provider_event_tx_handle().write().await = Some(tx);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_market_fill_json(&json!({"accountBalance": "100123.45"})),
    )
    .await;
    mount_json(
        &server,
        "GET",
        "/v3/accounts/test-account-123/summary",
        500,
        json!({"errorMessage": "internal server error"}),
    )
    .await;

    let request = forex_order("EUR_USD", Side::Buy, OrderType::Market, dec!(10000));
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.status, OrderStatus::Filled);

    let first = rx.try_recv().expect("fill event published");
    assert!(matches!(first.msg, WsMessage::Order { .. }));
    let second = rx.try_recv().expect("trade frame follows the fill");
    assert!(matches!(second.msg, WsMessage::Trade { .. }));
    assert!(
        rx.try_recv().is_err(),
        "no account snapshot expected when the summary fetch fails"
    );
}

#[tokio::test]
async fn submit_limit_order_pending() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_pending_order_json(&json!({})),
    )
    .await;

    let request = OrderRequest {
        limit_price: Some(dec!(1.10000)),
        ..forex_order("EUR_USD", Side::Buy, OrderType::Limit, dec!(10000))
    };
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "789");
    assert_eq!(handle.status, OrderStatus::Open);
}

#[tokio::test]
async fn submit_ioc_limit_miss_returns_cancelled() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_ioc_cancel_json(),
    )
    .await;

    let request = OrderRequest {
        limit_price: Some(dec!(1.10000)),
        time_in_force: TimeInForce::Ioc,
        ..forex_order("EUR_USD", Side::Buy, OrderType::Limit, dec!(10000))
    };
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "1981");
    assert_eq!(handle.status, OrderStatus::Cancelled);
}

#[tokio::test]
async fn submit_ioc_limit_miss_emits_cancel_event() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.provider_event_tx_handle().write().await = Some(tx);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_ioc_cancel_json(),
    )
    .await;
    // Mount a healthy summary so a wrongly-wired account snapshot on the
    // cancel path would actually emit and trip the exactly-one-event check
    // below, rather than being silently skipped on a 404.
    mount_json(
        &server,
        "GET",
        "/v3/accounts/test-account-123/summary",
        200,
        oanda_account_json(),
    )
    .await;

    let request = OrderRequest {
        limit_price: Some(dec!(1.10000)),
        time_in_force: TimeInForce::Ioc,
        client_order_id: Some("client-ioc-1".to_string()),
        ..forex_order("EUR_USD", Side::Buy, OrderType::Limit, dec!(10000))
    };
    adapter.submit_order(&request).await.unwrap();

    let event = rx
        .try_recv()
        .expect("cancel event published on the provider stream");
    let WsMessage::Order {
        event: event_type,
        order,
        ..
    } = event.msg
    else {
        panic!("expected an order event");
    };
    assert_eq!(event_type, OrderEventType::OrderCancelled);
    assert_eq!(order.status, OrderStatus::Cancelled);
    assert_eq!(order.id, "1981");
    assert_eq!(order.client_order_id.as_deref(), Some("client-ioc-1"));
    assert_eq!(order.filled_quantity, Decimal::ZERO);
    assert!(rx.try_recv().is_err(), "exactly one event expected");
}

#[tokio::test]
async fn submit_fill_takes_precedence_over_cancel() {
    // An IOC fill response can carry both a fill and a cancel transaction;
    // the fill must win, and only a fill event may reach strategies.
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.provider_event_tx_handle().write().await = Some(tx);

    let mut body = oanda_market_fill_json(&json!({}));
    body["orderCancelTransaction"] = json!({
        "id": "457",
        "type": "ORDER_CANCEL",
        "orderID": "455",
        "reason": "TIME_IN_FORCE_EXPIRED",
        "time": "2024-01-15T10:30:00.000000000Z"
    });
    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        body,
    )
    .await;

    let request = OrderRequest {
        limit_price: Some(dec!(1.10000)),
        time_in_force: TimeInForce::Ioc,
        ..forex_order("EUR_USD", Side::Buy, OrderType::Limit, dec!(10000))
    };
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.status, OrderStatus::Filled);

    let event = rx.try_recv().expect("fill event published");
    let WsMessage::Order {
        event: event_type, ..
    } = event.msg
    else {
        panic!("expected an order event");
    };
    assert_eq!(event_type, OrderEventType::OrderFilled);
    let second = rx.try_recv().expect("trade frame follows the fill");
    assert!(matches!(second.msg, WsMessage::Trade { .. }));
    assert!(rx.try_recv().is_err(), "no cancel event expected");
}

#[tokio::test]
async fn submit_partial_ioc_fill_reports_partial_then_cancel() {
    // OANDA reports a partially filled IOC as a fill transaction carrying the
    // filled units plus a cancel transaction for the dead remainder, in the
    // same create response. Strategies must see the real quantities — a
    // partial fill event followed by a terminal cancel — never a full fill.
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.provider_event_tx_handle().write().await = Some(tx);

    let mut body = oanda_market_fill_json(&json!({"units": "6000", "orderID": "455"}));
    body["orderCancelTransaction"] = json!({
        "id": "457",
        "type": "ORDER_CANCEL",
        "orderID": "455",
        "reason": "TIME_IN_FORCE_EXPIRED",
        "time": "2024-01-15T10:30:00.000000000Z"
    });
    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        body,
    )
    .await;
    // Healthy summary so the account snapshot actually emits — pinning that it
    // follows the order frames (partial fill, then cancel) rather than
    // interleaving them.
    mount_json(
        &server,
        "GET",
        "/v3/accounts/test-account-123/summary",
        200,
        oanda_account_json(),
    )
    .await;

    let request = OrderRequest {
        limit_price: Some(dec!(1.10000)),
        time_in_force: TimeInForce::Ioc,
        client_order_id: Some("client-ioc-2".to_string()),
        ..forex_order("EUR_USD", Side::Buy, OrderType::Limit, dec!(10000))
    };
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "455");
    assert_eq!(handle.status, OrderStatus::PartiallyFilled);

    let first = rx.try_recv().expect("partial fill event published");
    let WsMessage::Order {
        event: event_type,
        order,
        ..
    } = first.msg
    else {
        panic!("expected an order event");
    };
    assert_eq!(event_type, OrderEventType::OrderPartiallyFilled);
    assert_eq!(order.status, OrderStatus::PartiallyFilled);
    assert_eq!(order.id, "455");
    assert_eq!(order.client_order_id.as_deref(), Some("client-ioc-2"));
    assert_eq!(order.filled_quantity, dec!(6000));
    assert_eq!(order.remaining_quantity, dec!(4000));
    assert_eq!(order.average_fill_price, Some(dec!(1.10000)));

    let second = rx.try_recv().expect("trade frame follows the partial fill");
    let WsMessage::Trade { trade, .. } = second.msg else {
        panic!("expected a trade event after the partial fill");
    };
    assert_eq!(trade.quantity, dec!(6000), "trade carries the filled units");

    let third = rx.try_recv().expect("terminal cancel event published");
    let WsMessage::Order {
        event: event_type,
        order,
        ..
    } = third.msg
    else {
        panic!("expected an order event");
    };
    assert_eq!(event_type, OrderEventType::OrderCancelled);
    assert_eq!(order.status, OrderStatus::Cancelled);
    assert_eq!(order.id, "455");
    assert_eq!(order.client_order_id.as_deref(), Some("client-ioc-2"));
    assert_eq!(order.filled_quantity, dec!(6000));
    assert_eq!(order.remaining_quantity, dec!(4000));
    assert_eq!(order.average_fill_price, Some(dec!(1.10000)));

    let fourth = rx.try_recv().expect("account snapshot follows the cancel");
    let WsMessage::Account { event, .. } = fourth.msg else {
        panic!("expected an account event after the order frames");
    };
    assert_eq!(event, AccountEventType::BalanceUpdated);

    assert!(rx.try_recv().is_err(), "exactly four events expected");
}

#[tokio::test]
async fn submit_fill_missing_units_falls_back_to_full_fill() {
    // Defensive path: a fill transaction without a `units` field (not observed
    // from OANDA in practice) keeps the pre-existing full-fill report.
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.provider_event_tx_handle().write().await = Some(tx);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_market_fill_json(&json!({"units": null})),
    )
    .await;

    let request = forex_order("EUR_USD", Side::Buy, OrderType::Market, dec!(10000));
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.status, OrderStatus::Filled);

    let event = rx.try_recv().expect("fill event published");
    let WsMessage::Order {
        event: event_type,
        order,
        ..
    } = event.msg
    else {
        panic!("expected an order event");
    };
    assert_eq!(event_type, OrderEventType::OrderFilled);
    assert_eq!(order.filled_quantity, dec!(10000));
    assert_eq!(order.remaining_quantity, Decimal::ZERO);
}

#[tokio::test]
async fn submit_partial_ioc_fill_sell_side_uses_abs_units() {
    // Sell fills carry negative units on the wire; reported quantities are
    // unsigned.
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.provider_event_tx_handle().write().await = Some(tx);

    let mut body = oanda_market_fill_json(&json!({"units": "-6000", "orderID": "455"}));
    body["orderCancelTransaction"] = json!({
        "id": "457",
        "type": "ORDER_CANCEL",
        "orderID": "455",
        "reason": "TIME_IN_FORCE_EXPIRED",
        "time": "2024-01-15T10:30:00.000000000Z"
    });
    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        body,
    )
    .await;

    let request = OrderRequest {
        limit_price: Some(dec!(1.10000)),
        time_in_force: TimeInForce::Ioc,
        ..forex_order("EUR_USD", Side::Sell, OrderType::Limit, dec!(10000))
    };
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.status, OrderStatus::PartiallyFilled);

    let first = rx.try_recv().expect("partial fill event published");
    let WsMessage::Order {
        event: event_type,
        order,
        ..
    } = first.msg
    else {
        panic!("expected an order event");
    };
    assert_eq!(event_type, OrderEventType::OrderPartiallyFilled);
    assert_eq!(order.filled_quantity, dec!(6000));
    assert_eq!(order.remaining_quantity, dec!(4000));
}

#[tokio::test]
async fn submit_partial_fill_without_cancel_emits_partial_only() {
    // Defensive path: a partial fill with no accompanying cancel transaction
    // (not observed from OANDA in practice). The real quantities are reported
    // and the order stays non-terminal — no fabricated cancel event.
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.provider_event_tx_handle().write().await = Some(tx);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_market_fill_json(&json!({"units": "6000"})),
    )
    .await;

    let request = forex_order("EUR_USD", Side::Buy, OrderType::Market, dec!(10000));
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.status, OrderStatus::PartiallyFilled);

    let event = rx.try_recv().expect("partial fill event published");
    let WsMessage::Order {
        event: event_type,
        order,
        ..
    } = event.msg
    else {
        panic!("expected an order event");
    };
    assert_eq!(event_type, OrderEventType::OrderPartiallyFilled);
    assert_eq!(order.status, OrderStatus::PartiallyFilled);
    assert_eq!(order.filled_quantity, dec!(6000));
    assert_eq!(order.remaining_quantity, dec!(4000));

    let second = rx.try_recv().expect("trade frame follows the partial fill");
    assert!(matches!(second.msg, WsMessage::Trade { .. }));
    assert!(rx.try_recv().is_err(), "exactly two events expected");
}

#[tokio::test]
async fn submit_cancel_without_create_falls_back_to_cancel_id() {
    // Defensive path: a cancel transaction with no create transaction. Not
    // observed from Oanda in practice, but the handle must still be terminal.
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let mut body = oanda_ioc_cancel_json();
    body.as_object_mut()
        .unwrap()
        .remove("orderCreateTransaction");
    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        body,
    )
    .await;

    let request = OrderRequest {
        limit_price: Some(dec!(1.10000)),
        time_in_force: TimeInForce::Ioc,
        ..forex_order("EUR_USD", Side::Buy, OrderType::Limit, dec!(10000))
    };
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "1982");
    assert_eq!(handle.status, OrderStatus::Cancelled);
}

#[tokio::test]
async fn submit_stop_order() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_pending_order_json(&json!({"id": "790"})),
    )
    .await;

    let request = OrderRequest {
        stop_price: Some(dec!(1.09000)),
        ..forex_order("EUR_USD", Side::Sell, OrderType::Stop, dec!(5000))
    };
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "790");
    assert_eq!(handle.status, OrderStatus::Open);
}

#[tokio::test]
async fn submit_order_with_bracket() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_market_fill_json(&json!({"id": "460"})),
    )
    .await;

    let request = OrderRequest {
        stop_loss: Some(dec!(1.08000)),
        take_profit: Some(dec!(1.12000)),
        ..forex_order("EUR_USD", Side::Buy, OrderType::Market, dec!(10000))
    };
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "460");
    assert_eq!(handle.status, OrderStatus::Filled);
}

#[tokio::test]
async fn submit_bracket_stamps_leg_client_ids() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_market_fill_json(&json!({"id": "461"})),
    )
    .await;

    let request = OrderRequest {
        stop_loss: Some(dec!(1.08000)),
        take_profit: Some(dec!(1.12000)),
        client_order_id: Some("strat-42".to_string()),
        ..forex_order("EUR_USD", Side::Buy, OrderType::Market, dec!(10000))
    };
    adapter.submit_order(&request).await.unwrap();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body: serde_json::Value = requests[0].body_json().unwrap();
    let order = &body["order"];
    assert_eq!(order["clientExtensions"]["id"], "strat-42");
    assert_eq!(
        order["stopLossOnFill"]["clientExtensions"]["id"],
        "strat-42-sl"
    );
    assert_eq!(
        order["takeProfitOnFill"]["clientExtensions"]["id"],
        "strat-42-tp"
    );
}

#[tokio::test]
async fn submit_bracket_without_client_id_omits_leg_client_extensions() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_market_fill_json(&json!({"id": "462"})),
    )
    .await;

    let request = OrderRequest {
        stop_loss: Some(dec!(1.08000)),
        take_profit: Some(dec!(1.12000)),
        client_order_id: None,
        ..forex_order("EUR_USD", Side::Buy, OrderType::Market, dec!(10000))
    };
    adapter.submit_order(&request).await.unwrap();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body: serde_json::Value = requests[0].body_json().unwrap();
    let order = &body["order"];
    // The legs themselves must still be present — only clientExtensions is omitted.
    assert_eq!(order["stopLossOnFill"]["price"], "1.08000");
    assert_eq!(order["takeProfitOnFill"]["price"], "1.12000");
    assert!(order["stopLossOnFill"].get("clientExtensions").is_none());
    assert!(order["takeProfitOnFill"].get("clientExtensions").is_none());
}

#[tokio::test]
async fn submit_bracket_with_empty_client_id_omits_leg_client_extensions() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_market_fill_json(&json!({"id": "463"})),
    )
    .await;

    let request = OrderRequest {
        stop_loss: Some(dec!(1.08000)),
        take_profit: Some(dec!(1.12000)),
        client_order_id: Some(String::new()),
        ..forex_order("EUR_USD", Side::Buy, OrderType::Market, dec!(10000))
    };
    adapter.submit_order(&request).await.unwrap();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body: serde_json::Value = requests[0].body_json().unwrap();
    let order = &body["order"];
    assert_eq!(order["stopLossOnFill"]["price"], "1.08000");
    assert_eq!(order["takeProfitOnFill"]["price"], "1.12000");
    assert!(order["stopLossOnFill"].get("clientExtensions").is_none());
    assert!(order["takeProfitOnFill"].get("clientExtensions").is_none());
    // An empty client id must not be sent on the parent either.
    assert!(order.get("clientExtensions").is_none());
}

#[tokio::test]
async fn submit_order_with_client_order_id() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_pending_order_json(&json!({})),
    )
    .await;

    let request = OrderRequest {
        limit_price: Some(dec!(1.10000)),
        client_order_id: Some("my-client-001".to_string()),
        ..forex_order("EUR_USD", Side::Buy, OrderType::Limit, dec!(10000))
    };
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.client_order_id, Some("my-client-001".to_string()));
}

#[tokio::test]
async fn submit_order_rejected_via_transaction() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_reject_json("INSUFFICIENT_MARGIN"),
    )
    .await;

    let request = forex_order("EUR_USD", Side::Buy, OrderType::Market, dec!(10000));
    let err = adapter.submit_order(&request).await.unwrap_err();
    match err {
        GatewayError::OrderRejected { reject_code, .. } => {
            assert_eq!(reject_code, Some("INSUFFICIENT_FUNDS".to_string()));
        }
        other => panic!("Expected OrderRejected, got {other:?}"),
    }
}

#[tokio::test]
async fn submit_order_http_422() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        422,
        json!({"errorMessage": "Order rejected", "rejectReason": "MARKET_HALTED"}),
    )
    .await;

    let request = forex_order("EUR_USD", Side::Buy, OrderType::Market, dec!(10000));
    let err = adapter.submit_order(&request).await.unwrap_err();
    match err {
        GatewayError::OrderRejected { reject_code, .. } => {
            assert_eq!(reject_code, Some("MARKET_CLOSED".to_string()));
        }
        other => panic!("Expected OrderRejected, got {other:?}"),
    }
}

#[tokio::test]
async fn get_order_success() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/v3/accounts/test-account-123/orders/123",
        200,
        json!({"order": oanda_order_json(&json!({}))}),
    )
    .await;

    let order = adapter.get_order("123").await.unwrap();
    assert_eq!(order.id, "123");
    assert_eq!(order.symbol, "EUR_USD");
    assert_eq!(order.side, Side::Buy);
    assert_eq!(order.order_type, OrderType::Limit);
    assert_eq!(order.quantity, dec!(10000));
    assert_eq!(order.limit_price, Some(dec!(1.10000)));
    assert_eq!(order.status, OrderStatus::Open);
    assert_eq!(order.time_in_force, TimeInForce::Gtc);
}

#[tokio::test]
async fn get_order_sell_side() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/v3/accounts/test-account-123/orders/124",
        200,
        json!({"order": oanda_order_json(&json!({"id": "124", "units": "-5000"}))}),
    )
    .await;

    let order = adapter.get_order("124").await.unwrap();
    assert_eq!(order.side, Side::Sell);
    assert_eq!(order.quantity, dec!(5000));
}

#[tokio::test]
async fn get_order_not_found() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/v3/accounts/test-account-123/orders/999",
        404,
        json!({"errorMessage": "Order not found"}),
    )
    .await;

    let err = adapter.get_order("999").await.unwrap_err();
    assert!(matches!(err, GatewayError::OrderNotFound { .. }));
}

#[tokio::test]
async fn get_orders_success() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/v3/accounts/test-account-123/orders",
        200,
        json!({
            "orders": [
                oanda_order_json(&json!({"id": "1"})),
                oanda_order_json(&json!({"id": "2"})),
            ]
        }),
    )
    .await;

    let params = OrderQueryParams::default();
    let orders = adapter.get_orders(&params).await.unwrap();
    assert_eq!(orders.len(), 2);
    assert_eq!(orders[0].id, "1");
    assert_eq!(orders[1].id, "2");
}

#[tokio::test]
async fn get_orders_empty() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/v3/accounts/test-account-123/orders",
        200,
        json!({"orders": []}),
    )
    .await;

    let params = OrderQueryParams::default();
    let orders = adapter.get_orders(&params).await.unwrap();
    assert!(orders.is_empty());
}

#[tokio::test]
async fn get_orders_with_symbol_filter() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/v3/accounts/test-account-123/orders",
        200,
        json!({
            "orders": [oanda_order_json(&json!({}))]
        }),
    )
    .await;

    let params = OrderQueryParams {
        symbol: Some("EUR_USD".to_string()),
        ..Default::default()
    };
    let orders = adapter.get_orders(&params).await.unwrap();
    assert_eq!(orders.len(), 1);
}

#[tokio::test]
async fn get_order_history() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/v3/accounts/test-account-123/orders",
        200,
        json!({
            "orders": [
                oanda_order_json(&json!({"id": "10", "state": "FILLED"})),
                oanda_order_json(&json!({"id": "11", "state": "CANCELLED"})),
            ]
        }),
    )
    .await;

    let params = OrderQueryParams::default();
    let orders = adapter.get_order_history(&params).await.unwrap();
    assert_eq!(orders.len(), 2);
    assert_eq!(orders[0].status, OrderStatus::Filled);
    assert_eq!(orders[1].status, OrderStatus::Cancelled);
}

#[tokio::test]
async fn modify_order_success() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/v3/accounts/test-account-123/orders/100",
        200,
        json!({"order": oanda_order_json(&json!({"id": "100"}))}),
    )
    .await;

    // PUT replacement returns orderCreateTransaction with the new order id
    mount_json(
        &server,
        "PUT",
        "/v3/accounts/test-account-123/orders/100",
        201,
        json!({
            "orderCancelTransaction": {"id": "101", "type": "ORDER_CANCEL"},
            "orderCreateTransaction": {"id": "102", "type": "LIMIT_ORDER"}
        }),
    )
    .await;

    // adapter fetches the replacement order for its full details
    mount_json(
        &server,
        "GET",
        "/v3/accounts/test-account-123/orders/102",
        200,
        json!({"order": oanda_order_json(&json!({"id": "102", "price": "1.11000"}))}),
    )
    .await;

    let request = ModifyOrderRequest {
        limit_price: Some(dec!(1.11000)),
        stop_price: None,
        quantity: None,
        stop_loss: None,
        take_profit: None,
        trailing_distance: None,
    };

    let result = adapter.modify_order("100", &request).await.unwrap();
    assert_eq!(result.order.id, "102");
    assert_eq!(result.previous_order_id, Some("100".to_string()));
    assert_eq!(result.order.limit_price, Some(dec!(1.11000)));
}

#[tokio::test]
async fn modify_order_not_found() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/v3/accounts/test-account-123/orders/999",
        404,
        json!({"errorMessage": "Order not found"}),
    )
    .await;

    let request = ModifyOrderRequest {
        limit_price: Some(dec!(1.11000)),
        stop_price: None,
        quantity: None,
        stop_loss: None,
        take_profit: None,
        trailing_distance: None,
    };

    let err = adapter.modify_order("999", &request).await.unwrap_err();
    assert!(matches!(err, GatewayError::OrderNotFound { .. }));
}

#[tokio::test]
async fn cancel_order_success() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "PUT",
        "/v3/accounts/test-account-123/orders/100/cancel",
        200,
        json!({"orderCancelTransaction": {"id": "100", "type": "ORDER_CANCEL"}}),
    )
    .await;

    let result = adapter.cancel_order("100").await.unwrap();
    assert!(result.success);
    assert_eq!(result.order.id, "100");
    assert_eq!(result.order.status, OrderStatus::Cancelled);
}

#[tokio::test]
async fn cancel_order_not_found() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "PUT",
        "/v3/accounts/test-account-123/orders/999/cancel",
        404,
        json!({"errorMessage": "Order not found"}),
    )
    .await;

    let err = adapter.cancel_order("999").await.unwrap_err();
    assert!(matches!(err, GatewayError::OrderNotFound { .. }));
}

#[tokio::test]
async fn cancel_all_orders() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/v3/accounts/test-account-123/orders",
        200,
        json!({
            "orders": [
                oanda_order_json(&json!({"id": "1"})),
                oanda_order_json(&json!({"id": "2"})),
            ]
        }),
    )
    .await;

    mount_json(
        &server,
        "PUT",
        "/v3/accounts/test-account-123/orders/1/cancel",
        200,
        json!({"orderCancelTransaction": {"id": "1", "type": "ORDER_CANCEL"}}),
    )
    .await;
    mount_json(
        &server,
        "PUT",
        "/v3/accounts/test-account-123/orders/2/cancel",
        200,
        json!({"orderCancelTransaction": {"id": "2", "type": "ORDER_CANCEL"}}),
    )
    .await;

    let result = adapter.cancel_all_orders(None).await.unwrap();
    assert_eq!(result.cancelled_count, 2);
}

#[tokio::test]
async fn market_fill_reports_the_trade_it_opened() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.provider_event_tx_handle().write().await = Some(tx);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_market_fill_json(&json!({
            "orderID": "455",
            "tradeOpened": {"tradeID": "6358", "units": "10000"}
        })),
    )
    .await;

    let request = forex_order("EUR_USD", Side::Buy, OrderType::Market, dec!(10000));
    adapter.submit_order(&request).await.unwrap();

    let event = rx.try_recv().expect("fill event published");
    let WsMessage::Order { order, .. } = event.msg else {
        panic!("expected an order event");
    };
    assert_eq!(
        order.position_id.as_deref(),
        Some("6358"),
        "the fill names the trade it opened, so an exit can target that trade"
    );
}

#[tokio::test]
async fn market_fill_reports_the_trade_it_closed() {
    // The exit leg protecting a long sells to close it. The fill names that
    // trade, so a strategy holding several same-side trades can tell which one
    // it just exited.
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.provider_event_tx_handle().write().await = Some(tx);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_market_fill_json(&json!({
            "orderID": "455",
            "units": "-10000",
            "tradesClosed": [{"tradeID": "6358", "units": "-10000"}]
        })),
    )
    .await;

    let request = forex_order("EUR_USD", Side::Sell, OrderType::Market, dec!(10000));
    adapter.submit_order(&request).await.unwrap();

    let event = rx.try_recv().expect("fill event published");
    let WsMessage::Order { order, .. } = event.msg else {
        panic!("expected an order event");
    };
    assert_eq!(
        order.position_id.as_deref(),
        Some("6358"),
        "the fill names the one trade it closed"
    );
}

#[tokio::test]
async fn market_fill_reports_the_trade_it_reduced() {
    // A partial close leaves the trade open, so naming it is what lets a later
    // exit finish the job against that same trade.
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.provider_event_tx_handle().write().await = Some(tx);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_market_fill_json(&json!({
            "orderID": "455",
            "units": "-4000",
            "tradeReduced": {"tradeID": "6358", "units": "-4000"}
        })),
    )
    .await;

    let request = forex_order("EUR_USD", Side::Sell, OrderType::Market, dec!(4000));
    adapter.submit_order(&request).await.unwrap();

    let event = rx.try_recv().expect("fill event published");
    let WsMessage::Order { order, .. } = event.msg else {
        panic!("expected an order event");
    };
    assert_eq!(order.position_id.as_deref(), Some("6358"));
}

#[tokio::test]
async fn market_fill_closing_several_trades_reports_the_side_it_reduced() {
    // One fill spanning several trades acted on the side, not on any single
    // trade — naming one of them would be a lie.
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.provider_event_tx_handle().write().await = Some(tx);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_market_fill_json(&json!({
            "orderID": "455",
            "units": "-20000",
            "tradesClosed": [
                {"tradeID": "6358", "units": "-10000"},
                {"tradeID": "6359", "units": "-10000"}
            ]
        })),
    )
    .await;

    let request = forex_order("EUR_USD", Side::Sell, OrderType::Market, dec!(20000));
    adapter.submit_order(&request).await.unwrap();

    let event = rx.try_recv().expect("fill event published");
    let WsMessage::Order { order, .. } = event.msg else {
        panic!("expected an order event");
    };
    assert_eq!(
        order.position_id.as_deref(),
        Some("EUR_USD_LONG"),
        "a sell that closed several longs belongs to the long position"
    );
}

#[tokio::test]
async fn market_fill_without_trade_refs_reports_the_side_it_traded() {
    // Netting-shape payload: no tradeOpened/tradesClosed to disambiguate, so
    // the fill's own side names the position.
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.provider_event_tx_handle().write().await = Some(tx);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_market_fill_json(&json!({"orderID": "455", "units": "-10000"})),
    )
    .await;

    let request = forex_order("EUR_USD", Side::Sell, OrderType::Market, dec!(10000));
    adapter.submit_order(&request).await.unwrap();

    let event = rx.try_recv().expect("fill event published");
    let WsMessage::Order { order, .. } = event.msg else {
        panic!("expected an order event");
    };
    assert_eq!(order.position_id.as_deref(), Some("EUR_USD_SHORT"));
}

#[tokio::test]
async fn market_fill_without_instrument_falls_back_to_the_requested_symbol() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let (tx, mut rx) = mpsc::unbounded_channel();
    *adapter.provider_event_tx_handle().write().await = Some(tx);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        json!({
            "orderFillTransaction": {
                "id": "456",
                "type": "ORDER_FILL",
                "units": "10000",
                "price": "1.10000",
                "time": "2024-01-15T10:30:00.000000000Z",
                "orderID": "455"
            }
        }),
    )
    .await;

    let request = forex_order("EUR_USD", Side::Buy, OrderType::Market, dec!(10000));
    adapter.submit_order(&request).await.unwrap();

    let event = rx.try_recv().expect("fill event published");
    let WsMessage::Order { order, .. } = event.msg else {
        panic!("expected an order event");
    };
    assert_eq!(order.position_id.as_deref(), Some("EUR_USD_LONG"));
}

#[tokio::test]
async fn reduce_only_order_asks_oanda_to_only_reduce() {
    // Without positionFill, a hedging account treats an exit leg's opposing
    // units as a brand-new trade instead of closing the one it protects.
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_market_fill_json(&json!({"id": "470"})),
    )
    .await;

    let request = OrderRequest {
        reduce_only: true,
        ..forex_order("EUR_USD", Side::Sell, OrderType::Market, dec!(10000))
    };
    adapter.submit_order(&request).await.unwrap();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body: serde_json::Value = requests[0].body_json().unwrap();
    assert_eq!(body["order"]["positionFill"], "REDUCE_ONLY");
}

#[tokio::test]
async fn entry_order_leaves_position_fill_to_oanda() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_market_fill_json(&json!({"id": "471"})),
    )
    .await;

    let request = forex_order("EUR_USD", Side::Buy, OrderType::Market, dec!(10000));
    assert!(!request.reduce_only);
    adapter.submit_order(&request).await.unwrap();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body: serde_json::Value = requests[0].body_json().unwrap();
    assert!(body["order"].get("positionFill").is_none());
}

#[tokio::test]
async fn reduce_only_survives_on_a_resting_limit_order() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/v3/accounts/test-account-123/orders",
        201,
        oanda_pending_order_json(&json!({})),
    )
    .await;

    let request = OrderRequest {
        reduce_only: true,
        limit_price: Some(dec!(1.10000)),
        client_order_id: Some("strat-42-tp".to_string()),
        ..forex_order("EUR_USD", Side::Sell, OrderType::Limit, dec!(10000))
    };
    adapter.submit_order(&request).await.unwrap();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body: serde_json::Value = requests[0].body_json().unwrap();
    let order = &body["order"];
    assert_eq!(order["positionFill"], "REDUCE_ONLY");
    assert_eq!(order["price"], "1.10000");
    assert_eq!(order["clientExtensions"]["id"], "strat-42-tp");
}

/// OANDA's modify is a full replacement, so anything the PUT omits is reset
/// rather than inherited from the order being replaced.
async fn modified_order_body(server: &wiremock::MockServer) -> serde_json::Value {
    let requests = server.received_requests().await.unwrap();
    let put = requests
        .iter()
        .find(|r| r.method == wiremock::http::Method::PUT)
        .expect("a replacement was sent");
    put.body_json().unwrap()
}

async fn mount_modify_exchange(server: &wiremock::MockServer, current: serde_json::Value) {
    mount_json(
        server,
        "GET",
        "/v3/accounts/test-account-123/orders/100",
        200,
        json!({"order": current}),
    )
    .await;
    mount_json(
        server,
        "PUT",
        "/v3/accounts/test-account-123/orders/100",
        201,
        json!({
            "orderCancelTransaction": {"id": "101", "type": "ORDER_CANCEL"},
            "orderCreateTransaction": {"id": "102", "type": "LIMIT_ORDER"}
        }),
    )
    .await;
    mount_json(
        server,
        "GET",
        "/v3/accounts/test-account-123/orders/102",
        200,
        json!({"order": oanda_order_json(&json!({"id": "102"}))}),
    )
    .await;
}

fn move_trigger_to(price: Decimal) -> ModifyOrderRequest {
    ModifyOrderRequest {
        limit_price: Some(price),
        stop_price: None,
        quantity: None,
        stop_loss: None,
        take_profit: None,
        trailing_distance: None,
    }
}

#[tokio::test]
async fn moving_a_resting_exit_leg_keeps_it_reduce_only() {
    // Moving an SL/TP leg's trigger price must not hand its protection back:
    // a replacement without positionFill reverts to DEFAULT, which opens an
    // opposing trade on a hedging account instead of closing the one it guards.
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_modify_exchange(
        &server,
        oanda_order_json(&json!({"id": "100", "positionFill": "REDUCE_ONLY"})),
    )
    .await;

    adapter
        .modify_order("100", &move_trigger_to(dec!(1.11000)))
        .await
        .unwrap();

    let body = modified_order_body(&server).await;
    assert_eq!(body["order"]["positionFill"], "REDUCE_ONLY");
}

#[tokio::test]
async fn moving_a_plain_order_leaves_position_fill_to_oanda() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_modify_exchange(&server, oanda_order_json(&json!({"id": "100"}))).await;

    adapter
        .modify_order("100", &move_trigger_to(dec!(1.11000)))
        .await
        .unwrap();

    let body = modified_order_body(&server).await;
    assert!(body["order"].get("positionFill").is_none());
}

/// An entry order holding every kind of exit OANDA can attach when it fills,
/// with settings the gateway itself never sends.
fn entry_with_exits() -> serde_json::Value {
    oanda_order_json(&json!({
        "id": "100",
        "clientExtensions": {"id": "entry-1", "tag": "strategy-9", "comment": "breakout"},
        "tradeClientExtensions": {"id": "trade-1"},
        "stopLossOnFill": {
            "price": "1.05000",
            "timeInForce": "GTD",
            "gtdTime": "2027-01-29T00:00:00.000000000Z",
            "clientExtensions": {"id": "entry-1-sl"}
        },
        "takeProfitOnFill": {
            "price": "1.20000",
            "timeInForce": "GTC",
            "clientExtensions": {"id": "entry-1-tp"}
        },
        "guaranteedStopLossOnFill": {"price": "1.04000", "timeInForce": "GTC"},
        "trailingStopLossOnFill": {
            "distance": "0.00500",
            "timeInForce": "GTC",
            "clientExtensions": {"id": "entry-1-trail"}
        }
    }))
}

#[tokio::test]
async fn repricing_an_entry_keeps_its_exits() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    let entry = entry_with_exits();
    mount_modify_exchange(&server, entry.clone()).await;

    adapter
        .modify_order("100", &move_trigger_to(dec!(1.11000)))
        .await
        .unwrap();

    let order = &modified_order_body(&server).await["order"];
    assert_eq!(order["price"], "1.11000");
    for field in [
        "stopLossOnFill",
        "takeProfitOnFill",
        "guaranteedStopLossOnFill",
        "trailingStopLossOnFill",
        "tradeClientExtensions",
    ] {
        assert_eq!(order[field], entry[field], "{field}");
    }
    // OANDA hands these on itself, and may refuse the id of an order still live.
    assert!(order.get("clientExtensions").is_none());
}

#[tokio::test]
async fn new_exit_prices_in_a_modify_replace_only_the_prices() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    let entry = entry_with_exits();
    mount_modify_exchange(&server, entry.clone()).await;

    let request = ModifyOrderRequest {
        stop_loss: Some(dec!(1.06)),
        take_profit: Some(dec!(1.25)),
        ..ModifyOrderRequest::default()
    };
    adapter.modify_order("100", &request).await.unwrap();

    let order = &modified_order_body(&server).await["order"];
    let mut stop_loss = entry["stopLossOnFill"].clone();
    stop_loss["price"] = json!("1.06");
    let mut take_profit = entry["takeProfitOnFill"].clone();
    take_profit["price"] = json!("1.25");
    assert_eq!(order["stopLossOnFill"], stop_loss);
    assert_eq!(order["takeProfitOnFill"], take_profit);
    assert_eq!(
        order["trailingStopLossOnFill"],
        entry["trailingStopLossOnFill"]
    );
}

/// An exit first named in a modify is the same exit that a submit would attach.
#[tokio::test]
async fn a_modify_can_add_an_exit_the_entry_did_not_have() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    let entry = oanda_order_json(&json!({"id": "100", "clientExtensions": {"id": "entry-1"}}));
    mount_modify_exchange(&server, entry).await;

    let request = ModifyOrderRequest {
        stop_loss: Some(dec!(1.06)),
        ..ModifyOrderRequest::default()
    };
    adapter.modify_order("100", &request).await.unwrap();

    let order = &modified_order_body(&server).await["order"];
    assert_eq!(
        order["stopLossOnFill"],
        json!({
            "price": "1.06",
            "timeInForce": "GTC",
            "clientExtensions": {"id": "entry-1-sl"}
        })
    );
    assert!(order.get("takeProfitOnFill").is_none());
}

/// An exit attached to an open trade, as OANDA sends it: no instrument or units.
fn attached_exit(order_type: &str) -> serde_json::Value {
    json!({
        "id": "100",
        "type": order_type,
        "createTime": "2026-12-31T08:00:00.000000000Z",
        "state": "PENDING",
        "tradeID": "99",
        "price": "1.05000",
        "timeInForce": "GTD",
        "gtdTime": "2027-01-29T00:00:00.000000000Z",
        "triggerCondition": "MID",
        "triggerMode": "TOP_OF_BOOK",
        "clientExtensions": {"id": "entry-1-sl"}
    })
}

#[tokio::test]
async fn moving_the_stop_loss_of_a_trade_changes_only_its_price() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    mount_modify_exchange(&server, attached_exit("STOP_LOSS")).await;

    let request = ModifyOrderRequest {
        stop_price: Some(dec!(1.06)),
        ..ModifyOrderRequest::default()
    };
    let result = adapter.modify_order("100", &request).await.unwrap();

    assert_eq!(result.order.id, "102");
    assert_eq!(
        modified_order_body(&server).await["order"],
        json!({
            "type": "STOP_LOSS",
            "tradeID": "99",
            "price": "1.06",
            "timeInForce": "GTD",
            "gtdTime": "2027-01-29T00:00:00.000000000Z",
            "triggerCondition": "MID"
        })
    );
}

#[tokio::test]
async fn moving_the_take_profit_of_a_trade_changes_only_its_price() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    mount_modify_exchange(&server, attached_exit("TAKE_PROFIT")).await;

    adapter
        .modify_order("100", &move_trigger_to(dec!(1.25)))
        .await
        .unwrap();

    assert_eq!(
        modified_order_body(&server).await["order"],
        json!({
            "type": "TAKE_PROFIT",
            "tradeID": "99",
            "price": "1.25",
            "timeInForce": "GTD",
            "gtdTime": "2027-01-29T00:00:00.000000000Z",
            "triggerCondition": "MID"
        })
    );
}

/// An exit closes its whole trade, so a new size cannot be honoured, and the wrong
/// price field names no price to move to.
#[tokio::test]
async fn an_attached_exit_refuses_a_change_other_than_its_own_price() {
    let price = Some(dec!(1.06));
    let base = ModifyOrderRequest::default();
    for (order_type, request) in [
        ("STOP_LOSS", base.clone()),
        ("STOP_LOSS", move_trigger_to(dec!(1.06))),
        (
            "TAKE_PROFIT",
            ModifyOrderRequest {
                stop_price: price,
                ..base.clone()
            },
        ),
        (
            "STOP_LOSS",
            ModifyOrderRequest {
                stop_price: price,
                quantity: Some(dec!(1)),
                ..base.clone()
            },
        ),
        (
            "STOP_LOSS",
            ModifyOrderRequest {
                stop_price: price,
                take_profit: price,
                ..base
            },
        ),
    ] {
        let (server, base_url) = start_mock_server().await;
        let adapter = test_adapter(&base_url);
        mount_modify_exchange(&server, attached_exit(order_type)).await;

        let err = adapter.modify_order("100", &request).await.unwrap_err();

        assert!(
            matches!(err, GatewayError::InvalidRequest { .. }),
            "{order_type} {request:?} got: {err:?}"
        );
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() != "PUT"));
    }
}

/// The caller must not think that a new trailing distance was applied.
#[tokio::test]
async fn a_modify_with_a_trailing_distance_is_refused_before_anything_is_sent() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    mount_modify_exchange(&server, oanda_order_json(&json!({"id": "100"}))).await;

    let request = ModifyOrderRequest {
        limit_price: Some(dec!(1.11)),
        trailing_distance: Some(dec!(0.005)),
        ..ModifyOrderRequest::default()
    };
    let err = adapter.modify_order("100", &request).await.unwrap_err();

    assert!(
        matches!(&err, GatewayError::InvalidRequest { field: Some(field), .. } if field == "trailing_distance"),
        "got: {err:?}"
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// The replacement would drop the guarantee.
#[tokio::test]
async fn a_guaranteed_stop_cannot_be_modified() {
    // OANDA's older form of the same order.
    let mut flagged = attached_exit("STOP_LOSS");
    flagged["guaranteed"] = json!(true);
    for stop in [attached_exit("GUARANTEED_STOP_LOSS"), flagged] {
        let (server, base_url) = start_mock_server().await;
        let adapter = test_adapter(&base_url);
        mount_modify_exchange(&server, stop.clone()).await;

        let request = ModifyOrderRequest {
            stop_price: Some(dec!(1.06)),
            ..ModifyOrderRequest::default()
        };
        let result = adapter.modify_order("100", &request).await;

        assert!(
            matches!(result, Err(GatewayError::UnsupportedOperation { .. })),
            "{stop} got: {result:?}"
        );
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() != "PUT"));
    }
}

/// Mount a modify that OANDA accepts, after which it does not answer for the new order.
async fn mount_modify_without_read_back(
    server: &wiremock::MockServer,
    current: serde_json::Value,
    response: serde_json::Value,
) {
    let original = "/v3/accounts/test-account-123/orders/100";
    mount_json(server, "GET", original, 200, json!({"order": current})).await;
    mount_json(server, "PUT", original, 201, response).await;
    mount_json(
        server,
        "GET",
        "/v3/accounts/test-account-123/orders/102",
        503,
        json!({"errorMessage": "Unavailable"}),
    )
    .await;
}

/// An error would hide the id of an order that is live.
#[tokio::test]
async fn a_modify_succeeds_when_only_reading_the_new_order_back_fails() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    let entry = oanda_order_json(&json!({"id": "100", "clientExtensions": {"id": "entry-1"}}));
    mount_modify_without_read_back(
        &server,
        entry,
        json!({"orderCreateTransaction": {
            "id": "102",
            "type": "LIMIT_ORDER",
            "time": "2026-12-31T09:00:00.000000000Z"
        }}),
    )
    .await;

    let request = ModifyOrderRequest {
        limit_price: Some(dec!(1.11)),
        quantity: Some(dec!(5000)),
        ..ModifyOrderRequest::default()
    };
    let result = adapter.modify_order("100", &request).await.unwrap();

    assert_eq!(result.previous_order_id.as_deref(), Some("100"));
    let order = result.order;
    assert_eq!(order.id, "102");
    assert_eq!(order.status, OrderStatus::Open);
    assert_eq!(order.client_order_id.as_deref(), Some("entry-1"));
    assert_eq!(order.symbol, "EUR_USD");
    assert_eq!(order.quantity, dec!(5000));
    assert_eq!(order.limit_price, Some(dec!(1.11)));
    assert_eq!(order.created_at.to_rfc3339(), "2026-12-31T09:00:00+00:00");
}

/// A stop moved past the current price has already closed the trade.
#[tokio::test]
async fn a_moved_stop_that_filled_at_once_is_filled_even_if_it_cannot_be_read_back() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    mount_modify_without_read_back(
        &server,
        attached_exit("STOP_LOSS"),
        json!({
            "orderCreateTransaction": {"id": "102", "type": "STOP_LOSS_ORDER"},
            "orderFillTransaction": {
                "id": "103",
                "type": "ORDER_FILL",
                "orderID": "102",
                "instrument": "EUR_USD",
                "units": "-1",
                "price": "1.05748",
                "tradesClosed": [{"tradeID": "99"}]
            }
        }),
    )
    .await;

    let request = ModifyOrderRequest {
        stop_price: Some(dec!(1.06)),
        ..ModifyOrderRequest::default()
    };
    let order = adapter.modify_order("100", &request).await.unwrap().order;

    assert_eq!(order.id, "102");
    assert_eq!(order.status, OrderStatus::Filled);
    assert_eq!(order.side, Side::Sell);
    assert_eq!(order.filled_quantity, dec!(1));
    assert_eq!(order.average_fill_price, Some(dec!(1.05748)));
}

#[tokio::test]
async fn a_replacement_cancelled_at_once_is_not_reported_as_live() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    mount_modify_without_read_back(
        &server,
        oanda_order_json(&json!({"id": "100"})),
        json!({
            "orderCreateTransaction": {"id": "102", "type": "LIMIT_ORDER"},
            "replacingOrderCancelTransaction": {"id": "103", "type": "ORDER_CANCEL"}
        }),
    )
    .await;

    let order = adapter
        .modify_order("100", &move_trigger_to(dec!(1.11)))
        .await
        .unwrap()
        .order;

    assert_eq!(order.id, "102");
    assert_eq!(order.status, OrderStatus::Cancelled);
}

/// OANDA refuses a stop-loss that has both a price and a distance.
#[tokio::test]
async fn a_new_stop_loss_price_replaces_a_distance() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    let entry = oanda_order_json(&json!({
        "id": "100",
        "stopLossOnFill": {"distance": "0.00500", "timeInForce": "GTC"}
    }));
    mount_modify_exchange(&server, entry).await;

    let request = ModifyOrderRequest {
        stop_loss: Some(dec!(1.06)),
        ..ModifyOrderRequest::default()
    };
    adapter.modify_order("100", &request).await.unwrap();

    let order = &modified_order_body(&server).await["order"];
    assert_eq!(
        order["stopLossOnFill"],
        json!({"price": "1.06", "timeInForce": "GTC"})
    );
}

/// A second stop beside a guaranteed one would leave that at its old price, and
/// some OANDA accounts refuse the pair.
#[tokio::test]
async fn a_new_stop_loss_moves_a_guaranteed_stop_instead_of_adding_another() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    let entry = oanda_order_json(&json!({
        "id": "100",
        "guaranteedStopLossOnFill": {"distance": "0.00500", "timeInForce": "GTC"}
    }));
    mount_modify_exchange(&server, entry).await;

    let request = ModifyOrderRequest {
        stop_loss: Some(dec!(1.06)),
        ..ModifyOrderRequest::default()
    };
    adapter.modify_order("100", &request).await.unwrap();

    let order = &modified_order_body(&server).await["order"];
    assert_eq!(
        order["guaranteedStopLossOnFill"],
        json!({"price": "1.06", "timeInForce": "GTC"})
    );
    assert!(order.get("stopLossOnFill").is_none());
}
