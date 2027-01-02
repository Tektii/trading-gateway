mod helpers;

use std::sync::Arc;

use helpers::{
    details_path, forex_order, saxo_order_json, saxo_order_response_json, saxo_precheck_error_json,
    saxo_precheck_ok_json, sent_order, test_adapter, test_adapter_with_precheck,
};
use rust_decimal_macros::dec;
use serde_json::json;
use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::error::GatewayError;
use tektii_gateway_core::models::{
    ModifyOrderRequest, ModifyOrderResult, OrderQueryParams, OrderStatus, OrderType, Side,
};
use tektii_gateway_test_support::harness::spawn_test_gateway_with_adapter;
use tektii_gateway_test_support::wiremock_helpers::{mount_empty, mount_json, start_mock_server};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn submit_market_order() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    mount_json(
        &server,
        "POST",
        "/trade/v2/orders",
        200,
        saxo_order_response_json("ORD-1"),
    )
    .await;

    let request = forex_order("EURUSD:FxSpot", Side::Buy, OrderType::Market, dec!(100000));
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "ORD-1");
    let sent = sent_order(&server).await;
    assert_eq!(sent["OrderType"], "Market");
    assert_eq!(sent["OrderDuration"]["DurationType"], "DayOrder");
    assert_eq!(handle.status, OrderStatus::Open, "Saxo has not filled it");
}

/// The gateway does not link orders on Saxo, so both orders of a pair could fill.
#[tokio::test]
async fn an_order_with_an_oco_group_is_refused_before_anything_is_sent() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter_with_precheck(&server, &base_url).await;
    let precheck = saxo_precheck_ok_json();
    mount_json(&server, "POST", "/trade/v2/orders/precheck", 200, precheck).await;
    let accepted = saxo_order_response_json("ORD-1");
    mount_json(&server, "POST", "/trade/v2/orders", 200, accepted).await;
    let gateway = spawn_test_gateway_with_adapter(Arc::new(adapter)).await;
    let sent_before = server.received_requests().await.unwrap().len();

    let order = forex_order("EURUSD:FxSpot", Side::Buy, OrderType::Market, dec!(100000))
        .with_oco_group("pair");
    let response = reqwest::Client::new()
        .post(format!("{}/orders", gateway.base_url()))
        .json(&order)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 400);
    let body = response.text().await.unwrap();
    assert!(body.contains("oco_group_id"), "{body}");
    let sent = server.received_requests().await.unwrap().len() - sent_before;
    assert_eq!(sent, 0, "nothing goes to Saxo");
}

#[tokio::test]
async fn submit_limit_order() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    mount_json(
        &server,
        "POST",
        "/trade/v2/orders",
        200,
        saxo_order_response_json("ORD-2"),
    )
    .await;

    let request = OrderRequest {
        limit_price: Some(dec!(1.1)),
        ..forex_order("EURUSD:FxSpot", Side::Buy, OrderType::Limit, dec!(100000))
    };
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "ORD-2");
    assert_eq!(handle.status, OrderStatus::Open);
}

#[tokio::test]
async fn submit_stop_order() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    mount_json(
        &server,
        "POST",
        "/trade/v2/orders",
        200,
        saxo_order_response_json("ORD-3"),
    )
    .await;

    let request = OrderRequest {
        stop_price: Some(dec!(1.09)),
        ..forex_order("EURUSD:FxSpot", Side::Sell, OrderType::Stop, dec!(100000))
    };
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "ORD-3");
    assert_eq!(handle.status, OrderStatus::Open);
}

#[tokio::test]
async fn submit_stop_limit_order() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    mount_json(
        &server,
        "POST",
        "/trade/v2/orders",
        200,
        saxo_order_response_json("ORD-4"),
    )
    .await;

    let request = OrderRequest {
        stop_price: Some(dec!(1.09)),
        limit_price: Some(dec!(1.085)),
        ..forex_order(
            "EURUSD:FxSpot",
            Side::Sell,
            OrderType::StopLimit,
            dec!(100000),
        )
    };
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "ORD-4");
    assert_eq!(handle.status, OrderStatus::Open);

    let sent: serde_json::Value = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .find(|r| r.url.path() == "/trade/v2/orders")
        .unwrap()
        .body_json()
        .unwrap();
    assert_eq!(sent["OrderPrice"], json!(1.09), "the stop price triggers");
    assert_eq!(sent["StopLimitPrice"], json!(1.085));
}

