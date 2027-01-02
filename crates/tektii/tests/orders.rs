mod helpers;

use helpers::{engine_order_handle_json, engine_order_json, test_adapter};
use rust_decimal_macros::dec;
use serde_json::json;
use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::error::GatewayError;
use tektii_gateway_core::models::{
    ModifyOrderRequest, OrderQueryParams, OrderStatus, OrderType, Side, TimeInForce,
};
use tektii_gateway_test_support::models::test_order_request;
use tektii_gateway_test_support::wiremock_helpers::{mount_empty, mount_json, start_mock_server};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, ResponseTemplate};

#[tokio::test]
async fn submit_market_order() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/api/v1/orders",
        200,
        engine_order_handle_json(&json!({})),
    )
    .await;

    let request = test_order_request();
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "order-abc-123");
    assert_eq!(handle.status, OrderStatus::Open);
}

#[tokio::test]
async fn submit_limit_order() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/api/v1/orders",
        200,
        engine_order_handle_json(&json!({})),
    )
    .await;

    let request = tektii_gateway_core::models::OrderRequest {
        order_type: OrderType::Limit,
        limit_price: Some(dec!(155)),
        ..test_order_request()
    };
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "order-abc-123");
}

#[tokio::test]
async fn submit_order_with_client_id() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/api/v1/orders",
        200,
        engine_order_handle_json(&json!({"client_order_id": "my-client-id"})),
    )
    .await;

    let request = tektii_gateway_core::models::OrderRequest {
        client_order_id: Some("my-client-id".to_string()),
        ..test_order_request()
    };
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.client_order_id.as_deref(), Some("my-client-id"));
}

#[tokio::test]
async fn submit_order_tracks_oco_group() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "POST",
        "/api/v1/orders",
        200,
        engine_order_handle_json(&json!({})),
    )
    .await;
    mount_json(
        &server,
        "GET",
        "/api/v1/orders/order-abc-123",
        200,
        engine_order_json(&json!({})),
    )
    .await;

    let request = tektii_gateway_core::models::OrderRequest {
        oco_group_id: Some("group-1".to_string()),
        ..test_order_request()
    };
    adapter.submit_order(&request).await.unwrap();

    let order = adapter.get_order("order-abc-123").await.unwrap();
    assert_eq!(order.oco_group_id.as_deref(), Some("group-1"));
}

async fn mount_order_create_expecting_tif(server: &wiremock::MockServer, tif: &str) {
    Mock::given(method("POST"))
        .and(path("/api/v1/orders"))
        .and(body_partial_json(json!({ "time_in_force": tif })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(engine_order_handle_json(&json!({}))),
        )
        .mount(server)
        .await;
}

#[tokio::test]
async fn submit_order_forwards_ioc_time_in_force() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_order_create_expecting_tif(&server, "ioc").await;

    let request = tektii_gateway_core::models::OrderRequest {
        time_in_force: TimeInForce::Ioc,
        ..test_order_request()
    };
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "order-abc-123");
}

#[tokio::test]
async fn submit_order_forwards_gtc_time_in_force() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_order_create_expecting_tif(&server, "gtc").await;

    let request = tektii_gateway_core::models::OrderRequest {
        time_in_force: TimeInForce::Gtc,
        ..test_order_request()
    };
    let handle = adapter.submit_order(&request).await.unwrap();
    assert_eq!(handle.id, "order-abc-123");
}

