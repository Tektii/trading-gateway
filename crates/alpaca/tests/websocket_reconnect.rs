//! What happens to one of Alpaca's two streams when the other is lost or refused.
//!
//! Alpaca sends prices and order updates over separate sockets. The gateway places
//! exits when it hears of a fill, so it opens the order socket whatever the strategy
//! subscribed to, and nothing that happens to prices may stop it. Losing the order
//! socket ends the provider's event stream, which is what makes the gateway reconnect
//! both.

#[allow(dead_code)]
mod helpers;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, Request, ResponseTemplate};

use helpers::{alpaca_order_json, alpaca_position_json, test_adapter};
use tektii_gateway_alpaca::AlpacaWebSocketProvider;
use tektii_gateway_core::config::ReconnectionConfig;
use tektii_gateway_core::correlation::CorrelationStore;
use tektii_gateway_core::events::router::EventRouter;
use tektii_gateway_core::exit_management::ExitHandler;
use tektii_gateway_core::models::{OrderHandle, OrderStatus, OrderType, TradingPlatform};
use tektii_gateway_core::state::StateManager;
use tektii_gateway_core::subscription::filter::SubscriptionFilter;
use tektii_gateway_core::websocket::connection::{WsConnection, WsConnectionManager};
use tektii_gateway_core::websocket::error::WebSocketError;
use tektii_gateway_core::websocket::messages::{ConnectionEventType, PositionEventType, WsMessage};
use tektii_gateway_core::websocket::provider::{Credentials, ProviderConfig, WebSocketProvider};
use tektii_gateway_core::websocket::registry::ProviderRegistry;
use tektii_gateway_test_support::mock_adapter::MockTradingAdapter;
use tektii_gateway_test_support::models::test_order_request;
use tektii_gateway_test_support::wiremock_helpers::{mount_json, start_mock_server};

const PLATFORM: TradingPlatform = TradingPlatform::AlpacaPaper;
const TIMEOUT: Duration = Duration::from_secs(5);

/// Attempts the provider makes to open one socket before it reports a failure.
const CONNECT_ATTEMPTS: usize = 5;

type Socket = WebSocketStream<TcpStream>;

/// The broker's end of both sockets, and what the gateway asked to receive.
struct AlpacaStreams {
    market: Socket,
    orders: Socket,
    subscription: Value,
}

/// Alpaca's side of the connection, driven step by step by the test.
struct AlpacaServer(TcpListener);

impl AlpacaServer {
    async fn start() -> Self {
        Self(TcpListener::bind("127.0.0.1:0").await.expect("bind"))
    }

    fn provider(&self) -> AlpacaWebSocketProvider {
        let addr = self.0.local_addr().expect("local addr");
        AlpacaWebSocketProvider::new("iex").with_base_url(format!("ws://{addr}"))
    }

    async fn accept(&self) -> Socket {
        let (tcp, _) = timeout(TIMEOUT, self.0.accept())
            .await
            .expect("the gateway opened no socket")
            .expect("accept");
        tokio_tungstenite::accept_async(tcp).await.expect("upgrade")
    }

    /// Accept a socket and read its login: `auth` for prices, `authenticate` for orders.
    async fn accept_login(&self) -> (Socket, Value) {
        let mut socket = self.accept().await;
        let action = recv_json(&mut socket).await["action"].take();
        (socket, action)
    }

    /// Accept the market data socket. Returns it with the gateway's subscription.
    async fn accept_market(&self) -> (Socket, Value) {
        let (market, action) = self.accept_login().await;
        assert_eq!(action, "auth");
        Self::admit_market(market).await
    }

    async fn admit_market(mut market: Socket) -> (Socket, Value) {
        send_json(
            &mut market,
            &json!([{"T": "success", "msg": "authenticated"}]),
        )
        .await;
        let subscription = recv_json(&mut market).await;
        assert_eq!(subscription["action"], "subscribe");
        (market, subscription)
    }

