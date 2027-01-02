mod helpers;

use helpers::{
    close_request, saxo_order_response_json, saxo_position_json, sent_order, test_adapter,
};
use rust_decimal_macros::dec;
use serde_json::json;
use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::error::GatewayError;
use tektii_gateway_core::models::{OrderStatus, PositionSide};
use tektii_gateway_test_support::wiremock_helpers::{mount_json, start_mock_server};

#[tokio::test]
async fn get_positions_all() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    mount_json(
        &server,
        "GET",
        "/port/v1/netpositions/me",
        200,
        json!({
            "Data": [
                saxo_position_json(&json!({"NetPositionId": "POS-1"})),
                saxo_position_json(&json!({
                    "NetPositionId": "POS-2",
                    "NetPositionBase": {
                        "Uic": 101,
                        "AssetType": "CfdOnIndex",
                        "Amount": 10.0
                    }
                }))
            ]
        }),
    )
    .await;

    let positions = adapter.get_positions(None).await.unwrap();
    assert_eq!(positions.len(), 2);
    assert_eq!(positions[0].symbol, "EURUSD:FxSpot");
    assert_eq!(positions[1].symbol, "US500:CfdOnIndex");
}

#[tokio::test]
async fn get_positions_long() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    mount_json(
        &server,
        "GET",
        "/port/v1/netpositions/me",
        200,
        json!({ "Data": [saxo_position_json(&json!({}))] }),
    )
    .await;

    let positions = adapter.get_positions(None).await.unwrap();
    assert_eq!(positions[0].side, PositionSide::Long);
    assert_eq!(positions[0].quantity, dec!(100000));
    assert_eq!(positions[0].average_entry_price, Some(dec!(1.1)));
    assert_eq!(positions[0].current_price, Some(dec!(1.105)));
    assert_eq!(positions[0].unrealized_pnl, Some(dec!(470.53)));
}

#[tokio::test]
async fn get_positions_short() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    mount_json(
        &server,
        "GET",
        "/port/v1/netpositions/me",
        200,
        json!({
            "Data": [saxo_position_json(&json!({
                "NetPositionBase": {
                    "Uic": 21,
                    "AssetType": "FxSpot",
                    "Amount": -50000.0
                },
                "NetPositionView": {
                    "AverageOpenPrice": 1.1,
                    "CurrentPrice": 1.104,
                    "CurrentPriceType": "Ask",
                    "ProfitLossOnTrade": -200.0,
                    "ProfitLossOnTradeInBaseCurrency": -188.21
                }
            }))]
        }),
    )
    .await;

    let positions = adapter.get_positions(None).await.unwrap();
    assert_eq!(positions[0].side, PositionSide::Short);
    assert_eq!(positions[0].quantity, dec!(50000));
    assert_eq!(positions[0].average_entry_price, Some(dec!(1.1)));
    assert_eq!(positions[0].current_price, Some(dec!(1.104)));
    assert_eq!(positions[0].unrealized_pnl, Some(dec!(-188.21)));
}

#[tokio::test]
async fn position_without_a_price_shows_null() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    // What Saxo sends when the account may not see the instrument's price.
    let mut unpriced = saxo_position_json(&json!({"NetPositionId": "UNPRICED"}));
    unpriced["NetPositionView"]["CurrentPrice"] = json!(0.0);
    unpriced["NetPositionView"]["CurrentPriceType"] = json!("None");
    let mut no_view = saxo_position_json(&json!({"NetPositionId": "NO-VIEW"}));
    no_view.as_object_mut().unwrap().remove("NetPositionView");
    let mut no_profit_yet = saxo_position_json(&json!({"NetPositionId": "REAL-ZERO"}));
    no_profit_yet["NetPositionView"]["ProfitLossOnTradeInBaseCurrency"] = json!(0.0);
    mount_json(
        &server,
        "GET",
        "/port/v1/netpositions/me",
        200,
        json!({ "Data": [unpriced, no_view, no_profit_yet] }),
    )
    .await;

    let positions = adapter.get_positions(None).await.unwrap();
    let shown: Vec<_> = positions
        .iter()
        .map(|position| {
            let body = serde_json::to_value(position).unwrap();
            json!([
                body["average_entry_price"],
                body["current_price"],
                body["unrealized_pnl"]
            ])
        })
        .collect();
    assert_eq!(
        shown,
        [
            json!(["1.1", null, "470.53"]),
            json!([null, null, null]),
            json!(["1.1", "1.105", "0"]),
        ]
    );
    let body = serde_json::to_value(&positions[1]).unwrap();
    assert!(
        body.as_object().unwrap().contains_key("current_price"),
        "an unknown price is null, not left out"
    );
}

#[tokio::test]
async fn get_positions_empty() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    mount_json(
        &server,
        "GET",
        "/port/v1/netpositions/me",
        200,
        json!({ "Data": [] }),
    )
    .await;

    let positions = adapter.get_positions(None).await.unwrap();
    assert!(positions.is_empty());
}

#[tokio::test]
async fn get_position_by_id() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    mount_json(
        &server,
        "GET",
        "/port/v1/netpositions/me",
        200,
        json!({
            "Data": [
                saxo_position_json(&json!({"NetPositionId": "POS-1"})),
                saxo_position_json(&json!({"NetPositionId": "POS-2"}))
            ]
        }),
    )
    .await;

    let position = adapter.get_position("POS-2").await.unwrap();
    assert_eq!(position.id, "POS-2");
}

#[tokio::test]
async fn get_position_not_found() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    mount_json(
        &server,
        "GET",
        "/port/v1/netpositions/me",
        200,
        json!({ "Data": [] }),
    )
    .await;

    let err = adapter.get_position("NONEXISTENT").await.unwrap_err();
    assert!(matches!(err, GatewayError::PositionNotFound { .. }));
}

#[tokio::test]
async fn close_position_success() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    mount_json(
        &server,
        "GET",
        "/port/v1/netpositions/me",
        200,
        json!({
            "Data": [saxo_position_json(&json!({"NetPositionId": "POS-1"}))]
        }),
    )
    .await;

    mount_json(
        &server,
        "POST",
        "/trade/v2/orders",
        200,
        saxo_order_response_json("CLOSE-1"),
    )
    .await;

    let handle = adapter
        .close_position("POS-1", &close_request())
        .await
        .unwrap();
    assert_eq!(handle.id, "CLOSE-1");
    let sent = sent_order(&server).await;
    assert_eq!(sent["OrderDuration"]["DurationType"], "DayOrder");
    assert_eq!(handle.status, OrderStatus::Open, "Saxo has not filled it");
}
