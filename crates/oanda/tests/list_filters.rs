//! What the gateway asks OANDA for so that it can apply the list filters itself.

mod helpers;

use std::collections::HashMap;
use std::sync::Arc;

use helpers::{oanda_order_json, oanda_trade_json, oanda_trade_json_with_id, test_adapter};
use serde_json::{Value, json};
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

/// The page asked for is larger than the caller's limit, so it can hold orders of
/// a type the gateway does not know that the caller never asked about.
#[tokio::test]
async fn an_order_of_an_unknown_type_does_not_fail_the_list() {
    let (server, base_url) = start_mock_server().await;
    let orders = json!({"orders": [
        oanda_order_json(&json!({"id": "1", "clientExtensions": {"id": "mine"}})),
        oanda_order_json(&json!({"id": "2", "type": "FIXED_PRICE"})),
    ]});
    mount_json(&server, "GET", ORDERS, 200, orders).await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(test_adapter(&base_url))).await;

    for query in ["/orders?client_order_id=mine", "/orders/history?limit=1"] {
        assert_eq!(ids(&gateway, query).await, ["1"], "{query}");
    }
}

/// An exit attached to a trade names the trade and not its own side.
#[tokio::test]
async fn attached_exits_are_filtered_by_the_side_that_closes_their_trade() {
    let (server, base_url) = start_mock_server().await;
    let exit = |id: &str, trade: &str| {
        let mut exit = oanda_order_json(&json!({"id": id, "type": "STOP_LOSS", "tradeID": trade}));
        let fields = exit.as_object_mut().unwrap();
        fields.remove("instrument");
        fields.remove("units");
        exit
    };
    let orders = json!({"orders": [exit("9", "7"), exit("8", "6")]});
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