    async fn accept_orders(&self) -> Socket {
        let (orders, action) = self.accept_login().await;
        assert_eq!(action, "authenticate");
        Self::admit_orders(orders).await
    }

    async fn admit_orders(mut orders: Socket) -> Socket {
        send_binary_json(&mut orders, &authorization("authorized")).await;
        assert_eq!(recv_json(&mut orders).await["action"], "listen");
        send_binary_json(
            &mut orders,
            &json!({"stream": "listening", "data": {"streams": ["trade_updates"]}}),
        )
        .await;
        orders
    }

    async fn accept_both(&self) -> AlpacaStreams {
        let orders = self.accept_orders().await;
        let (market, subscription) = self.accept_market().await;
        AlpacaStreams {
            market,
            orders,
            subscription,
        }
    }

    /// Accept the order socket, turning away market data for as long as it takes.
    async fn accept_orders_refusing_market(&self) -> Socket {
        loop {
            let (socket, action) = self.accept_login().await;
            if action == "authenticate" {
                return Self::admit_orders(socket).await;
            }
            refuse_market(socket).await;
        }
    }

    async fn assert_no_more_sockets(&self) {
        assert!(
            timeout(Duration::from_millis(200), self.0.accept())
                .await
                .is_err(),
            "another socket was opened"
        );
    }

    /// Turn away every attempt to open the order socket, skipping the provider's
    /// real waits between them.
    async fn refuse_orders(&self) {
        for attempt in 1..=CONNECT_ATTEMPTS {
            drop(self.0.accept().await.expect("accept"));
            if attempt == 1 {
                tokio::time::pause();
            }
        }
        tokio::time::resume();
    }
}

async fn recv_json(socket: &mut Socket) -> Value {
    let message = timeout(TIMEOUT, socket.next())
        .await
        .expect("the gateway sent nothing")
        .expect("socket open")
        .expect("message");
    serde_json::from_str(message.to_text().expect("text")).expect("json")
}

async fn send_json(socket: &mut Socket, value: &Value) {
    socket
        .send(Message::text(value.to_string()))
        .await
        .expect("send");
}

/// Alpaca's order socket sends its JSON in binary frames.
async fn send_binary_json(socket: &mut Socket, value: &Value) {
    socket
        .send(Message::binary(value.to_string()))
        .await
        .expect("send");
}

fn authorization(status: &str) -> Value {
    json!({"stream": "authorization", "data": {"status": status, "action": "authenticate"}})
}

/// Answer as Alpaca does when the plan's one market data socket is in use.
async fn refuse_market(mut market: Socket) {
    send_json(
        &mut market,
        &json!([{"T": "error", "code": 406, "msg": "connection limit exceeded"}]),
    )
    .await;
}

/// The gateway let go of its end of this socket.
async fn assert_closed(socket: &mut Socket) {
    let ended = timeout(TIMEOUT, socket.next())
        .await
        .expect("the market data socket was left open");
    assert!(!matches!(ended, Some(Ok(_))), "unexpected {ended:?}");
}

fn config() -> ProviderConfig {
    ProviderConfig {
        platform: PLATFORM,
        symbols: vec!["AAPL".to_string()],
        event_types: ["quote", "candle_1m", "order_update"]
            .map(String::from)
            .to_vec(),
        credentials: Some(Credentials::new("key", "secret")),
        tektii_params: None,
    }
}

fn registry(connections: &Arc<WsConnectionManager>) -> Arc<ProviderRegistry> {
    Arc::new(ProviderRegistry::new(
        connections.clone(),
        SubscriptionFilter::new(&[]),
        CancellationToken::new(),
        ReconnectionConfig {
            initial_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(10),
            max_retry_duration: Duration::from_secs(5),
        },
        Arc::new(CorrelationStore::new()),
    ))
}

/// A gateway connected to Alpaca, with one strategy listening.
struct Gateway {
    registry: Arc<ProviderRegistry>,
    strategy: mpsc::Receiver<(WsMessage, Option<String>)>,
}