#[tokio::test]
async fn submit_order_rejects_day_time_in_force() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let request = tektii_gateway_core::models::OrderRequest {
        time_in_force: TimeInForce::Day,
        ..test_order_request()
    };
    let err = adapter.submit_order(&request).await.unwrap_err();
    assert!(
        matches!(
            &err,
            GatewayError::InvalidValue { field, provided, .. }
                if field == "time_in_force" && provided.as_deref() == Some("DAY")
        ),
        "expected InvalidValue on time_in_force with wire-form DAY, got: {err:?}"
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn submit_order_rejects_fok_time_in_force() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let request = tektii_gateway_core::models::OrderRequest {
        time_in_force: TimeInForce::Fok,
        ..test_order_request()
    };
    let err = adapter.submit_order(&request).await.unwrap_err();
    assert!(
        matches!(
            &err,
            GatewayError::InvalidValue { field, provided, .. }
                if field == "time_in_force" && provided.as_deref() == Some("FOK")
        ),
        "expected InvalidValue on time_in_force with wire-form FOK, got: {err:?}"
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn submit_order_rejects_ioc_for_stop_orders() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    for order_type in [OrderType::Stop, OrderType::StopLimit] {
        let request = tektii_gateway_core::models::OrderRequest {
            order_type,
            stop_price: Some(dec!(145)),
            limit_price: (order_type == OrderType::StopLimit).then(|| dec!(144)),
            time_in_force: TimeInForce::Ioc,
            ..test_order_request()
        };
        let err = adapter.submit_order(&request).await.unwrap_err();
        assert!(
            matches!(
                &err,
                GatewayError::InvalidValue { field, provided, .. }
                    if field == "time_in_force" && provided.as_deref() == Some("IOC")
            ),
            "expected InvalidValue on time_in_force for {order_type:?}, got: {err:?}"
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn get_order_maps_ioc_time_in_force() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/api/v1/orders/order-abc-123",
        200,
        engine_order_json(&json!({"time_in_force": "ioc"})),
    )
    .await;

    let order = adapter.get_order("order-abc-123").await.unwrap();
    assert_eq!(order.time_in_force, TimeInForce::Ioc);
}

#[tokio::test]
async fn get_order_defaults_missing_time_in_force_to_gtc() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/api/v1/orders/order-abc-123",
        200,
        engine_order_json(&json!({})),
    )
    .await;

    let order = adapter.get_order("order-abc-123").await.unwrap();
    assert_eq!(order.time_in_force, TimeInForce::Gtc);
}

#[tokio::test]
async fn get_order_success() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/api/v1/orders/order-abc-123",
        200,
        engine_order_json(&json!({})),
    )
    .await;

    let order = adapter.get_order("order-abc-123").await.unwrap();
    assert_eq!(order.id, "order-abc-123");
    assert_eq!(order.symbol, "AAPL");
    assert_eq!(order.side, Side::Buy);
    assert_eq!(order.order_type, OrderType::Market);
    assert_eq!(order.quantity, dec!(10));
    assert_eq!(order.filled_quantity, dec!(0));
    assert_eq!(order.remaining_quantity, dec!(10));
    assert_eq!(order.status, OrderStatus::Open);
    assert_eq!(order.client_order_id.as_deref(), Some("client-001"));
}

#[tokio::test]
async fn get_order_not_found() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/api/v1/orders/missing",
        404,
        json!({"error": "not found"}),
    )
    .await;

    let err = adapter.get_order("missing").await.unwrap_err();
    assert!(matches!(err, GatewayError::OrderNotFound { .. }));
}

#[tokio::test]
async fn get_order_partially_filled() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/api/v1/orders/order-abc-123",
        200,
        engine_order_json(&json!({
            "status": "open",
            "quantity": "10",
            "filled_quantity": "5"
        })),
    )
    .await;

    let order = adapter.get_order("order-abc-123").await.unwrap();
    assert_eq!(order.status, OrderStatus::PartiallyFilled);
    assert_eq!(order.filled_quantity, dec!(5));
    assert_eq!(order.remaining_quantity, dec!(5));
}

#[tokio::test]
async fn get_order_limit_price_mapping() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/api/v1/orders/order-abc-123",
        200,
        engine_order_json(&json!({
            "order_type": "limit",
            "price": "155"
        })),
    )
    .await;

    let order = adapter.get_order("order-abc-123").await.unwrap();
    assert_eq!(order.order_type, OrderType::Limit);
    assert_eq!(order.limit_price, Some(dec!(155)));
    assert_eq!(order.stop_price, None);
}

#[tokio::test]
async fn get_order_stop_price_mapping() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/api/v1/orders/order-abc-123",
        200,
        engine_order_json(&json!({
            "order_type": "stop",
            "price": "145"
        })),
    )
    .await;

    let order = adapter.get_order("order-abc-123").await.unwrap();
    assert_eq!(order.order_type, OrderType::Stop);
    assert_eq!(order.limit_price, None);
    assert_eq!(order.stop_price, Some(dec!(145)));
}

