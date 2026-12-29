//! Every documented filter of the order and trade lists works on every route,
//! whatever the provider does with it.

use chrono::{DateTime, Utc};
use rust_decimal_macros::dec;
use serde_json::Value;
use tektii_gateway_core::models::{Order, OrderStatus, Side, Trade, TradingPlatform};
use tektii_gateway_test_support::harness::{TestGateway, spawn_test_gateway};
use tektii_gateway_test_support::mock_adapter::MockTradingAdapter;
use tektii_gateway_test_support::models::{test_order, test_trade};

fn at(time: &str) -> DateTime<Utc> {
    time.parse().unwrap()
}

async fn list(gateway: &TestGateway, path: &str) -> Vec<Value> {
    let url = format!("{}{path}", gateway.base_url());
    let response = reqwest::get(url).await.unwrap();
    assert_eq!(response.status(), 200, "{path}");
    response.json().await.unwrap()
}

async fn ids(gateway: &TestGateway, path: &str) -> Vec<String> {
    let id = |item: Value| item["id"].as_str().unwrap().to_string();
    list(gateway, path).await.into_iter().map(id).collect()
}

#[tokio::test]
async fn every_order_filter_works_on_both_order_routes() {
    let old = Order {
        id: "old".into(),
        created_at: at("2024-01-01T00:00:00Z"),
        ..test_order()
    };
    let wanted = Order {
        id: "wanted".into(),
        symbol: "ETHUSD".into(),
        side: Side::Sell,
        status: OrderStatus::Filled,
        client_order_id: Some("mine".into()),
        oco_group_id: Some("pair".into()),
        created_at: at("2024-01-02T00:00:00Z"),
        ..test_order()
    };
    let new = Order {
        id: "new".into(),
        client_order_id: Some("other".into()),
        oco_group_id: Some("another".into()),
        created_at: at("2024-01-03T00:00:00Z"),
        ..test_order()
    };
    let adapter = MockTradingAdapter::new(TradingPlatform::Tektii)
        .with_order(old)
        .with_order(wanted)
        .with_order(new);
    let gateway = spawn_test_gateway(adapter).await;

    for route in ["/orders", "/orders/history"] {
        for (query, expected) in [
            ("", &["new", "wanted", "old"][..]),
            ("symbol=ETHUSD", &["wanted"]),
            ("status=FILLED", &["wanted"]),
            ("side=SELL", &["wanted"]),
            ("side=BUY", &["new", "old"]),
            ("side=BUY&limit=1", &["new"]),
            ("client_order_id=mine", &["wanted"]),
            ("client_order_id=never-sent", &[]),
            ("oco_group_id=pair", &["wanted"]),
            ("since=2024-01-02T00:00:00Z", &["new", "wanted"]),
            ("until=2024-01-02T00:00:00Z", &["old"]),
            ("limit=2", &["new", "wanted"]),
        ] {
            let path = format!("{route}?{query}");
            assert_eq!(ids(&gateway, &path).await, expected, "{path}");
        }
    }
}

#[tokio::test]
async fn every_trade_filter_works() {
    let trade = |id: &str, order_id: &str, timestamp| Trade {
        id: id.into(),
        order_id: order_id.into(),
        timestamp: at(timestamp),
        ..test_trade()
    };
    let other_symbol = Trade {
        symbol: "ETHUSD".into(),
        ..trade("wanted", "mine", "2024-01-02T00:00:00Z")
    };
    let adapter = MockTradingAdapter::new(TradingPlatform::Tektii)
        .with_trade(trade("old", "other", "2024-01-01T00:00:00Z"))
        .with_trade(other_symbol)
        .with_trade(trade("new", "other", "2024-01-03T00:00:00Z"));
    let gateway = spawn_test_gateway(adapter).await;

    for (query, expected) in [
        ("", &["new", "wanted", "old"][..]),
        ("symbol=ETHUSD", &["wanted"]),
        ("order_id=mine", &["wanted"]),
        ("order_id=other&limit=1", &["new"]),
        ("since=2024-01-02T00:00:00Z", &["new", "wanted"]),
        ("until=2024-01-02T00:00:00Z", &["old"]),
        ("limit=2", &["new", "wanted"]),
    ] {
        let path = format!("/trades?{query}");
        assert_eq!(ids(&gateway, &path).await, expected, "{path}");
    }
}

/// Trades of one bar share a time. The engine lists them in no fixed order, and
/// gives each run new random ids.
#[tokio::test]
async fn trades_of_the_same_moment_come_in_the_same_order_on_every_run() {
    let trades = [
        ("AAPL", Side::Buy, dec!(1), dec!(10)),
        ("AAPL", Side::Buy, dec!(1), dec!(20)),
        ("AAPL", Side::Sell, dec!(1), dec!(10)),
        ("MSFT", Side::Buy, dec!(1), dec!(10)),
    ];
    let mut listings = Vec::new();
    for arrival in [[0, 1, 2, 3], [2, 0, 3, 1]] {
        let mut adapter = MockTradingAdapter::new(TradingPlatform::Tektii);
        for (id, index) in arrival.into_iter().enumerate() {
            let (symbol, side, price, quantity) = trades[index];
            adapter = adapter.with_trade(Trade {
                id: id.to_string(),
                order_id: id.to_string(),
                symbol: symbol.into(),
                side,
                price,
                quantity,
                timestamp: at("2024-01-01T00:00:00Z"),
                ..test_trade()
            });
        }
        let gateway = spawn_test_gateway(adapter).await;
        let listed = list(&gateway, "/trades").await;
        let contents = listed.into_iter().map(|trade| {
            ["symbol", "side", "price", "quantity"].map(|field| trade[field].to_string())
        });
        listings.push(contents.collect::<Vec<_>>());
    }
    assert_eq!(listings[0], listings[1]);
}