impl Gateway {
    async fn connect(server: &AlpacaServer) -> (Self, AlpacaStreams) {
        Self::connect_while(server, server.accept_both()).await
    }

    /// Connect while the broker does `accepting`.
    async fn connect_while<T>(
        server: &AlpacaServer,
        accepting: impl Future<Output = T>,
    ) -> (Self, T) {
        let provider = server.provider();
        let (stream, streams) = tokio::join!(provider.connect(config()), accepting);

        let connections = Arc::new(WsConnectionManager::new());
        let registry = registry(&connections);

        let (tx, strategy) = mpsc::channel(64);
        let connection = WsConnection::new(tx, "127.0.0.1:1".parse().unwrap());
        let id = connection.id;
        connections.add_connection(connection).await;
        registry.register_strategy_connection(id).await;

        registry
            .register_provider(
                PLATFORM,
                Box::new(provider),
                stream.expect("connect"),
                config().symbols,
                config().event_types,
            )
            .await
            .expect("register");

        (Self { registry, strategy }, streams)
    }

    /// Wait until the strategy receives a message that `wanted` picks out.
    async fn strategy_receives(&mut self, what: &str, wanted: impl Fn(&WsMessage) -> bool) {
        timeout(TIMEOUT, async {
            while let Some((message, _)) = self.strategy.recv().await {
                if wanted(&message) {
                    return;
                }
            }
            panic!("strategy channel closed");
        })
        .await
        .unwrap_or_else(|_| panic!("strategy never received {what}"));
    }

    /// Both streams work: a fill and a price sent by the broker reach the strategy.
    async fn assert_live(&mut self, streams: &mut AlpacaStreams) {
        self.strategy_receives("BROKER_RECONNECTED", |message| {
            matches!(
                message,
                WsMessage::Connection {
                    event: ConnectionEventType::BrokerReconnected,
                    ..
                }
            )
        })
        .await;

        self.assert_fill_arrives(&mut streams.orders).await;
        self.assert_price_arrives(&mut streams.market).await;
    }

    async fn assert_fill_arrives(&mut self, orders: &mut Socket) {
        send_json(
            orders,
            &json!({"stream": "trade_updates", "data": {"event": "fill", "order": {
                "id": "order-1", "symbol": "AAPL", "side": "buy", "type": "market",
                "qty": "1", "filled_qty": "1", "status": "filled", "time_in_force": "day",
            }}}),
        )
        .await;
        self.strategy_receives(
            "the fill",
            |message| matches!(message, WsMessage::Order { order, .. } if order.id == "order-1"),
        )
        .await;
    }

    async fn assert_price_arrives(&mut self, market: &mut Socket) {
        send_json(
            market,
            &json!([{"T": "q", "S": "AAPL", "bp": 150.0, "bs": 1.0, "ap": 151.0, "as": 1.0,
                     "t": "2026-01-02T15:00:00Z"}]),
        )
        .await;
        self.strategy_receives("the price", |message| {
            matches!(message, WsMessage::QuoteData { .. })
        })
        .await;
    }
}

async fn accept_reconnect(server: &AlpacaServer) -> AlpacaStreams {
    timeout(TIMEOUT, server.accept_both())
        .await
        .expect("the gateway never reconnected")
}

#[tokio::test]
async fn an_order_stream_the_broker_closes_is_reconnected() {
    let server = AlpacaServer::start().await;
    let (mut gateway, mut streams) = Gateway::connect(&server).await;

    streams.orders.close(None).await.expect("close");

    let mut reconnected = accept_reconnect(&server).await;
    gateway.assert_live(&mut reconnected).await;
}

#[tokio::test]
async fn an_order_stream_that_just_ends_is_reconnected() {
    let server = AlpacaServer::start().await;
    let (mut gateway, streams) = Gateway::connect(&server).await;

    drop(streams.orders);

    let mut reconnected = accept_reconnect(&server).await;
    gateway.assert_live(&mut reconnected).await;
}