/// Stop-limit is the only order type whose two prices come from two different
/// engine fields: the trigger arrives in `price`, the limit in `limit_price`.
/// Getting them the wrong way round would silently swap a strategy's trigger
/// and limit, so pick values where a swap cannot go unnoticed.
#[tokio::test]
async fn get_order_stop_limit_price_mapping() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/api/v1/orders/order-abc-123",
        200,
        engine_order_json(&json!({
            "order_type": "stop_limit",
            "price": "145",
            "limit_price": "144"
        })),
    )
    .await;

    let order = adapter.get_order("order-abc-123").await.unwrap();
    assert_eq!(order.order_type, OrderType::StopLimit);
    assert_eq!(order.stop_price, Some(dec!(145)));
    assert_eq!(order.limit_price, Some(dec!(144)));
}

#[tokio::test]
async fn get_order_enriches_oco_group() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    adapter
        .state_manager()
        .add_to_oco_group("order-abc-123", "group-42");

    mount_json(
        &server,
        "GET",
        "/api/v1/orders/order-abc-123",
        200,
        engine_order_json(&json!({})),
    )
    .await;

    let order = adapter.get_order("order-abc-123").await.unwrap();
    assert_eq!(order.oco_group_id.as_deref(), Some("group-42"));
}

#[tokio::test]
async fn get_orders_with_filters() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/api/v1/orders",
        200,
        json!({
            "orders": [
                engine_order_json(&json!({"id": "order-1", "symbol": "AAPL"})),
                engine_order_json(&json!({"id": "order-2", "symbol": "AAPL"})),
            ]
        }),
    )
    .await;

    let params = OrderQueryParams {
        symbol: Some("AAPL".to_string()),
        status: Some(vec![OrderStatus::Open]),
        ..Default::default()
    };
    let orders = adapter.get_orders(&params).await.unwrap();
    assert_eq!(orders.len(), 2);
    assert_eq!(orders[0].id, "order-1");
    assert_eq!(orders[1].id, "order-2");
}

/// Query values the adapter actually put on the wire for `key`, percent-decoded
/// — i.e. what the engine's extractor sees.
async fn query_values(server: &wiremock::MockServer, key: &str) -> Vec<String> {
    server
        .received_requests()
        .await
        .expect("request log enabled")
        .first()
        .expect("a request was sent")
        .url
        .query_pairs()
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .collect()
}

/// Every requested status must reach the engine, spelled the way the enum
/// serialises. Sending only the first would silently drop results, and a
/// `Debug`-derived spelling mangles the compound variants.
#[tokio::test]
async fn get_orders_sends_every_status_in_serde_form() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(&server, "GET", "/api/v1/orders", 200, json!({"orders": []})).await;

    let params = OrderQueryParams {
        status: Some(vec![
            OrderStatus::Open,
            OrderStatus::PartiallyFilled,
            OrderStatus::PendingCancel,
        ]),
        ..Default::default()
    };
    adapter.get_orders(&params).await.unwrap();

    assert_eq!(
        query_values(&server, "status").await,
        vec!["OPEN,PARTIALLY_FILLED,PENDING_CANCEL"]
    );
}

/// An empty list is no filter at all — sending a bare `status=` would just make
/// the engine reject the request.
#[tokio::test]
async fn get_orders_omits_an_empty_status_filter() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(&server, "GET", "/api/v1/orders", 200, json!({"orders": []})).await;

    let params = OrderQueryParams {
        status: Some(vec![]),
        ..Default::default()
    };
    adapter.get_orders(&params).await.unwrap();

    assert!(query_values(&server, "status").await.is_empty());
}

#[tokio::test]
async fn get_orders_empty() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(&server, "GET", "/api/v1/orders", 200, json!({"orders": []})).await;

    let params = OrderQueryParams::default();
    let orders = adapter.get_orders(&params).await.unwrap();
    assert!(orders.is_empty());
}

#[tokio::test]
async fn cancel_order_success() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    // cancel_order does GET, DELETE, GET
    mount_empty(&server, "DELETE", "/api/v1/orders/order-abc-123", 204).await;
    mount_json(
        &server,
        "GET",
        "/api/v1/orders/order-abc-123",
        200,
        engine_order_json(&json!({"status": "cancelled"})),
    )
    .await;

    let result = adapter.cancel_order("order-abc-123").await.unwrap();
    assert!(result.success);
    assert_eq!(result.order.status, OrderStatus::Cancelled);
}

