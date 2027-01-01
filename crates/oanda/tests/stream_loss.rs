//! What a strategy is told when an Oanda stream is lost, and when it comes back.
//!
//! The real provider runs behind the real `ProviderRegistry`, against a local
//! server whose streams stay open until the test drops or refuses them.

mod helpers;

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures_util::{StreamExt, stream};
use helpers::oanda_order_json;
use serde_json::{Value, json};
use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::config::ReconnectionConfig;
use tektii_gateway_core::correlation::CorrelationStore;
use tektii_gateway_core::models::TradingPlatform;
use tektii_gateway_core::subscription::filter::SubscriptionFilter;
use tektii_gateway_core::websocket::connection::{WsConnection, WsConnectionManager};
use tektii_gateway_core::websocket::messages::{
    ConnectionEventType, DataStalenessEventType, OrderEventType, WsMessage,
};
use tektii_gateway_core::websocket::provider::{ProviderConfig, WebSocketProvider};
use tektii_gateway_core::websocket::registry::ProviderRegistry;
use tektii_gateway_oanda::{OandaAdapter, OandaCredentials, OandaWebSocketProvider};
use tokio::sync::{Notify, broadcast, mpsc};
use tokio_util::sync::CancellationToken;

const PLATFORM: TradingPlatform = TradingPlatform::OandaPractice;
const SYMBOL: &str = "EUR_USD";
const PRICE_LINE: &str = concat!(
    r#"{"type":"PRICE","instrument":"EUR_USD","time":"2024-01-15T10:30:00.000000000Z","#,
    r#""bids":[{"price":"1.10000","liquidity":1000000}],"#,
    r#""asks":[{"price":"1.10010","liquidity":1000000}]}"#,
    "\n"
);
const HEARTBEAT_LINE: &str =
    "{\"type\":\"HEARTBEAT\",\"time\":\"2024-01-15T10:30:00.000000000Z\"}\n";

/// One stream endpoint: the status it answers with, and a way to cut it.
struct Endpoint {
    first_line: &'static str,
    status: AtomicU16,
    cut: Notify,
}

impl Endpoint {
    fn new(first_line: &'static str) -> Arc<Self> {
        Arc::new(Self {
            first_line,
            status: AtomicU16::new(200),
            cut: Notify::new(),
        })
    }

    fn answer_with(&self, status: u16) {
        self.status.store(status, Ordering::SeqCst);
    }

    /// End the open stream.
    fn cut(&self) {
        self.cut.notify_waiters();
    }
}

async fn serve(State(endpoint): State<Arc<Endpoint>>) -> Response {
    let status = StatusCode::from_u16(endpoint.status.load(Ordering::SeqCst)).unwrap();
    if status != StatusCode::OK {
        return status.into_response();
    }
    let first = Ok::<_, Infallible>(Bytes::from_static(endpoint.first_line.as_bytes()));
    let until_cut = stream::once(async move {
        endpoint.cut.notified().await;
        Ok(Bytes::new())
    });
    Body::from_stream(stream::iter([first]).chain(until_cut)).into_response()
}