/// The gateway places exits when it hears of a fill, so losing prices must not stop it
/// hearing of one.
#[tokio::test]
async fn a_lost_market_data_stream_is_reconnected_without_touching_the_order_stream() {
    let server = AlpacaServer::start().await;
    let (mut gateway, mut streams) = Gateway::connect(&server).await;

    drop(streams.market);
    let (market, action) = server.accept_login().await;
    assert_eq!(action, "auth");
    refuse_market(market).await;
    gateway.assert_fill_arrives(&mut streams.orders).await;

    streams.market = server.accept_market().await.0;
    gateway.assert_live(&mut streams).await;
}

#[tokio::test]
async fn prices_refused_at_startup_arrive_once_alpaca_allows_them() {
    let server = AlpacaServer::start().await;
    let (mut gateway, mut orders) =
        Gateway::connect_while(&server, server.accept_orders_refusing_market()).await;

    let (market, action) = server.accept_login().await;
    assert_eq!(action, "auth");
    refuse_market(market).await;
    gateway
        .strategy_receives("BROKER_DISCONNECTED", |message| {
            matches!(
                message,
                WsMessage::Connection {
                    event: ConnectionEventType::BrokerDisconnected,
                    ..
                }
            )
        })
        .await;
    gateway.assert_fill_arrives(&mut orders).await;

    let (mut market, _) = server.accept_market().await;
    gateway.assert_price_arrives(&mut market).await;
}

/// Sent on this connection, not only after the next reconnect.
#[tokio::test]
async fn a_symbol_added_during_the_market_data_login_is_subscribed() {
    let server = AlpacaServer::start().await;
    let provider = server.provider();
    let (_stream, (_orders, mut market)) = tokio::join!(provider.connect(config()), async {
        let orders = server.accept_orders().await;
        let (market, action) = server.accept_login().await;
        assert_eq!(action, "auth");
        let _ = provider
            .subscribe(vec!["MSFT".to_string()], vec!["quote".to_string()])
            .await;
        (orders, AlpacaServer::admit_market(market).await.0)
    });

    assert_eq!(
        recv_json(&mut market).await,
        json!({"action": "subscribe", "quotes": ["MSFT"]})
    );
}

/// Many Alpaca plans allow one market data socket, so the healthy one must be gone
/// by the time a reconnect starts, or its replacement may be refused.
#[tokio::test]
async fn the_surviving_stream_is_dropped_before_a_reconnect() {
    let server = AlpacaServer::start().await;
    let provider = server.provider();
    let (stream, mut streams) = tokio::join!(provider.connect(config()), server.accept_both());

    drop(streams.orders);

    let mut stream = stream.expect("connect");
    timeout(TIMEOUT, async { while stream.recv().await.is_some() {} })
        .await
        .expect("the event stream never ended");
    assert_closed(&mut streams.market).await;
}

/// The gateway subscribes to a symbol while running to track a trailing stop, and
/// asks only once. A reconnect that forgot it would leave the stop without prices.
#[tokio::test]
async fn a_symbol_added_while_running_is_subscribed_again() {
    let server = AlpacaServer::start().await;
    let (gateway, mut streams) = Gateway::connect(&server).await;
    let configured = streams.subscription.clone();

    gateway
        .registry
        .ensure_quote_subscription("MSFT")
        .await
        .expect("subscribe");
    let added = recv_json(&mut streams.market).await;
    assert_eq!(added, json!({"action": "subscribe", "quotes": ["MSFT"]}));

    drop(streams.orders);

    let mut reconnected = accept_reconnect(&server).await;
    assert_eq!(reconnected.subscription, configured);
    assert_eq!(
        recv_json(&mut reconnected.market).await,
        added,
        "only what was asked for: more could pass the plan's symbol limit"
    );
}