#[tokio::test]
async fn cancel_order_not_found() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "DELETE",
        "/api/v1/orders/missing",
        404,
        json!({"error": "not found"}),
    )
    .await;

    let err = adapter.cancel_order("missing").await.unwrap_err();
    assert!(matches!(err, GatewayError::OrderNotFound { .. }));
}

#[tokio::test]
async fn cancel_all_orders_success() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "DELETE",
        "/api/v1/orders",
        200,
        json!({"cancelled_count": 3, "failed_count": 0}),
    )
    .await;

    let result = adapter.cancel_all_orders(None).await.unwrap();
    assert_eq!(result.cancelled_count, 3);
    assert_eq!(result.failed_count, 0);
}

#[tokio::test]
async fn cancel_all_orders_with_symbol() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "DELETE",
        "/api/v1/orders",
        200,
        json!({"cancelled_count": 1, "failed_count": 0}),
    )
    .await;

    let result = adapter.cancel_all_orders(Some("AAPL")).await.unwrap();
    assert_eq!(result.cancelled_count, 1);
}

/// Helper: mount the full cancel+replace sequence for modify_order.
///
/// `modify_order` calls: GET original → GET, DELETE, GET (cancel_order) → POST new → GET new.
/// The GETs of the original all hit `GET /api/v1/orders/{id}`. Since `modify_order` doesn't
/// inspect cancel_order's result (only propagates errors via `?`), we mount a single persistent
/// GET that always returns the original order. The cancel flow still succeeds.
async fn mount_modify_sequence(
    server: &wiremock::MockServer,
    original_order: serde_json::Value,
    new_handle: serde_json::Value,
    new_order: serde_json::Value,
) {
    // GET original order (persistent — serves both the initial fetch and cancel's post-delete fetch)
    mount_json(
        server,
        "GET",
        "/api/v1/orders/order-abc-123",
        200,
        original_order,
    )
    .await;

    // DELETE → 204
    mount_empty(server, "DELETE", "/api/v1/orders/order-abc-123", 204).await;

    // POST → new order handle
    mount_json(server, "POST", "/api/v1/orders", 200, new_handle).await;

    // GET new order (different ID — no conflict)
    mount_json(
        server,
        "GET",
        "/api/v1/orders/new-order-456",
        200,
        new_order,
    )
    .await;
}

#[tokio::test]
async fn modify_order_happy_path() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_modify_sequence(
        &server,
        engine_order_json(&json!({"order_type": "limit", "price": "150"})),
        engine_order_handle_json(&json!({"id": "new-order-456"})),
        engine_order_json(&json!({
            "id": "new-order-456",
            "order_type": "limit",
            "price": "160"
        })),
    )
    .await;

    let request = ModifyOrderRequest {
        limit_price: Some(dec!(160)),
        ..Default::default()
    };

    let result = adapter
        .modify_order("order-abc-123", &request)
        .await
        .unwrap();
    assert_eq!(result.order.id, "new-order-456");
    assert_eq!(result.previous_order_id, Some("order-abc-123".to_string()));
    assert_eq!(result.order.limit_price, Some(dec!(160)));
}

/// The replacement is live, so the caller must learn its id: its exits wait on it.
#[tokio::test]
async fn modify_order_succeeds_when_only_reading_the_replacement_back_fails() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    let original =
        json!({"order_type": "limit", "price": "150", "quantity": "10", "filled_quantity": "4"});
    let get = "/api/v1/orders/order-abc-123";
    mount_json(&server, "GET", get, 200, engine_order_json(&original)).await;
    mount_empty(&server, "DELETE", get, 204).await;
    let post = "/api/v1/orders";
    for status in ["filled", "open"] {
        let handle = engine_order_handle_json(&json!({"id": "new-order-456", "status": status}));
        Mock::given(method("POST"))
            .and(path(post))
            .respond_with(ResponseTemplate::new(200).set_body_json(handle))
            .up_to_n_times(1)
            .mount(&server)
            .await;
    }
    mount_json(
        &server,
        "GET",
        "/api/v1/orders/new-order-456",
        500,
        json!({"error": "internal server error"}),
    )
    .await;

    let request = ModifyOrderRequest {
        limit_price: Some(dec!(160)),
        quantity: Some(dec!(12)),
        ..Default::default()
    };
    let filled = adapter
        .modify_order("order-abc-123", &request)
        .await
        .unwrap()
        .order;
    assert_eq!(filled.status, OrderStatus::Filled);
    assert_eq!(filled.filled_quantity, dec!(12));
    assert_eq!(filled.remaining_quantity, dec!(0));

    let result = adapter
        .modify_order("order-abc-123", &request)
        .await
        .unwrap();
    assert_eq!(result.previous_order_id.as_deref(), Some("order-abc-123"));
    let order = result.order;
    assert_eq!(order.id, "new-order-456");
    assert_eq!(order.symbol, "AAPL");
    assert_eq!(order.limit_price, Some(dec!(160)));
    assert_eq!(order.quantity, dec!(12));
    assert_eq!(order.filled_quantity, dec!(0));
    assert_eq!(order.remaining_quantity, dec!(12));
    assert_eq!(order.status, OrderStatus::Open);
}

