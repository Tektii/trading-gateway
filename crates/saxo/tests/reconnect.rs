//! A Saxo stream that ends comes back, with everything it was sending.
//!
//! The gateway reconnects a provider once its event stream has ended, so whatever
//! breaks the connection must end that stream, and `reconnect` must open one that
//! carries prices and order events again.

mod helpers;

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use helpers::{
    frame, saxo_balance_json, saxo_client_json, saxo_instruments_json, test_adapter,
    test_credentials,
};
use serde_json::{Value, json};
use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::models::TradingPlatform;
use tektii_gateway_core::websocket::error::WebSocketError;
use tektii_gateway_core::websocket::messages::WsMessage;
use tektii_gateway_core::websocket::provider::{EventStream, ProviderConfig, WebSocketProvider};
use tektii_gateway_saxo::{SaxoCredentials, SaxoWebSocketProvider};
use tektii_gateway_test_support::wiremock_helpers::{mount_json, start_mock_server};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const INSTRUMENTS: &str = "/ref/v1/instruments";
const PRICES: &str = "/trade/v1/infoprices/subscriptions";
const ACTIVITIES: &str = "/ens/v1/activities/subscriptions";
const TIMEOUT: Duration = Duration::from_secs(3);

type Socket = WebSocketStream<TcpStream>;

/// Saxo's side: its REST API, and the streaming connections it accepts.
struct Saxo {
    rest: MockServer,
    listener: TcpListener,
}

impl Saxo {
    async fn start() -> Self {
        let rest = MockServer::start().await;
        let instruments =
            saxo_instruments_json(&[(21, "FxSpot", "EURUSD"), (31, "FxSpot", "GBPUSD")]);
        mount_json(&rest, "GET", INSTRUMENTS, 200, instruments).await;
        Self::on(rest).await
    }

    /// With the instruments that `rest` already lists.
    async fn on(rest: MockServer) -> Self {
        mount_json(&rest, "GET", "/port/v1/clients/me", 200, saxo_client_json()).await;
        let price = json!({
            "ContextId": "", "ReferenceId": "", "InactivityTimeout": 30, "RefreshRate": 1000,
            "State": "Active", "Snapshot": {"Quote": {"Bid": 1.1, "Ask": 1.2}}
        });
        mount_json(&rest, "POST", PRICES, 201, price).await;
        mount_json(
            &rest,
            "POST",
            ACTIVITIES,
            201,
            json!({"Snapshot": {"Data": []}}),
        )
        .await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        Self { rest, listener }
    }

    fn credentials(&self) -> SaxoCredentials {
        SaxoCredentials {
            ws_url: Some(format!("ws://{}", self.listener.local_addr().unwrap())),
            ..test_credentials(&self.rest.uri(), false)
        }
    }

    fn provider(&self) -> SaxoWebSocketProvider {
        SaxoWebSocketProvider::new(&self.credentials(), TradingPlatform::SaxoSim).unwrap()
    }

    async fn accept(&self) -> Socket {
        let (tcp, _) = self.listener.accept().await.unwrap();
        tokio_tungstenite::accept_async(tcp).await.unwrap()
    }

    async fn connect(&self, provider: &SaxoWebSocketProvider) -> (EventStream, Socket) {
        let (events, socket) = tokio::join!(provider.connect(config()), self.accept());
        (events.unwrap(), socket)
    }

    async fn reconnect(
        &self,
        provider: &SaxoWebSocketProvider,
    ) -> (Result<EventStream, WebSocketError>, Socket) {
        tokio::join!(provider.reconnect(), self.accept())
    }

    /// The subscriptions asked for so far on `path`: the connection and instrument of each.
    async fn asked(&self, path: &str) -> Vec<(String, u64)> {
        let requests = self.rest.received_requests().await.unwrap();
        requests
            .iter()
            .filter(|r| r.url.path() == path)
            .map(|r| {
                let body: Value = r.body_json().unwrap();
                let uic = body["Arguments"]["Uic"].as_u64().unwrap_or_default();
                (body["ContextId"].as_str().unwrap().to_string(), uic)
            })
            .collect()
    }
}

fn config() -> ProviderConfig {
    ProviderConfig {
        platform: TradingPlatform::SaxoSim,
        symbols: vec!["EURUSD:FxSpot".to_string()],
        event_types: Vec::new(),
        credentials: None,
        tektii_params: None,
    }
}

async fn send(socket: &mut Socket, reference_id: &str, payload: &Value) {
    let message = Message::binary(frame(reference_id, payload));
    socket.send(message).await.unwrap();
}

/// Read what is left of a stream that should have ended.
async fn assert_ended(events: &mut EventStream) {
    timeout(TIMEOUT, async { while events.recv().await.is_some() {} })
        .await
        .expect("the stream did not end, so the gateway never reconnects it");
}