/// Saxo refuses `StopIfTraded` on spot FX and `Stop` on a CFD.
#[tokio::test]
async fn a_stop_is_sent_as_the_type_saxo_lists_for_the_instrument() {
    for (symbol, uic, asset_type, stop_type) in [
        ("EURUSD:FxSpot", 21, "FxSpot", "Stop"),
        ("US500:CfdOnIndex", 101, "CfdOnIndex", "StopIfTraded"),
    ] {
        let (server, base_url) = start_mock_server().await;
        let adapter = test_adapter(&server, &base_url).await;
        let accepted = saxo_order_response_json("ORD-1");
        mount_json(&server, "POST", "/trade/v2/orders", 200, accepted).await;

        let stop = OrderRequest {
            stop_price: Some(dec!(90)),
            ..forex_order(symbol, Side::Sell, OrderType::Stop, dec!(1))
        };
        let entry = OrderRequest {
            limit_price: Some(dec!(95)),
            stop_loss: Some(dec!(90)),
            take_profit: Some(dec!(110)),
            ..forex_order(symbol, Side::Buy, OrderType::Limit, dec!(1))
        };
        adapter.submit_order(&stop).await.unwrap();
        adapter.submit_order(&entry).await.unwrap();

        let requests = server.received_requests().await.unwrap();
        let sent: Vec<serde_json::Value> = requests
            .iter()
            .filter(|r| r.url.path() == "/trade/v2/orders")
            .map(|r| r.body_json().unwrap())
            .collect();
        assert_eq!(sent[0]["OrderType"], stop_type, "{symbol}");
        assert_eq!(sent[1]["OrderType"], "Limit", "{symbol}");
        let legs = sent[1]["Orders"].as_array().unwrap();
        assert_eq!(legs[0]["OrderType"], stop_type, "{symbol}");
        assert_eq!(legs[1]["OrderType"], "Limit", "{symbol}");
        for leg in legs {
            assert_eq!(leg["ManualOrder"], false, "Saxo wants it on every order");
        }

        let details = details_path(uic, asset_type);
        let reads = requests.iter().filter(|r| r.url.path() == details).count();
        assert_eq!(reads, 1, "{symbol}: the answer is kept");
    }
}

/// Without its stop-loss, the entry would leave the position unprotected.
#[tokio::test]
async fn nothing_is_placed_when_the_stop_type_is_unknown() {
    for (status, details) in [
        (200, json!({ "SupportedOrderTypes": ["Limit", "Market"] })),
        (500, json!({ "Message": "Server Error" })),
    ] {
        let (server, base_url) = start_mock_server().await;
        let path = details_path(21, "FxSpot");
        mount_json(&server, "GET", &path, status, details).await;
        let adapter = test_adapter(&server, &base_url).await;
        let accepted = saxo_order_response_json("ORD-1");
        mount_json(&server, "POST", "/trade/v2/orders", 200, accepted).await;

        let entry = OrderRequest {
            limit_price: Some(dec!(1.1)),
            stop_loss: Some(dec!(1.08)),
            ..forex_order("EURUSD:FxSpot", Side::Buy, OrderType::Limit, dec!(1000))
        };
        let error = adapter.submit_order(&entry).await.unwrap_err();

        if status == 200 {
            let refused = matches!(error, GatewayError::UnsupportedOperation { .. });
            assert!(refused, "{error:?}");
        }
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() != "POST"));
    }
}

/// The circuit breaker would also block closing a position and cancelling an order.
#[tokio::test]
async fn failed_reads_of_instrument_details_do_not_stop_other_trading() {
    let (server, base_url) = start_mock_server().await;
    let path = details_path(21, "FxSpot");
    let failure = json!({ "Message": "Server Error" });
    mount_json(&server, "GET", &path, 500, failure).await;
    let adapter = test_adapter(&server, &base_url).await;
    mount_empty(&server, "DELETE", "/trade/v2/orders/ORD-1", 200).await;

    let stop = OrderRequest {
        stop_price: Some(dec!(1.09)),
        ..forex_order("EURUSD:FxSpot", Side::Sell, OrderType::Stop, dec!(1000))
    };
    for _ in 0..3 {
        adapter.submit_order(&stop).await.unwrap_err();
    }

    adapter.cancel_order("ORD-1").await.unwrap();
}

