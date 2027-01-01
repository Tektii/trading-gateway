//! Every engine order event passes through the `EventRouter` twice: once from the
//! provider and once from the registry. Seeing the same fill again is not a second
//! exit, and a real double exit must still be reported only once.

mod helpers;

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::config::ReconnectionConfig;
use tektii_gateway_core::correlation::CorrelationStore;
use tektii_gateway_core::events::router::EventRouter;
use tektii_gateway_core::exit_management::{ExitHandler, ExitHandling};
use tektii_gateway_core::models::TradingPlatform;
use tektii_gateway_core::state::StateManager;
use tektii_gateway_core::subscription::filter::SubscriptionFilter;
use tektii_gateway_core::websocket::connection::{WsConnection, WsConnectionManager};
use tektii_gateway_core::websocket::messages::{WsErrorCode, WsMessage};
use tektii_gateway_core::websocket::provider::WebSocketProvider;
use tektii_gateway_core::websocket::registry::ProviderRegistry;
use tektii_gateway_tektii::TektiiWebSocketProvider;
use tektii_gateway_test_support::mock_adapter::MockTradingAdapter;
use tektii_gateway_test_support::oco::double_exits_after_a_fill_during_the_submit;
use tektii_gateway_test_support::websocket::MockWsServer;
use tektii_gateway_test_support::wiremock_helpers::start_mock_server;
use tektii_protocol::rest::{OrderEventType, OrderStatus};
use tektii_protocol::websocket::ServerMessage;
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

const PLATFORM: TradingPlatform = TradingPlatform::Tektii;
/// How long the stream must stay silent before nothing more is expected.
const QUIET: Duration = Duration::from_millis(500);

fn fill_event(order_id: &str) -> String {
    let mut order = helpers::make_engine_order();
    order.id = order_id.to_string();
    order.status = OrderStatus::Filled;
    order.filled_quantity = order.quantity;
    serde_json::to_string(&ServerMessage::order(
        format!("event-{order_id}"),
        OrderEventType::Filled,
        order,
    ))
    .expect("serialize engine event")
}

/// The fills and double-exit alerts sent to the strategy, until it falls silent.
async fn receive(
    strategy: &mut mpsc::Receiver<(WsMessage, Option<String>)>,
) -> (Vec<String>, Vec<serde_json::Value>) {
    let (mut fills, mut alerts) = (Vec::new(), Vec::new());
    while let Ok(Some((message, _))) = tokio::time::timeout(QUIET, strategy.recv()).await {
        match message {
            WsMessage::Order { order, .. } => fills.push(order.id),
            WsMessage::Error { code, details, .. } => {
                assert_eq!(code, WsErrorCode::OcoDoubleExit);
                alerts.push(details.expect("alert carries details"));
            }
            other => panic!("unexpected message {other:?}"),
        }
    }
    (fills, alerts)
}

#[tokio::test]
async fn only_a_fill_of_the_second_leg_is_a_double_exit() {
    let (server, engine_tx, _engine_rx) = MockWsServer::start().await;
    let state = Arc::new(StateManager::new());
    // What the adapter does when each leg is submitted.
    state.add_to_oco_group("stop", "group-1");
    state.add_to_oco_group("target", "group-1");

    let exits: Arc<dyn ExitHandling> = Arc::new(ExitHandler::with_defaults(PLATFORM));
    let router = Arc::new(EventRouter::new(
        state,
        exits,
        broadcast::channel(64).0,
        PLATFORM,
    ));
    let provider = TektiiWebSocketProvider::new(
        server.url(),
        Arc::clone(&router),
        PLATFORM,
        CancellationToken::new(),
    );
    let connections = Arc::new(WsConnectionManager::new());
    let registry = ProviderRegistry::new(
        Arc::clone(&connections),
        SubscriptionFilter::new(&[]),
        CancellationToken::new(),
        ReconnectionConfig::default(),
        Arc::new(CorrelationStore::new()),
    );
    let adapter = Arc::new(MockTradingAdapter::new(PLATFORM));
    registry
        .register_event_router(
            PLATFORM,
            router,
            Arc::clone(&adapter) as Arc<dyn TradingAdapter>,
        )
        .await
        .expect("register router");
    let stream = provider
        .connect(helpers::minimal_provider_config())
        .await
        .expect("connect to engine");
    registry
        .register_provider(PLATFORM, Box::new(provider), stream, vec![], vec![])
        .await
        .expect("register provider");
    let (to_strategy, mut strategy) = mpsc::channel(64);
    let connection = WsConnection::new(to_strategy, "127.0.0.1:1".parse().expect("address"));
    let id = connections.add_connection(connection).await;
    registry.register_strategy_connection(id).await;

    engine_tx.send(fill_event("stop")).expect("engine is up");
    let (fills, alerts) = receive(&mut strategy).await;
    assert_eq!(fills, ["stop"]);
    assert!(alerts.is_empty(), "{alerts:?}");
    assert_eq!(adapter.cancelled_orders(), ["target"]);

    engine_tx.send(fill_event("target")).expect("engine is up");
    let (fills, alerts) = receive(&mut strategy).await;
    assert_eq!(fills, ["target"]);
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert_eq!(alerts[0]["first_fill"]["order_id"], "stop");
    assert_eq!(alerts[0]["second_fill"]["order_id"], "target");
    assert_eq!(adapter.cancelled_orders(), ["target"]);
}

/// The second leg joins the group only once the engine has answered its submit.
#[tokio::test]
async fn a_fill_during_the_submit_of_the_second_leg_counts_towards_a_double_exit() {
    let (server, base_url) = start_mock_server().await;
    for (id, delay) in [("stop", 0), ("target", 300)] {
        let handle = helpers::engine_order_handle_json(&json!({ "id": id }));
        let answer = ResponseTemplate::new(200).set_body_json(handle);
        Mock::given(method("POST"))
            .and(path("/api/v1/orders"))
            .respond_with(answer.set_delay(Duration::from_millis(delay)))
            .up_to_n_times(1)
            .mount(&server)
            .await;
    }
    let adapter = Arc::new(helpers::test_adapter(&base_url));
    let router = adapter.event_router();

    let alerts =
        double_exits_after_a_fill_during_the_submit(adapter, router, ["stop", "target"]).await;

    assert_eq!(alerts, 1);
}