/// A price and an order event sent by Saxo reach the gateway.
async fn assert_live(events: &mut EventStream, socket: &mut Socket) {
    let price = json!({"Quote": {"Bid": 1.15}});
    send(socket, "price_eurusd_fxspot", &price).await;
    let cancelled = json!([{
        "Amount": 1000.0, "AssetType": "FxSpot", "BuySell": "Buy", "OrderId": "1",
        "OrderType": "Limit", "Price": 1.0, "Status": "Cancelled", "SubStatus": "Confirmed",
        "Uic": 21
    }]);
    send(socket, "orders_account", &cancelled).await;

    for wanted in ["price", "order"] {
        let event = timeout(TIMEOUT, events.recv())
            .await
            .unwrap_or_else(|_| panic!("no {wanted}"))
            .unwrap_or_else(|| panic!("the stream ended before the {wanted}"));
        match (wanted, event.msg) {
            ("price", WsMessage::QuoteData { .. }) | ("order", WsMessage::Order { .. }) => {}
            (_, other) => panic!("expected the {wanted}, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn prices_and_order_events_carry_on_after_each_dropped_connection() {
    let saxo = Saxo::start().await;
    let provider = saxo.provider();
    let (mut events, mut socket) = saxo.connect(&provider).await;
    assert_live(&mut events, &mut socket).await;

    for _ in 0..2 {
        drop(socket);
        assert_ended(&mut events).await;

        let (reconnected, new_socket) = saxo.reconnect(&provider).await;
        (events, socket) = (reconnected.unwrap(), new_socket);
        assert_live(&mut events, &mut socket).await;
    }

    let prices = saxo.asked(PRICES).await;
    let orders = saxo.asked(ACTIVITIES).await;
    assert_eq!((prices.len(), orders.len()), (3, 3));
    for (price, order) in prices.iter().zip(&orders) {
        assert_eq!(price.0, order.0, "asked for on different connections");
    }
    assert_ne!(
        prices[0].0, prices[1].0,
        "Saxo refuses a connection id used before"
    );
    assert_ne!(
        prices[1].0, prices[2].0,
        "Saxo refuses a connection id used before"
    );
}

/// Loading the instruments again takes seconds in which the strategy hears of no fill.
#[tokio::test]
async fn a_cfd_has_prices_again_after_a_drop_without_its_instruments_loaded_again() {
    let (rest, base_url) = start_mock_server().await;
    let adapter = Arc::new(test_adapter(&rest, &base_url).await);
    let saxo = Saxo::on(rest).await;
    let provider = saxo.provider().with_adapter(adapter);
    let config = ProviderConfig {
        symbols: vec!["US500:CfdOnIndex".to_string()],
        ..config()
    };

    let (events, socket) = tokio::join!(provider.connect(config), saxo.accept());
    let mut events = events.unwrap();
    drop(socket);
    assert_ended(&mut events).await;
    let (events, _socket) = saxo.reconnect(&provider).await;
    let _events = events.unwrap();

    let uics: Vec<u64> = saxo.asked(PRICES).await.iter().map(|p| p.1).collect();
    assert_eq!(uics, [101, 101]);
    let requests = saxo.rest.received_requests().await.unwrap();
    let loads = requests.iter().filter(|r| r.url.path() == INSTRUMENTS);
    assert_eq!(loads.count(), 4, "one for each asset type, by the adapter");
}

/// Saxo allows two order subscriptions, and counts one for about a minute after its
/// connection dropped. Left there, the third connection in that time has none.
#[tokio::test]
async fn the_order_subscription_of_a_dropped_connection_is_deleted_before_the_next() {
    let saxo = Saxo::start().await;
    let provider = saxo.provider();
    let (mut events, socket) = saxo.connect(&provider).await;
    drop(socket);
    assert_ended(&mut events).await;

    let (events, _socket) = saxo.reconnect(&provider).await;
    let _events = events.unwrap();

    let first = &saxo.asked(ACTIVITIES).await[0].0;
    let requests = saxo.rest.received_requests().await.unwrap();
    let requests: Vec<_> = requests
        .iter()
        .filter(|r| r.url.path().starts_with(ACTIVITIES))
        .map(|r| (r.method.as_str(), r.url.path().to_string()))
        .collect();
    assert_eq!(
        requests,
        [
            ("POST", ACTIVITIES.to_string()),
            ("DELETE", format!("{ACTIVITIES}/{first}/orders_account")),
            ("POST", ACTIVITIES.to_string()),
        ]
    );
}

/// Saxo asks for these with the connection still up. Unanswered, it sends nothing more.
#[tokio::test]
async fn a_reset_or_a_disconnect_from_saxo_ends_the_stream() {
    for control in ["_resetsubscriptions", "_disconnect"] {
        let saxo = Saxo::start().await;
        let provider = saxo.provider();
        let (mut events, mut socket) = saxo.connect(&provider).await;

        let payload = json!([{"ReferenceId": control, "TargetReferenceIds": []}]);
        send(&mut socket, control, &payload).await;
        assert_ended(&mut events).await;

        let (events, mut socket) = saxo.reconnect(&provider).await;
        assert_live(&mut events.unwrap(), &mut socket).await;
    }
}

/// A trailing stop asks for the prices it follows after the stream has started.
#[tokio::test]
async fn a_symbol_added_later_is_subscribed_again_and_a_removed_one_is_not() {
    let saxo = Saxo::start().await;
    let provider = saxo.provider();
    let (mut events, socket) = saxo.connect(&provider).await;
    let gbpusd = vec!["GBPUSD:FxSpot".to_string()];
    provider.subscribe(gbpusd, Vec::new()).await.unwrap();
    provider.unsubscribe(config().symbols).await.unwrap();
    drop(socket);
    assert_ended(&mut events).await;

    let (events, _socket) = saxo.reconnect(&provider).await;
    let _events = events.unwrap();

    let uics: Vec<u64> = saxo.asked(PRICES).await.iter().map(|p| p.1).collect();
    assert_eq!(uics, [21, 31, 31]);
}

/// Reported as a success, it would tell the strategy that the broker is back when
/// its fills are not arriving.
#[tokio::test]
async fn a_reconnect_without_order_events_fails() {
    let saxo = Saxo::start().await;
    let provider = saxo.provider();
    let (mut events, socket) = saxo.connect(&provider).await;
    drop(socket);
    assert_ended(&mut events).await;
    Mock::given(method("POST"))
        .and(path(ACTIVITIES))
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&saxo.rest)
        .await;

    let (failed, mut socket) = saxo.reconnect(&provider).await;
    assert!(failed.is_err(), "reconnected with no order events");
    let left = timeout(TIMEOUT, socket.next()).await;
    assert!(
        !matches!(left, Err(_) | Ok(Some(Ok(_)))),
        "left open: {left:?}"
    );

    let (events, mut socket) = saxo.reconnect(&provider).await;
    assert_live(&mut events.unwrap(), &mut socket).await;
}

/// Saxo accepts a refresh token once. With a copy each, whichever of the adapter and
/// the stream refreshed second would be locked out.
#[tokio::test]
async fn the_stream_and_the_adapter_refresh_the_token_together() {
    let (rest, base_url) = start_mock_server().await;
    let adapter = Arc::new(test_adapter(&rest, &base_url).await);
    rest.reset().await;
    Mock::given(method("POST"))
        .and(path("/connect/token"))
        .and(body_string_contains("refresh_token=test-refresh-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "second-token", "refresh_token": "second-refresh-token",
            "token_type": "Bearer", "expires_in": 1200
        })))
        .up_to_n_times(1)
        .mount(&rest)
        .await;
    for (url, body) in [
        ("/port/v1/balances/me", saxo_balance_json()),
        (ACTIVITIES, json!({"Snapshot": {"Data": []}})),
    ] {
        Mock::given(path(url))
            .and(header("Authorization", "Bearer second-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&rest)
            .await;
        Mock::given(path(url))
            .respond_with(ResponseTemplate::new(401))
            .with_priority(9)
            .mount(&rest)
            .await;
    }
    let saxo = Saxo {
        rest,
        listener: TcpListener::bind("127.0.0.1:0").await.unwrap(),
    };
    let provider = saxo.provider().with_adapter(adapter.clone());

    adapter.get_account().await.expect("the adapter refreshed");

    timeout(TIMEOUT, saxo.connect(&provider))
        .await
        .expect("the stream could not get a token");

    let requests = saxo.rest.received_requests().await.unwrap();
    let asked = requests.iter().find(|r| r.url.path() == ACTIVITIES);
    assert_eq!(
        asked.unwrap().headers["Authorization"],
        "Bearer second-token"
    );
}

/// A 24-hour token from Saxo's developer portal comes with no refresh token.
#[tokio::test]
async fn a_stream_with_no_refresh_token_comes_back_after_20_minutes() {
    let saxo = Saxo::start().await;
    let credentials = SaxoCredentials {
        refresh_token: None,
        ..saxo.credentials()
    };
    let provider = SaxoWebSocketProvider::new(&credentials, TradingPlatform::SaxoSim).unwrap();
    let (mut events, socket) = saxo.connect(&provider).await;

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(20 * 60)).await;
    tokio::time::resume();
    drop(socket);
    assert_ended(&mut events).await;

    let (events, socket) = tokio::join!(provider.reconnect(), timeout(TIMEOUT, saxo.accept()));
    let mut events = events.expect("the stream did not come back");
    assert_live(&mut events, &mut socket.unwrap()).await;
}