#[tokio::test]
async fn a_trailing_stop_is_refused_before_anything_is_sent() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;
    let accepted = saxo_order_response_json("ORD-5");
    mount_json(&server, "POST", "/trade/v2/orders", 200, accepted).await;
    let sent_before = server.received_requests().await.unwrap().len();

    let request = OrderRequest {
        trailing_distance: Some(dec!(0.005)),
        ..forex_order(
            "EURUSD:FxSpot",
            Side::Sell,
            OrderType::TrailingStop,
            dec!(100000),
        )
    };
    let error = adapter.submit_order(&request).await.unwrap_err();

    let refused = matches!(error, GatewayError::UnsupportedOperation { .. });
    assert!(refused, "{error:?}");
    let sent = server.received_requests().await.unwrap().len() - sent_before;
    assert_eq!(sent, 0, "nothing goes to Saxo");
}

#[tokio::test]
async fn submit_order_with_bracket() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    mount_json(
        &server,
        "POST",
        "/trade/v2/orders",
        200,
        saxo_order_response_json("ORD-6"),
    )
    .await;

    let request = OrderRequest {
        limit_price: Some(dec!(1.1)),
        stop_loss: Some(dec!(1.08)),
        take_profit: Some(dec!(1.15)),
        ..forex_order("EURUSD:FxSpot", Side::Buy, OrderType::Limit, dec!(100000))
    };
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "ORD-6");
}

#[tokio::test]
async fn submit_order_with_client_order_id() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    mount_json(
        &server,
        "POST",
        "/trade/v2/orders",
        200,
        saxo_order_response_json("ORD-7"),
    )
    .await;

    let request = OrderRequest {
        client_order_id: Some("my-custom-id".to_string()),
        ..forex_order("EURUSD:FxSpot", Side::Buy, OrderType::Market, dec!(100000))
    };
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "ORD-7");
    assert_eq!(handle.client_order_id, Some("my-custom-id".to_string()));
}

#[tokio::test]
async fn submit_order_with_precheck_pass() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter_with_precheck(&server, &base_url).await;

    mount_json(
        &server,
        "POST",
        "/trade/v2/orders/precheck",
        200,
        saxo_precheck_ok_json(),
    )
    .await;
    mount_json(
        &server,
        "POST",
        "/trade/v2/orders",
        200,
        saxo_order_response_json("ORD-8"),
    )
    .await;

    let request = forex_order("EURUSD:FxSpot", Side::Buy, OrderType::Market, dec!(100000));
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "ORD-8");
}

#[tokio::test]
async fn submit_order_precheck_rejected() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter_with_precheck(&server, &base_url).await;

    mount_json(
        &server,
        "POST",
        "/trade/v2/orders/precheck",
        200,
        saxo_precheck_error_json("InsufficientMargin", "Insufficient margin for this order"),
    )
    .await;

    let request = forex_order("EURUSD:FxSpot", Side::Buy, OrderType::Market, dec!(100000));
    let err = adapter.submit_order(&request).await.unwrap_err();
    assert!(matches!(err, GatewayError::OrderRejected { .. }));
}

#[tokio::test]
async fn submit_order_unknown_symbol() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    let request = forex_order("UNKNOWN:FxSpot", Side::Buy, OrderType::Market, dec!(100000));
    let err = adapter.submit_order(&request).await.unwrap_err();
    assert!(matches!(err, GatewayError::SymbolNotFound { .. }));
}

#[tokio::test]
async fn get_order_success() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    mount_json(
        &server,
        "GET",
        "/port/v1/orders/me",
        200,
        json!({
            "Data": [saxo_order_json(&json!({"OrderId": "ORD-100"}))]
        }),
    )
    .await;

    let order = adapter.get_order("ORD-100").await.unwrap();
    assert_eq!(order.id, "ORD-100");
    assert_eq!(order.symbol, "EURUSD:FxSpot");
    assert_eq!(order.side, Side::Buy);
    assert_eq!(order.order_type, OrderType::Limit);
    assert_eq!(order.quantity, dec!(100000));
    assert_eq!(order.limit_price, Some(dec!(1.1)));
    assert_eq!(order.status, OrderStatus::Open);
}

#[tokio::test]
async fn get_order_not_found() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    mount_json(
        &server,
        "GET",
        "/port/v1/orders/me",
        200,
        json!({ "Data": [] }),
    )
    .await;

    let err = adapter.get_order("NONEXISTENT").await.unwrap_err();
    assert!(matches!(err, GatewayError::OrderNotFound { .. }));
}