#[tokio::test]
async fn modify_order_preserves_ioc_time_in_force() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/api/v1/orders/order-abc-123",
        200,
        engine_order_json(&json!({
            "order_type": "limit",
            "price": "150",
            "time_in_force": "ioc"
        })),
    )
    .await;
    mount_empty(&server, "DELETE", "/api/v1/orders/order-abc-123", 204).await;
    // Replacement POST must carry the original order's IOC time-in-force;
    // a body without it gets no match and the modify fails.
    Mock::given(method("POST"))
        .and(path("/api/v1/orders"))
        .and(body_partial_json(json!({"time_in_force": "ioc"})))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(engine_order_handle_json(&json!({"id": "new-order-456"}))),
        )
        .mount(&server)
        .await;
    mount_json(
        &server,
        "GET",
        "/api/v1/orders/new-order-456",
        200,
        engine_order_json(&json!({
            "id": "new-order-456",
            "order_type": "limit",
            "price": "160",
            "time_in_force": "ioc"
        })),
    )
    .await;

    let request = ModifyOrderRequest {
        limit_price: Some(dec!(160)),
        ..Default::default()
    };

    let result = adapter
        .modify_order("order-abc-123", &request)
        .await
        .unwrap();
    assert_eq!(result.order.time_in_force, TimeInForce::Ioc);
}

/// Modify cancels the order first, so a refusal after that would lose it.
#[tokio::test]
async fn a_modify_with_a_trailing_distance_is_refused_before_anything_is_sent() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);
    mount_modify_sequence(
        &server,
        engine_order_json(&json!({"order_type": "limit", "price": "150"})),
        engine_order_handle_json(&json!({"id": "new-order-456"})),
        engine_order_json(&json!({"id": "new-order-456"})),
    )
    .await;

    let request = ModifyOrderRequest {
        limit_price: Some(dec!(160)),
        trailing_distance: Some(dec!(5)),
        ..ModifyOrderRequest::default()
    };
    let err = adapter
        .modify_order("order-abc-123", &request)
        .await
        .unwrap_err();

    assert!(server.received_requests().await.unwrap().is_empty());
    assert!(
        matches!(&err, GatewayError::InvalidRequest { field: Some(field), .. } if field == "trailing_distance"),
        "got: {err:?}"
    );
}

#[tokio::test]
async fn modify_order_replacement_fails() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/api/v1/orders/order-abc-123",
        200,
        engine_order_json(&json!({"order_type": "limit", "price": "150"})),
    )
    .await;

    mount_empty(&server, "DELETE", "/api/v1/orders/order-abc-123", 204).await;

    mount_json(
        &server,
        "POST",
        "/api/v1/orders",
        500,
        json!({"error": "internal server error"}),
    )
    .await;

    let request = ModifyOrderRequest {
        limit_price: Some(dec!(160)),
        ..Default::default()
    };

    let err = adapter
        .modify_order("order-abc-123", &request)
        .await
        .unwrap_err();
    // submit_order 500 → ProviderError (the default arm in handle_response)
    assert!(
        matches!(err, GatewayError::ProviderError { .. }),
        "Expected ProviderError, got: {err:?}"
    );
}

#[tokio::test]
async fn modify_order_filled_not_modifiable() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/api/v1/orders/order-abc-123",
        200,
        engine_order_json(&json!({"status": "filled"})),
    )
    .await;

    let request = ModifyOrderRequest {
        limit_price: Some(dec!(160)),
        ..Default::default()
    };

    let err = adapter
        .modify_order("order-abc-123", &request)
        .await
        .unwrap_err();
    match &err {
        GatewayError::OrderNotModifiable { reason, .. } => {
            assert!(
                reason.contains("Filled"),
                "Expected 'Filled' in reason: {reason}"
            );
        }
        _ => panic!("Expected OrderNotModifiable, got: {err:?}"),
    }
}