/// The account over REST: one order, open until `filled` is set. The next `refusals`
/// requests for its positions are refused, and the next for its fill if `fill_refused`.
fn account(
    filled: &Arc<AtomicBool>,
    refusals: &Arc<AtomicU16>,
    fill_refused: &Arc<AtomicBool>,
) -> Router {
    let order = |filled: bool| {
        let state = if filled { "FILLED" } else { "PENDING" };
        oanda_order_json(&json!({"state": state, "fillingTransactionID": "456"}))
    };
    let (listed, looked_up) = (Arc::clone(filled), Arc::clone(filled));
    let refusals = Arc::clone(refusals);
    let fill_refused = Arc::clone(fill_refused);
    let fill = json!({
        "id": "456",
        "type": "ORDER_FILL",
        "orderID": "123",
        "instrument": SYMBOL,
        "units": "10000",
        "price": "1.09990",
        "tradeOpened": {"tradeID": "801"},
    });
    let answer = |body: Value| get(move || async move { Json(body) });
    Router::new()
        .route(
            "/orders",
            get(move || async move {
                let filled = listed.load(Ordering::SeqCst);
                let open = if filled { vec![] } else { vec![order(false)] };
                Json(json!({"orders": open}))
            }),
        )
        .route(
            "/orders/123",
            get(move || async move {
                Json(json!({"order": order(looked_up.load(Ordering::SeqCst))}))
            }),
        )
        .route(
            "/transactions/456",
            get(move || async move {
                if fill_refused.swap(false, Ordering::SeqCst) {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                Json(json!({"transaction": fill})).into_response()
            }),
        )
        .route(
            "/openPositions",
            get(move || async move {
                let one_less = |left: u16| left.checked_sub(1);
                let refused =
                    refusals.fetch_update(Ordering::SeqCst, Ordering::SeqCst, one_less);
                match refused {
                    Ok(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                    Err(_) => Json(json!({"positions": []})).into_response(),
                }
            }),
        )
        .route("/openTrades", answer(json!({"trades": []})))
}

struct Gateway {
    /// Set when the open order fills.
    filled: Arc<AtomicBool>,
    refusals: Arc<AtomicU16>,
    fill_refused: Arc<AtomicBool>,
    prices: Arc<Endpoint>,
    transactions: Arc<Endpoint>,
    registry: Arc<ProviderRegistry>,
    strategy: mpsc::Receiver<(WsMessage, Option<String>)>,
}

impl Gateway {
    /// Connect a strategy and the provider, with each stream answering `prices` or
    /// `transactions`.
    async fn start(prices: u16, transactions: u16) -> Self {
        let price_endpoint = Endpoint::new(PRICE_LINE);
        price_endpoint.answer_with(prices);
        let transaction_endpoint = Endpoint::new(HEARTBEAT_LINE);
        transaction_endpoint.answer_with(transactions);
        let filled = Arc::new(AtomicBool::new(false));
        let refusals = Arc::new(AtomicU16::new(0));
        let fill_refused = Arc::new(AtomicBool::new(false));
        let app = Router::new()
            .nest(
                "/v3/accounts/acc",
                account(&filled, &refusals, &fill_refused),
            )
            .route(
                "/v3/accounts/acc/pricing/stream",
                get(serve).with_state(Arc::clone(&price_endpoint)),
            )
            .route(
                "/v3/accounts/acc/transactions/stream",
                get(serve).with_state(Arc::clone(&transaction_endpoint)),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let manager = Arc::new(WsConnectionManager::new());
        let registry = Arc::new(ProviderRegistry::new(
            Arc::clone(&manager),
            SubscriptionFilter::new(&[]),
            CancellationToken::new(),
            ReconnectionConfig {
                initial_backoff: Duration::from_millis(1),
                ..ReconnectionConfig::default()
            },
            Arc::new(CorrelationStore::new()),
        ));
        let (tx, strategy) = mpsc::channel(1024);
        let connection = WsConnection::new(tx, "127.0.0.1:9999".parse().unwrap());
        let id = connection.id;
        manager.add_connection(connection).await;
        registry.register_strategy_connection(id).await;

        let credentials = OandaCredentials::new("test-token", "acc")
            .with_rest_url(&url)
            .with_stream_url(&url);
        let adapter =
            Arc::new(OandaAdapter::new(&credentials, broadcast::channel(16).0, PLATFORM).unwrap());
        let router = adapter.event_router();
        registry
            .register_event_router(PLATFORM, router, adapter as Arc<dyn TradingAdapter>)
            .await
            .unwrap();
        let provider = OandaWebSocketProvider::new(&credentials, PLATFORM);
        let symbols = vec![SYMBOL.to_string()];
        let event_types = vec!["quote".to_string()];
        let events = provider
            .connect(ProviderConfig {
                platform: PLATFORM,
                symbols: symbols.clone(),
                event_types: event_types.clone(),
                credentials: None,
                tektii_params: None,
            })
            .await
            .unwrap();
        registry
            .register_provider(PLATFORM, Box::new(provider), events, symbols, event_types)
            .await
            .unwrap();

        Self {
            filled,
            refusals,
            fill_refused,
            prices: price_endpoint,
            transactions: transaction_endpoint,
            registry,
            strategy,
        }
    }

    /// The next message, named as it would be on the wire.
    async fn next(&mut self) -> &'static str {
        let (message, _) = tokio::time::timeout(Duration::from_secs(5), self.strategy.recv())
            .await
            .expect("the strategy should be told, but nothing arrived")
            .expect("strategy channel open");
        match message {
            WsMessage::QuoteData { .. } => "QUOTE",
            WsMessage::Order {
                event: OrderEventType::OrderFilled,
                ..
            } => "ORDER_FILLED",
            WsMessage::Error { .. } => "ERROR",
            WsMessage::Connection { event, .. } => match event {
                ConnectionEventType::BrokerDisconnected => "BROKER_DISCONNECTED",
                ConnectionEventType::BrokerReconnected => "BROKER_RECONNECTED",
                ConnectionEventType::BrokerConnectionFailed => "BROKER_CONNECTION_FAILED",
                other => panic!("unexpected connection event {other:?}"),
            },
            WsMessage::DataStaleness { event, symbols, .. } => {
                assert_eq!(symbols, [SYMBOL]);
                match event {
                    DataStalenessEventType::Stale => "STALE",
                    DataStalenessEventType::Fresh => "FRESH",
                }
            }
            other => panic!("unexpected message {other:?}"),
        }
    }

    async fn stale(&self) -> Vec<String> {
        self.registry.get_staleness(PLATFORM).await.unwrap()
    }

    /// Wait until both streams are open: the first quote is in, and the transaction
    /// stream has had time to connect.
    async fn settle(&mut self) {
        assert_eq!(self.next().await, "QUOTE");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test]
async fn a_lost_price_stream_is_reported_and_so_is_its_return() {
    let mut gateway = Gateway::start(200, 200).await;
    gateway.settle().await;

    gateway.prices.cut();

    assert_eq!(gateway.next().await, "BROKER_DISCONNECTED");
    assert_eq!(gateway.next().await, "STALE");
    assert_eq!(gateway.stale().await, [SYMBOL]);

    assert_eq!(gateway.next().await, "BROKER_RECONNECTED");
    assert_eq!(gateway.next().await, "FRESH");
    assert_eq!(gateway.next().await, "QUOTE");
    assert!(gateway.stale().await.is_empty());
}

#[tokio::test]
async fn a_refused_price_stream_is_reported_as_failed_for_good() {
    let mut gateway = Gateway::start(401, 200).await;

    assert_eq!(gateway.next().await, "BROKER_DISCONNECTED");
    assert_eq!(gateway.next().await, "BROKER_CONNECTION_FAILED");
    assert_eq!(gateway.next().await, "STALE");
    assert_eq!(gateway.stale().await, [SYMBOL]);
}

#[tokio::test]
async fn a_lost_transaction_stream_is_reported_without_calling_prices_stale() {
    let mut gateway = Gateway::start(200, 200).await;
    gateway.settle().await;

    gateway.transactions.cut();

    assert_eq!(gateway.next().await, "BROKER_DISCONNECTED");
    assert_eq!(gateway.next().await, "BROKER_RECONNECTED");
    assert!(gateway.stale().await.is_empty());
}

#[tokio::test]
async fn a_fill_missed_while_the_transaction_stream_was_down_is_reported_before_its_return() {
    let mut gateway = Gateway::start(200, 200).await;
    gateway.settle().await;

    gateway.transactions.cut();
    gateway.filled.store(true, Ordering::SeqCst);

    assert_eq!(gateway.next().await, "BROKER_DISCONNECTED");
    assert_eq!(gateway.next().await, "ORDER_FILLED");
    assert_eq!(gateway.next().await, "BROKER_RECONNECTED");
}

/// The adapter's circuit breaker opens at three failures, stops all trading, and needs a
/// manual reset. Trying one lookup again and again must not open it.
#[tokio::test]
async fn a_lookup_that_oanda_keeps_refusing_does_not_open_the_circuit_breaker() {
    let mut gateway = Gateway::start(200, 200).await;
    gateway.settle().await;
    gateway.refusals.store(5, Ordering::SeqCst);

    gateway.transactions.cut();
    gateway.filled.store(true, Ordering::SeqCst);

    assert_eq!(gateway.next().await, "BROKER_DISCONNECTED");
    assert_eq!(gateway.next().await, "ORDER_FILLED");
    assert_eq!(gateway.next().await, "BROKER_RECONNECTED");
}

#[tokio::test]
async fn a_fill_that_oanda_did_not_give_at_first_is_found_by_the_next_try() {
    let mut gateway = Gateway::start(200, 200).await;
    gateway.settle().await;
    gateway.refusals.store(1, Ordering::SeqCst);
    gateway.fill_refused.store(true, Ordering::SeqCst);

    gateway.transactions.cut();
    gateway.filled.store(true, Ordering::SeqCst);

    assert_eq!(gateway.next().await, "BROKER_DISCONNECTED");
    assert_eq!(gateway.next().await, "ERROR");
    assert_eq!(gateway.next().await, "ORDER_FILLED");
    assert_eq!(gateway.next().await, "BROKER_RECONNECTED");
}

#[tokio::test]
async fn a_refused_transaction_stream_is_reported_as_failed_for_good() {
    let mut gateway = Gateway::start(200, 403).await;

    let mut told = Vec::new();
    for _ in 0..3 {
        told.push(gateway.next().await);
    }
    told.retain(|message| *message != "QUOTE");

    assert_eq!(told, ["BROKER_DISCONNECTED", "BROKER_CONNECTION_FAILED"]);
    assert!(gateway.stale().await.is_empty());
}

#[tokio::test]
async fn the_reconnect_delay_starts_again_after_each_successful_connection() {
    let mut gateway = Gateway::start(200, 200).await;
    gateway.settle().await;

    for loss in 1..=2 {
        gateway.prices.cut();
        assert_eq!(gateway.next().await, "BROKER_DISCONNECTED");
        let lost = Instant::now();
        assert_eq!(gateway.next().await, "STALE");
        assert_eq!(gateway.next().await, "BROKER_RECONNECTED");
        let delay = lost.elapsed();
        assert!(
            delay < Duration::from_millis(1800),
            "loss {loss} took {delay:?} to recover from; the first delay is 1s, the next 2s"
        );
        assert_eq!(gateway.next().await, "FRESH");
        assert_eq!(gateway.next().await, "QUOTE");
    }
}