#[tokio::test]
async fn get_orders_success() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    mount_json(
        &server,
        "GET",
        "/port/v1/orders/me",
        200,
        json!({
            "Data": [
                saxo_order_json(&json!({"OrderId": "ORD-A"})),
                saxo_order_json(&json!({"OrderId": "ORD-B"}))
            ]
        }),
    )
    .await;

    let params = OrderQueryParams {
        symbol: None,
        status: None,
        side: None,
        client_order_id: None,
        oco_group_id: None,
        since: None,
        until: None,
        limit: None,
    };
    let orders = adapter.get_orders(&params).await.unwrap();
    assert_eq!(orders.len(), 2);
}

#[tokio::test]
async fn get_orders_with_symbol_filter() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    mount_json(
        &server,
        "GET",
        "/port/v1/orders/me",
        200,
        json!({
            "Data": [
                saxo_order_json(&json!({"OrderId": "ORD-A", "Uic": 21, "AssetType": "FxSpot"})),
                saxo_order_json(&json!({"OrderId": "ORD-B", "Uic": 101, "AssetType": "CfdOnIndex"}))
            ]
        }),
    )
    .await;

    let params = OrderQueryParams {
        symbol: Some("EURUSD:FxSpot".to_string()),
        status: None,
        side: None,
        client_order_id: None,
        oco_group_id: None,
        since: None,
        until: None,
        limit: None,
    };
    let orders = adapter.get_orders(&params).await.unwrap();
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].symbol, "EURUSD:FxSpot");
}

/// The body of the only modify request the adapter sent, if it sent one.
async fn sent_modify(server: &MockServer) -> Option<serde_json::Value> {
    let requests = server.received_requests().await.unwrap();
    let mut patches = requests.iter().filter(|r| r.method.as_str() == "PATCH");
    let sent = patches.next().map(|r| r.body_json().unwrap());
    assert!(patches.next().is_none(), "one modify, one request");
    sent
}

/// Modify an open order, with Saxo giving `answer` to the modify.
async fn modify_open_order(
    server: &MockServer,
    base_url: &str,
    order: &serde_json::Value,
    request: &ModifyOrderRequest,
    answer: serde_json::Value,
) -> Result<ModifyOrderResult, GatewayError> {
    let adapter = test_adapter(server, base_url).await;
    mount_json(server, "PATCH", "/trade/v2/orders", 200, answer).await;
    mount_json(
        server,
        "GET",
        "/port/v1/orders/me",
        200,
        json!({ "Data": [saxo_order_json(order)] }),
    )
    .await;
    adapter.modify_order("ORD-123", request).await
}

/// The request sent for an accepted modify of an open order.
async fn modify_request_for(
    order: &serde_json::Value,
    request: &ModifyOrderRequest,
) -> serde_json::Value {
    let (server, base_url) = start_mock_server().await;
    let accepted = saxo_order_response_json("ORD-123");
    modify_open_order(&server, &base_url, order, request, accepted)
        .await
        .unwrap();
    sent_modify(&server).await.unwrap()
}

#[tokio::test]
async fn modify_order_success() {
    let (server, base_url) = start_mock_server().await;
    let request = ModifyOrderRequest {
        limit_price: Some(dec!(1.12)),
        ..Default::default()
    };

    let result = modify_open_order(
        &server,
        &base_url,
        &json!({ "Price": 1.12 }),
        &request,
        saxo_order_response_json("ORD-123"),
    )
    .await
    .unwrap();

    assert_eq!(result.order.id, "ORD-123");
    assert_eq!(result.order.limit_price, Some(dec!(1.12)));
    assert!(result.previous_order_id.is_none()); // In-place PATCH, not cancel+replace
}

/// Saxo refuses a modify without the asset type, order type or duration, and
/// asks for every field that applies to the order, changed or not.
#[tokio::test]
async fn modify_order_sends_the_whole_order_with_its_id() {
    let request = ModifyOrderRequest {
        limit_price: Some(dec!(1.12)),
        ..Default::default()
    };

    assert_eq!(
        modify_request_for(&json!({}), &request).await,
        json!({
            "AccountKey": "test-account-key",
            "OrderId": "ORD-123",
            "AssetType": "FxSpot",
            "OrderType": "Limit",
            "Amount": 100_000.0,
            "OrderPrice": 1.12,
            "OrderDuration": { "DurationType": "GoodTillCancel" }
        })
    );
}

