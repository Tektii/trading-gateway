//! What the gateway asks OANDA for so that it can apply the list filters itself.

mod helpers;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use helpers::{oanda_order_json, oanda_trade_json, oanda_trade_json_with_id, test_adapter};
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::models::{OrderQueryParams, OrderType, Side};
use tektii_gateway_test_support::harness::{TestGateway, spawn_test_gateway_with_adapter};
use tektii_gateway_test_support::wiremock_helpers::{mount_json, start_mock_server};
use wiremock::matchers::{path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ORDERS: &str = "/v3/accounts/test-account-123/orders";
const TRADES: &str = "/v3/accounts/test-account-123/trades";

async fn get(gateway: &TestGateway, path: &str) -> (u16, Value) {
    let url = format!("{}{path}", gateway.base_url());
    let response = reqwest::get(url).await.unwrap();
    (response.status().as_u16(), response.json().await.unwrap())
}

async fn ids(gateway: &TestGateway, path: &str) -> Vec<String> {
    let (status, body) = get(gateway, path).await;
    assert_eq!(status, 200, "{path}: {body}");
    let listed = body.as_array().unwrap().iter();
    let id = |item: &Value| item["id"].as_str().unwrap().to_string();
    listed.map(id).collect()
}

async fn last_query(server: &MockServer) -> HashMap<String, String> {
    let requests = server.received_requests().await.unwrap();
    let query = requests.last().unwrap().url.query_pairs();
    query.into_owned().collect()
}

#[tokio::test]
async fn orders_are_filtered_after_asking_for_the_largest_page() {
    let (server, base_url) = start_mock_server().await;
    let orders = json!({"orders": [
        oanda_order_json(&json!({"id": "2"})),
        oanda_order_json(&json!({
            "id": "1",
            "units": "-10000",
            "state": "FILLED",
            "clientExtensions": {"id": "mine"},
            "createTime": "2024-01-14T10:30:00.000000000Z",
        })),
    ]});
    mount_json(&server, "GET", ORDERS, 200, orders).await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    for route in ["/orders", "/orders/history"] {
        for query in [
            "side=SELL&limit=1",
            "status=FILLED",
            "client_order_id=mine",
            "until=2024-01-15T00:00:00Z",
        ] {
            let path = format!("{route}?{query}");
            assert_eq!(ids(&gateway, &path).await, ["1"], "{path}");
            assert_eq!(last_query(&server).await["count"], "500", "{path}");
        }
    }
}

/// A retrying strategy looks up its order by its own ID, and must not conclude
/// from a fill that the order was never placed. Open orders are asked for on their
/// own, or enough newer ones that ended would push an open one off the page.
#[tokio::test]
async fn oanda_is_asked_for_every_state_the_filters_can_match() {
    let (server, base_url) = start_mock_server().await;
    for (state, order) in [
        (
            "PENDING",
            json!({"id": "1", "clientExtensions": {"id": "mine"}}),
        ),
        (
            "ALL",
            json!({"id": "2", "clientExtensions": {"id": "mine"}, "state": "FILLED"}),
        ),
    ] {
        let orders = json!({"orders": [oanda_order_json(&order)]});
        Mock::given(path(ORDERS))
            .and(query_param("state", state))
            .respond_with(ResponseTemplate::new(200).set_body_json(orders))
            .mount(&server)
            .await;
    }
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    for (query, expected) in [
        ("side=BUY", &["1"][..]),
        ("status=OPEN", &["1"]),
        ("status=FILLED", &["2"]),
        ("status=OPEN,FILLED", &["1", "2"]),
        ("client_order_id=mine", &["1", "2"]),
    ] {
        let path = format!("/orders?{query}");
        assert_eq!(ids(&gateway, &path).await, expected, "{query}");
    }
}

/// Three orders the gateway can read, then two it cannot: one of a type it does not
/// know, and one without the fields every order has.
fn readable_and_unreadable_orders() -> Value {
    let mut guaranteed_stop =
        oanda_order_json(&json!({"id": "2", "type": "GUARANTEED_STOP_LOSS", "tradeID": "7"}));
    let fields = guaranteed_stop.as_object_mut().unwrap();
    fields.remove("instrument");
    fields.remove("units");
    let stop_by_distance = json!({"distance": "0.00500", "timeInForce": "GTC"});
    json!({"orders": [
        oanda_order_json(&json!({"id": "1", "clientExtensions": {"id": "mine"}})),
        guaranteed_stop,
        oanda_order_json(&json!({"id": "3", "stopLossOnFill": stop_by_distance})),
        oanda_order_json(&json!({"id": "4", "type": "FIXED_PRICE"})),
        {"id": "5"},
    ]})
}

#[tokio::test]
async fn an_order_that_cannot_be_read_does_not_fail_the_list() {
    let (server, base_url) = start_mock_server().await;
    let orders = readable_and_unreadable_orders();
    mount_json(&server, "GET", ORDERS, 200, orders).await;
    let trades = json!({"trades": [oanda_trade_json_with_id("7", "EUR_USD", "-100")]});
    mount_json(&server, "GET", TRADES, 200, trades).await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    for (query, expected) in [
        ("/orders", &["1", "2", "3"][..]),
        ("/orders?side=BUY", &["1", "2", "3"]),
        ("/orders?client_order_id=mine", &["1"]),
        ("/orders/history", &["1", "2", "3"]),
        ("/orders/history?limit=1", &["1"]),
    ] {
        assert_eq!(ids(&gateway, query).await, expected, "{query}");
    }
}

/// A strategy that looks up its own order takes an empty list to mean that the order
/// was never placed, and may place it again.
#[tokio::test]
async fn looking_up_an_order_that_cannot_be_read_by_its_client_id_fails() {
    let (server, base_url) = start_mock_server().await;
    let orders = json!({"orders": [
        oanda_order_json(&json!({"id": "1", "clientExtensions": {"id": "mine"}})),
        oanda_order_json(&json!({
            "id": "4", "type": "FIXED_PRICE", "clientExtensions": {"id": "unreadable"}
        })),
    ]});
    mount_json(&server, "GET", ORDERS, 200, orders).await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    for route in ["/orders", "/orders/history"] {
        let path = format!("{route}?client_order_id=unreadable");
        let (status, body) = get(&gateway, &path).await;
        assert_eq!(status, 502, "{path}: {body}");
        assert!(body.to_string().contains("FIXED_PRICE"), "{path}: {body}");

        assert_eq!(ids(&gateway, route).await, ["1"], "{route}");
    }
}

/// The gateway asks for its own lists with a limit of its choosing, or none.
#[tokio::test]
async fn an_order_that_cannot_be_read_is_skipped_whatever_the_limit() {
    let (server, base_url) = start_mock_server().await;
    let orders = readable_and_unreadable_orders();
    mount_json(&server, "GET", ORDERS, 200, orders).await;
    let adapter = test_adapter(&base_url);

    for limit in [None, Some(500)] {
        let params = OrderQueryParams {
            limit,
            ..OrderQueryParams::default()
        };
        let open = adapter.get_orders(&params).await.unwrap();
        let history = adapter.get_order_history(&params).await.unwrap();
        for orders in [open, history] {
            let ids: Vec<&str> = orders.iter().map(|order| order.id.as_str()).collect();
            assert_eq!(ids, ["1", "2", "3"], "{limit:?}");
            assert_eq!(orders[1].order_type, OrderType::Stop);
            assert_eq!(orders[1].stop_price, Some(dec!(1.1)));
            assert_eq!(orders[2].stop_loss, None);
        }
    }
}

/// Leaving out an order that is still live would read as "all cancelled".
#[tokio::test]
async fn cancel_all_reports_an_order_that_cannot_be_read_as_failed() {
    let (server, base_url) = start_mock_server().await;
    let orders = readable_and_unreadable_orders();
    mount_json(&server, "GET", ORDERS, 200, orders).await;
    for (id, status) in [("1", 200), ("2", 200), ("3", 503)] {
        let url = format!("{ORDERS}/{id}/cancel");
        mount_json(&server, "PUT", &url, status, json!({})).await;
    }

    let result = test_adapter(&base_url)
        .cancel_all_orders(Some("EUR_USD"))
        .await
        .unwrap();

    assert_eq!(result.cancelled_count, 2);
    assert_eq!(result.failed_count, 3);
    let failed = result.failed_order_ids.unwrap();
    assert_eq!(failed, ["3", "4", "5"]);
    let requests = server.received_requests().await.unwrap();
    let query: HashMap<_, _> = requests[0].url.query_pairs().into_owned().collect();
    assert_eq!(query["state"], "PENDING");
    assert_eq!(query["instrument"], "EUR_USD");
}

/// An exit as OANDA sends it: it names the trade it closes, not what that holds.
fn attached_exit(id: &str, trade: &str) -> Value {
    let mut exit = oanda_order_json(&json!({"id": id, "type": "STOP_LOSS", "tradeID": trade}));
    let fields = exit.as_object_mut().unwrap();
    fields.remove("instrument");
    fields.remove("units");
    exit
}

/// A strategy that looks for its stop must find it, or it may place a second one.
#[tokio::test]
async fn attached_exits_are_listed_with_what_they_close() {
    let (server, base_url) = start_mock_server().await;
    let stops = [("9", "7"), ("8", "6"), ("5", "7")].map(|(id, trade)| attached_exit(id, trade));
    mount_json(&server, "GET", ORDERS, 200, json!({"orders": stops})).await;
    // A partly closed trade protects what is left. A closed one has nothing left.
    let mut long = oanda_trade_json_with_id("7", "EUR_USD", "60");
    long["initialUnits"] = json!("100");
    let mut closed_short = oanda_trade_json_with_id("6", "GBP_USD", "0");
    closed_short["initialUnits"] = json!("-50");
    Mock::given(path(TRADES))
        .and(query_param("ids", "7,6"))
        .and(query_param("state", "ALL"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"trades": [long, closed_short]})),
        )
        .mount(&server)
        .await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    for route in ["/orders", "/orders/history"] {
        let (status, body) = get(&gateway, route).await;
        assert_eq!(status, 200, "{route}: {body}");
        for (order, (id, symbol, side, quantity)) in body.as_array().unwrap().iter().zip([
            ("9", "EUR_USD", "SELL", "60"),
            ("8", "GBP_USD", "BUY", "50"),
            ("5", "EUR_USD", "SELL", "60"),
        ]) {
            assert_eq!(order["id"], id, "{route}");
            assert_eq!(order["symbol"], symbol, "{route}: {order}");
            assert_eq!(order["side"], side, "{route}: {order}");
            assert_eq!(order["quantity"], quantity, "{route}: {order}");
            assert_eq!(order["remaining_quantity"], quantity, "{route}: {order}");
        }
    }
}

