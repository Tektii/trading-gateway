//! Runs the built gateway binary with the Tektii provider against a loopback
//! stand-in engine and a raw WebSocket client playing the strategy.
//!
//! When the strategy acknowledges engine events without their ids, the
//! gateway must exit with status `76` before telling either peer the run is
//! ending: no `disconnecting` event and no close frame to the strategy, no
//! close frame to the engine. An orchestrator that records the first
//! container to exit then sees the gateway's status, not the strategy's.
//!
//! A stop by SIGTERM keeps the graceful sequence: the strategy is told
//! `disconnecting`, then receives a close frame, then the gateway exits `0`.

#![cfg(feature = "tektii")]

use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const TIME_LIMIT: Duration = Duration::from_secs(20);

/// Pause between an empty ACK and the next engine event, so the gateway has
/// counted the ACK before the next delivery (the condition counts at most one
/// empty ACK per fresh delivery).
const ACK_SETTLE: Duration = Duration::from_millis(200);

type StrategySocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// What one side of a connection to the gateway observed.
#[derive(Debug, Default)]
struct Observed {
    /// Text frames received, in order.
    texts: Vec<String>,
    /// Index into `texts` at which a close frame arrived (frames before it).
    close_at: Option<usize>,
}

impl Observed {
    fn disconnecting_at(&self) -> Option<usize> {
        self.texts.iter().position(|text| {
            let value: serde_json::Value = serde_json::from_str(text).expect("valid JSON frame");
            value["type"] == "connection" && value["event"] == "DISCONNECTING"
        })
    }
}

struct Gateway {
    child: Child,
    port: u16,
    stdout: JoinHandle<String>,
    stderr: JoinHandle<String>,
    _state_dir: tempfile::TempDir,
}

impl Gateway {
    /// Start the gateway binary with the Tektii provider, pointed at the
    /// stand-in engine on `engine_port`.
    async fn spawn(engine_port: u16) -> Self {
        let port = free_port().await;
        let state_dir = tempfile::tempdir().expect("temp dir");

        let mut child = Command::new(env!("CARGO_BIN_EXE_tektii-gateway"))
            .env_clear()
            .env("GATEWAY_PROVIDER", "tektii")
            .env(
                "TEKTII_ENGINE_URL",
                format!("http://127.0.0.1:{engine_port}"),
            )
            .env(
                "TEKTII_ENGINE_WS_URL",
                format!("ws://127.0.0.1:{engine_port}"),
            )
            .env("GATEWAY_HOST", "127.0.0.1")
            .env("GATEWAY_PORT", port.to_string())
            .env(
                "SUBSCRIPTIONS",
                r#"[{"platform":"tektii","instrument":"*","events":["*"]}]"#,
            )
            .env(
                "EXIT_STATE_FILE",
                state_dir.path().join("gateway-exit-state.json"),
            )
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("start gateway binary");

        let stdout = read_all(child.stdout.take().expect("piped stdout"));
        let stderr = read_all(child.stderr.take().expect("piped stderr"));

        Self {
            child,
            port,
            stdout,
            stderr,
            _state_dir: state_dir,
        }
    }

    /// Connect a raw WebSocket client as the strategy, retrying until the
    /// gateway is serving.
    async fn connect_strategy(&self) -> StrategySocket {
        let url = format!("ws://127.0.0.1:{}/v1/ws", self.port);
        tokio::time::timeout(TIME_LIMIT, async {
            loop {
                if let Ok((socket, _)) = tokio_tungstenite::connect_async(&url).await {
                    return socket;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("gateway never accepted the strategy connection")
    }

    async fn wait(&mut self) -> ExitStatus {
        tokio::time::timeout(TIME_LIMIT, self.child.wait())
            .await
            .expect("gateway did not exit within the time limit")
            .expect("wait for gateway")
    }

    /// Standard output and error, once the process has exited.
    async fn output(self) -> String {
        let stdout = self.stdout.await.expect("stdout reader");
        let stderr = self.stderr.await.expect("stderr reader");
        format!("{stdout}{stderr}")
    }
}

fn read_all<R>(mut reader: R) -> JoinHandle<String>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut buf = String::new();
        let _ = reader.read_to_string(&mut buf).await;
        buf
    })
}

async fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    listener.local_addr().expect("local addr").port()
}

fn candle(event_id: &str) -> String {
    serde_json::json!({
        "type": "candle",
        "event_id": event_id,
        "symbol": "AAPL",
        "timeframe": "1m",
        "timestamp": 1_700_000_000_000_u64,
        "open": "100.0",
        "high": "101.0",
        "low": "99.0",
        "close": "100.5",
        "volume": 1000.0,
    })
    .to_string()
}

fn idless_ack() -> String {
    serde_json::json!({
        "type": "event_ack",
        "correlation_id": "test",
        "events_processed": [],
        "timestamp": 0,
    })
    .to_string()
}

/// Read from the gateway until the stream ends, recording text frames and
/// whether a close frame arrived.
async fn read_until_end<S>(socket: &mut S, observed: &mut Observed)
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    while let Some(Ok(msg)) = socket.next().await {
        match msg {
            Message::Text(text) => observed.texts.push(text.to_string()),
            Message::Close(_) => {
                observed.close_at.get_or_insert(observed.texts.len());
            }
            _ => {}
        }
    }
}