#[tokio::test]
async fn a_symbol_added_while_disconnected_is_subscribed_on_reconnect() {
    let server = AlpacaServer::start().await;
    let provider = server.provider();
    let (stream, streams) = tokio::join!(provider.connect(config()), server.accept_both());
    drop(streams);
    let mut stream = stream.expect("connect");
    while stream.recv().await.is_some() {}

    let subscribed = provider
        .subscribe(vec!["MSFT".to_string()], vec!["quote".to_string()])
        .await;
    assert!(subscribed.is_err(), "there is no socket to subscribe on");

    let (result, mut streams) = tokio::join!(provider.reconnect(), server.accept_both());
    let _stream = result.expect("reconnect");
    assert_eq!(
        recv_json(&mut streams.market).await,
        json!({"action": "subscribe", "quotes": ["MSFT"]})
    );
}

/// A provider whose first `connect` fails is never retried, so it reports success
/// with a stream that has already ended: that is what starts a reconnect.
#[tokio::test]
async fn an_order_stream_that_never_opens_at_startup_ends_the_event_stream() {
    let server = AlpacaServer::start().await;
    let provider = server.provider();

    let (stream, ()) = tokio::join!(provider.connect(config()), server.refuse_orders());

    let mut stream = stream.expect("connect");
    let ended = timeout(TIMEOUT, stream.recv())
        .await
        .expect("prices carried on with no order stream");
    assert!(ended.is_none(), "unexpected {ended:?}");
}

/// Reporting success here would reset the backoff and tell the strategy that the
/// broker is back when its fills are not arriving.
#[tokio::test]
async fn a_reconnect_without_the_order_stream_fails() {
    let server = AlpacaServer::start().await;
    let provider = server.provider();
    let (stream, streams) = tokio::join!(provider.connect(config()), server.accept_both());
    drop((stream, streams));

    let (result, ()) = tokio::join!(provider.reconnect(), server.refuse_orders());

    assert!(result.is_err(), "reconnected with no order stream");
    server.assert_no_more_sockets().await;
}

/// A socket that opens and drops before Alpaca accepts the login is a failed
/// attempt. Counted as a success, it would restart the backoff every time and the
/// gateway would never give up.
#[tokio::test]
async fn a_reconnect_fails_when_the_order_stream_drops_before_login() {
    let server = AlpacaServer::start().await;
    let provider = server.provider();
    let (stream, streams) = tokio::join!(provider.connect(config()), server.accept_both());
    drop((stream, streams));

    let (result, ()) = tokio::join!(provider.reconnect(), async {
        drop(server.accept().await);
    });

    assert!(
        result.is_err(),
        "reconnected before the order stream was up"
    );
}

#[tokio::test]
async fn a_rejected_order_stream_login_is_permanent() {
    let server = AlpacaServer::start().await;
    let provider = server.provider();
    let (stream, streams) = tokio::join!(provider.connect(config()), server.accept_both());
    drop((stream, streams));

    let (result, _orders) = tokio::join!(provider.reconnect(), async {
        let (mut orders, _) = server.accept_login().await;
        send_binary_json(&mut orders, &authorization("unauthorized")).await;
        orders
    });

    assert!(
        matches!(result, Err(WebSocketError::PermanentAuthError(_))),
        "retrying cannot fix rejected credentials"
    );
}