#[tokio::test]
async fn a_filled_exit_is_listed_with_nothing_remaining() {
    let (server, base_url) = start_mock_server().await;
    let mut exit = attached_exit("9", "7");
    exit["state"] = json!("FILLED");
    mount_json(&server, "GET", ORDERS, 200, json!({"orders": [exit]})).await;
    let mut closed = oanda_trade_json_with_id("7", "EUR_USD", "0");
    closed["initialUnits"] = json!("100");
    mount_json(&server, "GET", TRADES, 200, json!({"trades": [closed]})).await;

    let orders = test_adapter(&base_url)
        .get_order_history(&OrderQueryParams::default())
        .await
        .unwrap();

    assert_eq!(orders[0].quantity, dec!(100));
    assert_eq!(orders[0].remaining_quantity, dec!(0));
}

/// A reconnect and the clean-up of limit closes read this list, and repeated failures
/// must not open the circuit breaker, which stops all trading.
#[tokio::test]
async fn orders_are_listed_even_if_the_trade_of_an_exit_cannot_be_read() {
    let long = oanda_trade_json_with_id("7", "EUR_USD", "100");
    for (status, trades, symbol_of_9) in [
        (503, json!({"errorMessage": "Unavailable"}), ""),
        (200, json!({"trades": [long]}), "EUR_USD"),
    ] {
        let (server, base_url) = start_mock_server().await;
        let orders = json!({"orders": [
            attached_exit("8", "6"),
            attached_exit("9", "7"),
            oanda_order_json(&json!({"id": "1"})),
        ]});
        mount_json(&server, "GET", ORDERS, 200, orders).await;
        mount_json(&server, "GET", TRADES, status, trades).await;
        let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

        for _ in 0..5 {
            assert_eq!(get(&gateway, "/orders").await.0, 200);
        }
        let (status, body) = get(&gateway, "/orders").await;
        assert_eq!(status, 200, "{body}");
        let listed = body.as_array().unwrap().iter();
        let symbols: Vec<_> = listed.map(|o| (&o["id"], &o["symbol"])).collect();
        let expected = [("8", ""), ("9", symbol_of_9), ("1", "EUR_USD")]
            .map(|(id, symbol)| (json!(id), json!(symbol)));
        assert_eq!(
            symbols,
            expected.each_ref().map(|(id, symbol)| (id, symbol))
        );
    }
}