/// Stand-in engine: accept the gateway, signal `connected`, send one engine
/// event per id (each after the previous one has been acknowledged), then
/// read until the gateway's connection ends.
fn spawn_engine(
    listener: TcpListener,
    event_ids: &'static [&'static str],
    mut acked: mpsc::UnboundedReceiver<()>,
    connected: oneshot::Sender<()>,
) -> JoinHandle<Observed> {
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("engine accept");
        let mut ws = tokio_tungstenite::accept_async(tcp)
            .await
            .expect("engine handshake");
        let _ = connected.send(());

        for (i, id) in event_ids.iter().enumerate() {
            if i > 0 {
                acked.recv().await.expect("strategy acknowledged");
                tokio::time::sleep(ACK_SETTLE).await;
            }
            ws.send(Message::Text(candle(id).into()))
                .await
                .expect("engine send");
        }

        let mut observed = Observed::default();
        read_until_end(&mut ws, &mut observed).await;
        observed
    })
}

/// Strategy that answers every engine event with an empty `EventAck`.
fn spawn_idless_strategy(
    mut socket: StrategySocket,
    acked: mpsc::UnboundedSender<()>,
) -> JoinHandle<Observed> {
    tokio::spawn(async move {
        let mut observed = Observed::default();
        while let Some(Ok(msg)) = socket.next().await {
            match msg {
                Message::Text(text) => {
                    let value: serde_json::Value =
                        serde_json::from_str(&text).expect("valid JSON frame");
                    observed.texts.push(text.to_string());
                    if value.get("event_id").is_some() {
                        let _ = socket.send(Message::Text(idless_ack().into())).await;
                        let _ = acked.send(());
                    }
                }
                Message::Close(_) => {
                    observed.close_at.get_or_insert(observed.texts.len());
                }
                _ => {}
            }
        }
        observed
    })
}

async fn join<T>(handle: JoinHandle<T>, what: &str) -> T {
    tokio::time::timeout(TIME_LIMIT, handle)
        .await
        .unwrap_or_else(|_| panic!("{what} did not finish within the time limit"))
        .unwrap_or_else(|e| panic!("{what} panicked: {e}"))
}

#[tokio::test]
async fn idless_acks_exit_76_before_either_peer_is_told() {
    let engine_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind engine");
    let engine_port = engine_listener.local_addr().expect("engine addr").port();
    let (acked_tx, acked_rx) = mpsc::unbounded_channel();
    let (connected_tx, _connected_rx) = oneshot::channel();
    let engine = spawn_engine(
        engine_listener,
        &["evt-1", "evt-2", "evt-3"],
        acked_rx,
        connected_tx,
    );

    let mut gateway = Gateway::spawn(engine_port).await;
    let strategy = spawn_idless_strategy(gateway.connect_strategy().await, acked_tx);

    let status = gateway.wait().await;
    let strategy = join(strategy, "strategy client").await;
    let engine = join(engine, "stand-in engine").await;
    let output = gateway.output().await;

    assert_eq!(
        status.code(),
        Some(76),
        "gateway must exit 76; status {status:?}\n--- output ---\n{output}"
    );
    assert_eq!(
        strategy.disconnecting_at(),
        None,
        "strategy must not be told `disconnecting` before the gateway exits; frames: {:?}",
        strategy.texts
    );
    assert_eq!(
        strategy.close_at, None,
        "strategy must not receive a close frame before the gateway exits"
    );
    assert_eq!(
        engine.close_at, None,
        "engine must not receive a close frame before the gateway exits"
    );
    let error_lines = output
        .lines()
        .filter(|line| line.contains("ERROR") && line.contains("without event ids"))
        .count();
    assert_eq!(
        error_lines, 1,
        "the cause must be logged at ERROR exactly once\n--- output ---\n{output}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sigterm_keeps_graceful_shutdown() {
    let engine_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind engine");
    let engine_port = engine_listener.local_addr().expect("engine addr").port();
    let (_acked_tx, acked_rx) = mpsc::unbounded_channel();
    let (connected_tx, connected_rx) = oneshot::channel();
    let engine = spawn_engine(engine_listener, &[], acked_rx, connected_tx);

    let mut gateway = Gateway::spawn(engine_port).await;
    let mut socket = gateway.connect_strategy().await;
    let strategy = tokio::spawn(async move {
        let mut observed = Observed::default();
        read_until_end(&mut socket, &mut observed).await;
        observed
    });

    tokio::time::timeout(TIME_LIMIT, connected_rx)
        .await
        .expect("gateway never connected to the engine")
        .expect("engine connected signal");

    let pid = gateway.child.id().expect("gateway pid");
    let kill = std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .expect("run kill");
    assert!(kill.success(), "kill -TERM failed: {kill:?}");

    let status = gateway.wait().await;
    let strategy = join(strategy, "strategy client").await;
    let _ = join(engine, "stand-in engine").await;
    let output = gateway.output().await;

    assert_eq!(
        status.code(),
        Some(0),
        "SIGTERM must exit 0; status {status:?}\n--- output ---\n{output}"
    );
    let disconnecting_at = strategy.disconnecting_at();
    assert!(
        disconnecting_at.is_some(),
        "strategy must be told `disconnecting`; frames: {:?}",
        strategy.texts
    );
    // The close frame is written by the connection's writer task; shutdown
    // waits for that write (bounded) so the process cannot end with it still
    // queued.
    let close_at = strategy.close_at;
    assert!(
        close_at.is_some_and(|close| close > disconnecting_at.unwrap_or(usize::MAX)),
        "strategy must receive a close frame after `disconnecting`; close at {close_at:?}, \
         frames: {:?}\n--- output ---\n{output}",
        strategy.texts
    );
}