/// Saxo refuses to turn a `Stop` into a `StopIfTraded`.
#[tokio::test]
async fn modify_stop_order_keeps_its_saxo_type() {
    let order = json!({ "OrderType": "Stop", "Price": 1.09 });
    let request = ModifyOrderRequest {
        stop_price: Some(dec!(1.08)),
        quantity: Some(dec!(50000)),
        ..Default::default()
    };

    let sent = modify_request_for(&order, &request).await;

    assert_eq!(sent["OrderType"], "Stop");
    assert_eq!(sent["OrderPrice"], json!(1.08));
    assert_eq!(sent["Amount"], json!(50_000.0));
}

#[tokio::test]
async fn modify_stop_limit_order_keeps_its_prices_apart() {
    let order = json!({ "OrderType": "StopLimit", "Price": 1.11, "StopLimitPrice": 1.112 });
    let new_limit = ModifyOrderRequest {
        limit_price: Some(dec!(1.113)),
        ..Default::default()
    };
    let new_stop = ModifyOrderRequest {
        stop_price: Some(dec!(1.1105)),
        ..Default::default()
    };

    for (request, trigger, limit) in [(new_limit, 1.11, 1.113), (new_stop, 1.1105, 1.112)] {
        let sent = modify_request_for(&order, &request).await;
        assert_eq!(
            sent["OrderPrice"],
            json!(trigger),
            "the stop price triggers"
        );
        assert_eq!(sent["StopLimitPrice"], json!(limit));
    }
}

/// Without its distance and step, Saxo turns a trailing stop into a plain stop.
#[tokio::test]
async fn modify_trailing_stop_keeps_it_trailing() {
    let order = json!({
        "OrderType": "TrailingStop",
        "Price": 1.05,
        "TrailingStopDistanceToMarket": 0.05,
        "TrailingStopStep": 0.001
    });
    let request = ModifyOrderRequest {
        quantity: Some(dec!(50000)),
        ..Default::default()
    };

    let sent = modify_request_for(&order, &request).await;

    assert_eq!(sent["TrailingStopDistanceToMarket"], json!(0.05));
    assert_eq!(sent["TrailingStopStep"], json!(0.001));
    assert!(sent["OrderPrice"].is_null(), "Saxo moves the price itself");
}

#[tokio::test]
async fn modify_order_keeps_its_expiry() {
    let duration = json!({
        "DurationType": "GoodTillDate",
        "ExpirationDateTime": "2027-01-08T00:00:00",
        "ExpirationDateContainsTime": false
    });
    let request = ModifyOrderRequest {
        limit_price: Some(dec!(1.12)),
        ..Default::default()
    };

    let sent = modify_request_for(&json!({ "Duration": duration }), &request).await;

    assert_eq!(sent["OrderDuration"], duration);
}

#[tokio::test]
async fn modify_order_fails_on_an_error_inside_a_200() {
    let (server, base_url) = start_mock_server().await;
    let request = ModifyOrderRequest {
        limit_price: Some(dec!(1.12)),
        ..Default::default()
    };
    let refused = json!({ "ErrorInfo": {
        "ErrorCode": "OnWrongSideOfMarket",
        "Message": "Price is on wrong side of market"
    }});

    let error = modify_open_order(&server, &base_url, &json!({}), &request, refused)
        .await
        .unwrap_err();

    assert!(matches!(error, GatewayError::InvalidRequest { .. }));
    assert!(error.to_string().contains("OnWrongSideOfMarket"), "{error}");
}

/// Saxo answers 202 when it does not know whether the change reached the market.
#[tokio::test]
async fn modify_order_does_not_call_an_unknown_outcome_a_refusal() {
    let (server, base_url) = start_mock_server().await;
    Mock::given(method("PATCH"))
        .and(path("/trade/v2/orders"))
        .respond_with(ResponseTemplate::new(202).set_body_json(json!({
            "OrderId": "ORD-123",
            "ErrorInfo": {
                "ErrorCode": "TradeNotCompleted",
                "Message": "Unable to complete trade request at this time"
            }
        })))
        .mount(&server)
        .await;
    let request = ModifyOrderRequest {
        limit_price: Some(dec!(1.12)),
        ..Default::default()
    };

    let error = modify_open_order(&server, &base_url, &json!({}), &request, json!({}))
        .await
        .unwrap_err();

    assert!(
        matches!(error, GatewayError::ProviderError { .. }),
        "{error:?}"
    );
    assert!(error.to_string().contains("ORD-123"), "{error}");
    assert!(error.to_string().contains("TradeNotCompleted"), "{error}");
}