#[tokio::test]
async fn an_attached_exit_read_by_id_says_what_it_closes() {
    let (server, base_url) = start_mock_server().await;
    let order = json!({"order": attached_exit("9", "7")});
    mount_json(&server, "GET", &format!("{ORDERS}/9"), 200, order).await;
    let adapter = test_adapter(&base_url);

    // Nothing answers for the trade yet.
    for _ in 0..5 {
        let order = adapter.get_order("9").await.unwrap();
        assert_eq!(order.symbol, "");
    }

    let trades = json!({"trades": [oanda_trade_json_with_id("7", "EUR_USD", "-100")]});
    mount_json(&server, "GET", TRADES, 200, trades).await;
    let order = adapter.get_order("9").await.unwrap();
    assert_eq!(order.symbol, "EUR_USD");
    assert_eq!(order.side, Side::Buy);
    assert_eq!(order.quantity, dec!(100));
    assert_eq!(order.remaining_quantity, dec!(100));
    assert_eq!(order.filled_quantity, dec!(0));
}

/// A reconnect gives each order 5 seconds, then reports it as unknown.
#[tokio::test]
async fn an_attached_exit_is_read_in_time_when_its_trade_is_not() {
    let (server, base_url) = start_mock_server().await;
    let order = json!({"order": attached_exit("9", "7")});
    mount_json(&server, "GET", &format!("{ORDERS}/9"), 200, order).await;
    Mock::given(path(TRADES))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(20)))
        .mount(&server)
        .await;
    let adapter = test_adapter(&base_url);

    let read = tokio::time::timeout(Duration::from_secs(4), adapter.get_order("9")).await;

    assert_eq!(read.expect("timed out").unwrap().id, "9");
}