/// Fill a crypto entry that has a stop-loss, with the strategy subscribed to
/// `event_types` on it and no market data to be had, and check that the gateway
/// places the stop.
async fn assert_a_filled_crypto_entry_gets_its_stop(event_types: &[&str]) {
    const ENTRY: &str = "entry-1";
    let (rest, url) = start_mock_server().await;
    mount_json(&rest, "GET", "/v2/orders", 200, json!([])).await;
    let filled = Arc::new(AtomicBool::new(false));
    Mock::given(method("GET"))
        .and(path("/v2/positions"))
        .respond_with({
            let filled = filled.clone();
            move |_: &Request| {
                let held = filled.load(Ordering::SeqCst).then(|| {
                    let mut position = alpaca_position_json("BTCUSD");
                    position["qty"] = json!("1");
                    position
                });
                ResponseTemplate::new(200).set_body_json(Vec::from_iter(held))
            }
        })
        .mount(&rest)
        .await;
    Mock::given(method("POST"))
        .and(path("/v2/orders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(alpaca_order_json(
            &json!({"id": "stop-1", "symbol": "BTC/USD"}),
        )))
        .mount(&rest)
        .await;

    let adapter = Arc::new(test_adapter(&url));
    let mut entry = test_order_request();
    entry.symbol = "BTC/USD".to_string();
    entry.quantity = dec!(1);
    entry.stop_loss = Some(dec!(90000));
    adapter
        .exit_handler()
        .register(ENTRY, &entry)
        .expect("register the exit");
    let registry = registry(&Arc::new(WsConnectionManager::new()));
    registry
        .register_event_router(PLATFORM, adapter.event_router(), adapter)
        .await
        .expect("register router");

    let server = AlpacaServer::start().await;
    let provider = server.provider();
    let symbols: Vec<String> = event_types.iter().map(|_| entry.symbol.clone()).collect();
    let event_types: Vec<String> = event_types.iter().map(ToString::to_string).collect();
    let config = ProviderConfig {
        symbols: symbols.clone(),
        event_types: event_types.clone(),
        ..config()
    };
    let (stream, mut orders) = tokio::join!(
        provider.connect(config),
        server.accept_orders_refusing_market()
    );
    registry
        .register_provider(
            PLATFORM,
            Box::new(provider),
            stream.expect("connect"),
            symbols,
            event_types,
        )
        .await
        .expect("register");

    filled.store(true, Ordering::SeqCst);
    send_binary_json(
        &mut orders,
        &json!({"stream": "trade_updates", "data": {"event": "fill", "order": {
            "id": ENTRY, "symbol": "BTC/USD", "side": "buy", "type": "market",
            "qty": "1", "filled_qty": "1", "filled_avg_price": "100000",
            "status": "filled", "time_in_force": "gtc",
        }}}),
    )
    .await;

    let stop: Value = timeout(TIMEOUT, async {
        loop {
            let requests = rest.received_requests().await.expect("requests");
            if let Some(order) = requests.iter().find(|r| r.method.as_str() == "POST") {
                return order.body_json().expect("json");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the entry filled and no stop was placed");
    assert_eq!(stop["side"], "sell");
    assert_eq!(stop["stop_price"], "90000");
}

#[tokio::test]
async fn a_filled_crypto_entry_gets_its_stop_with_no_subscriptions() {
    assert_a_filled_crypto_entry_gets_its_stop(&[]).await;
}

#[tokio::test]
async fn a_filled_crypto_entry_gets_its_stop_with_only_quotes_subscribed() {
    assert_a_filled_crypto_entry_gets_its_stop(&["quote"]).await;
}

/// Alpaca takes its crypto fee from the coins bought, so selling all that is held sells
/// less than was bought. The position closes, and its stop goes, all the same.
#[tokio::test]
async fn selling_all_that_the_crypto_fee_left_closes_the_position() {
    use PositionEventType::{PositionClosed, PositionModified, PositionOpened};

    let placed = |id: &str| {
        Ok(OrderHandle {
            id: id.to_string(),
            client_order_id: None,
            correlation_id: None,
            status: OrderStatus::Open,
        })
    };
    let broker = Arc::new(
        MockTradingAdapter::new(PLATFORM)
            .with_submit_order_response(placed("stop-1"))
            .with_submit_order_response(placed("stop-2"))
            .with_submit_order_response(placed("stop-3")),
    );
    let exits = Arc::new(ExitHandler::with_defaults(PLATFORM));
    let (events, mut messages) = broadcast::channel(16);
    let router = Arc::new(EventRouter::new(
        Arc::new(StateManager::new()),
        exits.clone(),
        events,
        PLATFORM,
    ));
    let registry = registry(&Arc::new(WsConnectionManager::new()));
    registry
        .register_event_router(PLATFORM, router, broker.clone())
        .await
        .expect("register router");
    let server = AlpacaServer::start().await;
    let provider = server.provider();
    let (stream, mut streams) = tokio::join!(provider.connect(config()), server.accept_both());
    registry
        .register_provider(
            PLATFORM,
            Box::new(provider),
            stream.expect("connect"),
            config().symbols,
            config().event_types,
        )
        .await
        .expect("register");

    for entry_id in ["buy-1", "buy-2"] {
        let mut entry = test_order_request();
        entry.symbol = "BTC/USD".to_string();
        entry.quantity = dec!(2);
        entry.stop_loss = Some(dec!(90000));
        exits.register(entry_id, &entry).expect("register the exit");
    }

    let mut changes = Vec::new();
    for (id, side, ordered, filled, held) in [
        ("buy-1", "buy", "2", "2", "1.995"),
        ("sell-1", "sell", "1.995", "1.995", "0"),
        ("buy-2", "buy", "2", "1", "0.9975"),
        ("buy-2", "buy", "2", "2", "1.995"),
        ("sell-2", "sell", "1.995", "1.995", "0"),
    ] {
        let (event, status) = if filled == ordered {
            ("fill", "filled")
        } else {
            ("partial_fill", "partially_filled")
        };
        send_binary_json(
            &mut streams.orders,
            &json!({"stream": "trade_updates", "data": {
                "event": event, "position_qty": held, "order": {
                    "id": id, "symbol": "BTC/USD", "side": side, "type": "market",
                    "qty": ordered, "filled_qty": filled, "filled_avg_price": "100000",
                    "status": status, "time_in_force": "gtc",
                },
            }}),
        )
        .await;
        let change = timeout(TIMEOUT, async {
            loop {
                if let WsMessage::Position {
                    event, position, ..
                } = messages.recv().await.expect("message")
                {
                    return (event, position.quantity);
                }
            }
        })
        .await
        .expect("the fill changed no position");
        changes.push(change);
    }

    assert_eq!(
        changes,
        [
            (PositionOpened, dec!(1.995)),
            (PositionClosed, dec!(0)),
            (PositionOpened, dec!(0.9975)),
            (PositionModified, dec!(1.995)),
            (PositionClosed, dec!(0)),
        ]
    );
    let stops = broker.submitted_orders();
    let stops: Vec<_> = stops.iter().map(|o| (o.order_type, o.quantity)).collect();
    assert_eq!(
        stops,
        [dec!(1.995), dec!(0.9975), dec!(0.9975)].map(|quantity| (OrderType::Stop, quantity))
    );
    assert_eq!(broker.cancelled_orders(), ["stop-1", "stop-2", "stop-3"]);
}

/// Many Alpaca plans allow one market data socket, which another program may need.
#[tokio::test]
async fn no_market_data_socket_is_opened_when_only_order_events_are_wanted() {
    let server = AlpacaServer::start().await;
    let provider = server.provider();
    let config = ProviderConfig {
        event_types: vec!["order_update".to_string()],
        ..config()
    };

    let (stream, _orders) = tokio::join!(provider.connect(config), server.accept_orders());

    let _stream = stream.expect("connect");
    server.assert_no_more_sockets().await;
}

/// Subscriptions may name an account other than the one the gateway trades, for its
/// prices. The keys need not be good for its orders.
#[tokio::test]
async fn an_account_followed_only_for_prices_needs_no_order_stream() {
    let server = AlpacaServer::start().await;
    let provider = server.provider().with_orders_only_if_subscribed();
    let config = ProviderConfig {
        event_types: vec!["quote".to_string()],
        ..config()
    };

    let (stream, _market) = tokio::join!(provider.connect(config), server.accept_market());

    let _stream = stream.expect("connect");
    server.assert_no_more_sockets().await;
}