#[tokio::test]
async fn modify_order_cancelled_not_modifiable() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/api/v1/orders/order-abc-123",
        200,
        engine_order_json(&json!({"status": "cancelled"})),
    )
    .await;

    let request = ModifyOrderRequest {
        limit_price: Some(dec!(160)),
        ..Default::default()
    };

    let err = adapter
        .modify_order("order-abc-123", &request)
        .await
        .unwrap_err();
    assert!(
        matches!(err, GatewayError::OrderNotModifiable { .. }),
        "Expected OrderNotModifiable, got: {err:?}"
    );
}

#[tokio::test]
async fn modify_order_rejected_not_modifiable() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/api/v1/orders/order-abc-123",
        200,
        engine_order_json(&json!({"status": "rejected"})),
    )
    .await;

    let request = ModifyOrderRequest {
        limit_price: Some(dec!(160)),
        ..Default::default()
    };

    let err = adapter
        .modify_order("order-abc-123", &request)
        .await
        .unwrap_err();
    assert!(
        matches!(err, GatewayError::OrderNotModifiable { .. }),
        "Expected OrderNotModifiable, got: {err:?}"
    );
}

#[tokio::test]
async fn modify_order_not_found() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_json(
        &server,
        "GET",
        "/api/v1/orders/missing",
        404,
        json!({"error": "not found"}),
    )
    .await;

    let request = ModifyOrderRequest {
        limit_price: Some(dec!(160)),
        ..Default::default()
    };

    let err = adapter.modify_order("missing", &request).await.unwrap_err();
    assert!(
        matches!(err, GatewayError::OrderNotFound { .. }),
        "Expected OrderNotFound, got: {err:?}"
    );
}

#[tokio::test]
async fn modify_order_preserves_unmodified_fields() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_modify_sequence(
        &server,
        engine_order_json(&json!({
            "order_type": "limit",
            "price": "150",
            "symbol": "TSLA",
            "side": "sell",
            "quantity": "20",
            "client_order_id": "my-client-id"
        })),
        engine_order_handle_json(&json!({"id": "new-order-456"})),
        engine_order_json(&json!({
            "id": "new-order-456",
            "order_type": "limit",
            "price": "150",
            "symbol": "TSLA",
            "side": "sell",
            "quantity": "5",
            "client_order_id": "my-client-id"
        })),
    )
    .await;

    // Only modify quantity — everything else should be preserved from original
    let request = ModifyOrderRequest {
        quantity: Some(dec!(5)),
        ..Default::default()
    };

    let result = adapter
        .modify_order("order-abc-123", &request)
        .await
        .unwrap();
    assert_eq!(result.order.id, "new-order-456");
    assert_eq!(result.order.symbol, "TSLA");
    assert_eq!(result.order.side, Side::Sell);
    assert_eq!(result.order.order_type, OrderType::Limit);
    assert_eq!(result.order.limit_price, Some(dec!(150)));
    assert_eq!(result.order.quantity, dec!(5));
    assert_eq!(
        result.order.client_order_id.as_deref(),
        Some("my-client-id")
    );
    assert_eq!(result.previous_order_id, Some("order-abc-123".to_string()));
}

#[tokio::test]
async fn modify_order_partially_filled_modifiable() {
    let (server, base_url) = start_mock_server().await;
    let adapter = test_adapter(&base_url);

    mount_modify_sequence(
        &server,
        engine_order_json(&json!({
            "order_type": "limit",
            "price": "150",
            "quantity": "10",
            "filled_quantity": "5",
            "status": "open"
        })),
        engine_order_handle_json(&json!({"id": "new-order-456"})),
        engine_order_json(&json!({
            "id": "new-order-456",
            "order_type": "limit",
            "price": "155"
        })),
    )
    .await;

    let request = ModifyOrderRequest {
        limit_price: Some(dec!(155)),
        ..Default::default()
    };

    let result = adapter
        .modify_order("order-abc-123", &request)
        .await
        .unwrap();
    assert_eq!(result.order.id, "new-order-456");
    assert_eq!(result.previous_order_id, Some("order-abc-123".to_string()));
}