/// The trade was larger when it opened than what was left for the exit to close.
#[tokio::test]
async fn a_filled_exit_read_by_id_keeps_the_size_of_its_fill() {
    let (server, base_url) = start_mock_server().await;
    let mut exit = attached_exit("9", "7");
    exit["state"] = json!("FILLED");
    exit["fillingTransactionID"] = json!("10");
    mount_json(
        &server,
        "GET",
        &format!("{ORDERS}/9"),
        200,
        json!({"order": exit}),
    )
    .await;
    let fill = json!({"transaction": {
        "id": "10", "type": "ORDER_FILL", "orderID": "9",
        "instrument": "EUR_USD", "units": "-60", "price": "1.1",
        "tradesClosed": [{"tradeID": "7"}],
    }});
    let transaction = "/v3/accounts/test-account-123/transactions/10";
    mount_json(&server, "GET", transaction, 200, fill).await;
    let mut closed = oanda_trade_json_with_id("7", "EUR_USD", "0");
    closed["initialUnits"] = json!("100");
    mount_json(&server, "GET", TRADES, 200, json!({"trades": [closed]})).await;

    let order = test_adapter(&base_url).get_order("9").await.unwrap();

    assert_eq!(order.quantity, dec!(60));
    assert_eq!(order.filled_quantity, dec!(60));
    assert_eq!(order.remaining_quantity, dec!(0));
}