/// Its new state could not be reported, and an error after the change would say
/// that nothing changed.
#[tokio::test]
async fn modify_order_leaves_an_order_it_cannot_read_alone() {
    let (server, base_url) = start_mock_server().await;
    let request = ModifyOrderRequest {
        limit_price: Some(dec!(1.12)),
        ..Default::default()
    };
    let accepted = saxo_order_response_json("ORD-123");

    modify_open_order(
        &server,
        &base_url,
        &json!({ "Uic": 999_999 }),
        &request,
        accepted,
    )
    .await
    .unwrap_err();

    assert!(sent_modify(&server).await.is_none());
}

/// Saxo lists open orders only, so one that fills on its new price is gone by
/// the time it is read back. The change was still made.
#[tokio::test]
async fn modify_order_succeeds_when_the_order_fills_at_once() {
    let (server, base_url) = start_mock_server().await;
    Mock::given(method("GET"))
        .and(path("/port/v1/orders/me"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "Data": [saxo_order_json(&json!({}))] })),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    let request = ModifyOrderRequest {
        limit_price: Some(dec!(1.12)),
        quantity: Some(dec!(50000)),
        ..Default::default()
    };

    // Read first by the mock above, then as another order's list.
    let result = modify_open_order(
        &server,
        &base_url,
        &json!({ "OrderId": "ORD-OTHER" }),
        &request,
        saxo_order_response_json("ORD-123"),
    )
    .await
    .unwrap();

    assert_eq!(result.order.id, "ORD-123");
    assert_eq!(result.order.limit_price, Some(dec!(1.12)));
    assert_eq!(result.order.quantity, dec!(50000));
}

/// A field that does nothing on this order must not look as if it worked.
#[tokio::test]
async fn modify_order_refuses_a_field_it_cannot_apply() {
    for (order_type, field) in [
        ("Limit", "stop_loss"),
        ("Limit", "take_profit"),
        ("Limit", "stop_price"),
        ("Limit", "trailing_distance"),
        ("Stop", "limit_price"),
    ] {
        let (server, base_url) = start_mock_server().await;
        let order = json!({ "OrderType": order_type });
        let request: ModifyOrderRequest =
            serde_json::from_value(json!({ (field): "1.05" })).unwrap();
        let accepted = saxo_order_response_json("ORD-123");

        let error = modify_open_order(&server, &base_url, &order, &request, accepted)
            .await
            .unwrap_err();

        assert!(
            matches!(&error, GatewayError::InvalidRequest { field: Some(f), .. } if f == field),
            "{field} on {order_type}: {error}"
        );
        assert!(sent_modify(&server).await.is_none());
    }
}

#[tokio::test]
async fn cancel_order_success() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    // DELETE with AccountKey query param — wiremock matches path only
    mount_json(
        &server,
        "DELETE",
        "/trade/v2/orders/ORD-123",
        200,
        json!({}),
    )
    .await;

    let result = adapter.cancel_order("ORD-123").await.unwrap();
    assert!(result.success);
    assert_eq!(result.order.id, "ORD-123");
    assert_eq!(result.order.status, OrderStatus::Cancelled);
}

use tektii_gateway_core::models::OrderRequest;

// --- Native bracket links -------------------------------------------------
//
// Saxo reports its bracket legs as `RelatedOpenOrders` on the entry order, each
// carrying the leg's own `OrderId`. The legs are also listed as orders in their
// own right, but with nothing pointing back at the entry.

/// A Saxo entry order whose SL/TP legs are already working at the broker.
fn saxo_entry_with_legs_json() -> serde_json::Value {
    saxo_order_json(&json!({
        "OrderId": "ENTRY-1",
        "Status": "Filled",
        "FilledAmount": 100_000.0,
        "RelatedOpenOrders": [
            {"OrderId": "SL-1", "OrderType": "StopIfTraded", "Price": 1.05, "Status": "Working"},
            {"OrderId": "TP-1", "OrderType": "Limit", "Price": 1.15, "Status": "Working"},
        ]
    }))
}

fn saxo_leg_json(order_id: &str, order_type: &str, price: f64) -> serde_json::Value {
    saxo_order_json(&json!({
        "OrderId": order_id,
        "OrderType": order_type,
        "BuySell": "Sell",
        "Price": price
    }))
}

#[tokio::test]
async fn get_orders_reports_parent_on_native_bracket_legs() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    mount_json(
        &server,
        "GET",
        "/port/v1/orders/me",
        200,
        json!({"Data": [
            saxo_entry_with_legs_json(),
            saxo_leg_json("SL-1", "Stop", 1.05),
            saxo_leg_json("TP-1", "Limit", 1.15),
        ]}),
    )
    .await;

    let orders = adapter
        .get_orders(&OrderQueryParams::default())
        .await
        .unwrap();

    for leg_id in ["SL-1", "TP-1"] {
        let leg = orders.iter().find(|o| o.id == leg_id).unwrap();
        assert_eq!(
            leg.parent_order_id.as_deref(),
            Some("ENTRY-1"),
            "leg {leg_id} should point at the entry order"
        );
    }

    let entry = orders.iter().find(|o| o.id == "ENTRY-1").unwrap();
    assert_eq!(entry.parent_order_id, None, "the entry order has no parent");
}

#[tokio::test]
async fn get_orders_links_legs_listed_before_their_entry() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    // Saxo does not guarantee an order; a leg ahead of its entry must still link.
    mount_json(
        &server,
        "GET",
        "/port/v1/orders/me",
        200,
        json!({"Data": [
            saxo_leg_json("SL-1", "Stop", 1.05),
            saxo_entry_with_legs_json(),
        ]}),
    )
    .await;

    let orders = adapter
        .get_orders(&OrderQueryParams::default())
        .await
        .unwrap();

    let leg = orders.iter().find(|o| o.id == "SL-1").unwrap();
    assert_eq!(leg.parent_order_id.as_deref(), Some("ENTRY-1"));
}

#[tokio::test]
async fn get_order_reports_parent_on_a_native_bracket_leg() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    mount_json(
        &server,
        "GET",
        "/port/v1/orders/me",
        200,
        json!({"Data": [saxo_entry_with_legs_json(), saxo_leg_json("SL-1", "Stop", 1.05)]}),
    )
    .await;

    let leg = adapter.get_order("SL-1").await.unwrap();
    assert_eq!(leg.parent_order_id.as_deref(), Some("ENTRY-1"));
}

#[tokio::test]
async fn get_orders_leaves_parent_unset_without_related_open_orders() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    mount_json(
        &server,
        "GET",
        "/port/v1/orders/me",
        200,
        json!({"Data": [saxo_order_json(&json!({"OrderId": "ORD-9"}))]}),
    )
    .await;

    let orders = adapter
        .get_orders(&OrderQueryParams::default())
        .await
        .unwrap();

    assert_eq!(orders.len(), 1);
    assert_eq!(
        orders[0].parent_order_id, None,
        "a plain order must not gain a parent"
    );
}

#[tokio::test]
async fn a_filled_leg_still_reports_its_parent_on_the_fill() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    let mut filled_leg = saxo_leg_json("SL-1", "Stop", 1.05);
    filled_leg["Status"] = json!("Filled");
    filled_leg["FilledAmount"] = json!(100_000.0);

    mount_json(
        &server,
        "GET",
        "/port/v1/orders/me",
        200,
        json!({"Data": [saxo_entry_with_legs_json(), filled_leg]}),
    )
    .await;

    let leg = adapter.get_order("SL-1").await.unwrap();

    assert_eq!(leg.status, OrderStatus::Filled);
    assert_eq!(
        leg.parent_order_id.as_deref(),
        Some("ENTRY-1"),
        "the response reporting the fill still carries the link"
    );
}

#[tokio::test]
async fn get_order_history_reports_parent_on_native_bracket_legs() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&server, &base_url).await;

    mount_json(
        &server,
        "GET",
        "/port/v1/orders/me",
        200,
        json!({"Data": [saxo_entry_with_legs_json(), saxo_leg_json("SL-1", "Stop", 1.05)]}),
    )
    .await;

    let orders = adapter
        .get_order_history(&OrderQueryParams::default())
        .await
        .unwrap();

    let leg = orders.iter().find(|o| o.id == "SL-1").unwrap();
    assert_eq!(leg.parent_order_id.as_deref(), Some("ENTRY-1"));
}