/// An exit attached to a trade names the trade and not its own side.
#[tokio::test]
async fn attached_exits_are_filtered_by_the_side_that_closes_their_trade() {
    let (server, base_url) = start_mock_server().await;
    let orders = json!({"orders": [attached_exit("9", "7"), attached_exit("8", "6")]});
    mount_json(&server, "GET", ORDERS, 200, orders).await;
    // A closed trade has no units left, only those it began with.
    let mut long = oanda_trade_json_with_id("7", "EUR_USD", "0");
    long["initialUnits"] = json!("100");
    let short = oanda_trade_json_with_id("6", "EUR_USD", "-100");
    Mock::given(path(TRADES))
        .and(query_param("ids", "7,6"))
        .and(query_param("state", "ALL"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"trades": [long, short]})))
        .mount(&server)
        .await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    for route in ["/orders", "/orders/history"] {
        for (side, expected) in [("SELL", "9"), ("BUY", "8")] {
            let path = format!("{route}?side={side}");
            assert_eq!(ids(&gateway, &path).await, [expected], "{path}");
        }
    }
}

#[tokio::test]
async fn a_side_filter_fails_when_the_side_of_an_exit_cannot_be_known() {
    let (server, base_url) = start_mock_server().await;
    let mut exit = oanda_order_json(&json!({"type": "STOP_LOSS", "tradeID": "7"}));
    exit.as_object_mut().unwrap().remove("units");
    mount_json(&server, "GET", ORDERS, 200, json!({"orders": [exit]})).await;
    mount_json(&server, "GET", TRADES, 200, json!({"trades": []})).await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    let (status, body) = get(&gateway, "/orders?side=BUY").await;
    assert_eq!(status, 502, "{body}");
}

/// Oanda filters by instrument itself, and names none on a trade's own exits.
#[tokio::test]
async fn a_symbol_filter_keeps_the_exits_attached_to_a_trade() {
    let (server, base_url) = start_mock_server().await;
    let mut stop = oanda_order_json(&json!({"id": "9", "type": "STOP_LOSS"}));
    let fields = stop.as_object_mut().unwrap();
    fields.remove("instrument");
    fields.remove("units");
    mount_json(&server, "GET", ORDERS, 200, json!({"orders": [stop]})).await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    assert_eq!(ids(&gateway, "/orders?symbol=EUR_USD").await, ["9"]);
}

#[tokio::test]
async fn trades_are_filtered_by_time_after_asking_for_the_largest_page() {
    let (server, base_url) = start_mock_server().await;
    let trades = json!({"trades": [oanda_trade_json("EUR_USD", "10000")]});
    mount_json(&server, "GET", TRADES, 200, trades).await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    let since = "/trades?symbol=EUR_USD&since=2024-01-16T00:00:00Z";
    assert!(ids(&gateway, since).await.is_empty());
    let sent = last_query(&server).await;
    assert_eq!(sent["count"], "500");
    assert_eq!(sent["instrument"], "EUR_USD");
}

/// Oanda reports neither, so an empty list would wrongly mean "none matched".
#[tokio::test]
async fn filters_on_what_oanda_does_not_report_are_refused() {
    let (_server, base_url) = start_mock_server().await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    for (path, field) in [
        ("/orders?oco_group_id=pair", "oco_group_id"),
        ("/orders/history?oco_group_id=pair", "oco_group_id"),
        ("/trades?order_id=1", "order_id"),
    ] {
        let (status, body) = get(&gateway, path).await;
        assert_eq!(status, 400, "{path}: {body}");
        assert!(body.to_string().contains(field), "{path}: {body}");
    }
}
