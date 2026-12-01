//! A strategy that acknowledges engine events without naming their ids
//! (`events_processed: []`) cannot pace the engine. Driven through the real
//! WebSocket acknowledgement path, the Tektii ACK bridge must cancel its
//! token on the third engine delivery answered that way — and must never do
//! so for a client that has named an engine event by id.

#![cfg(feature = "tektii")]

use std::time::Duration;

use tektii_gateway_core::models::TradingPlatform;
use tektii_gateway_core::websocket::messages::WsMessage;
use tektii_gateway_core::websocket::provider::ProviderEvent;
use tektii_gateway_tektii::ack_bridge::TektiiAckBridge;
use tektii_gateway_test_support::harness::{StrategyClient, TestGateway, spawn_test_gateway};
use tektii_gateway_test_support::mock_adapter::MockTradingAdapter;
use tektii_gateway_test_support::models::test_quote;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const TIMEOUT: Duration = Duration::from_secs(2);

struct Setup {
    gw: TestGateway,
    client: StrategyClient,
    bridge: std::sync::Arc<TektiiAckBridge>,
    engine_ack_rx: mpsc::UnboundedReceiver<Vec<String>>,
    token: CancellationToken,
}

async fn setup() -> Setup {
    let gw = spawn_test_gateway(MockTradingAdapter::new(TradingPlatform::AlpacaPaper)).await;
    let token = CancellationToken::new();
    let (bridge, engine_ack_rx) = TektiiAckBridge::create(token.clone());
    gw.state
        .provider_registry()
        .set_tektii_ack_bridge(bridge.clone())
        .await;

    let client = StrategyClient::connect(&gw).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    Setup {
        gw,
        client,
        bridge,
        engine_ack_rx,
        token,
    }
}

/// Read raw frames until one whose `type` matches `msg_type`.
async fn recv_frame_of_type(client: &mut StrategyClient, msg_type: &str) -> serde_json::Value {
    for _ in 0..8 {
        let text = client
            .recv_raw(TIMEOUT)
            .await
            .unwrap_or_else(|| panic!("strategy never received a {msg_type} frame"));
        let value: serde_json::Value = serde_json::from_str(&text).expect("valid JSON frame");
        if value.get("type").and_then(serde_json::Value::as_str) == Some(msg_type) {
            return value;
        }
    }
    panic!("no {msg_type} frame within 8 frames");
}

fn event_ack(events_processed: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "type": "event_ack",
        "correlation_id": "test-corr",
        "events_processed": events_processed,
        "timestamp": 0,
    })
}

/// Register an engine event pending and send it through the registry, as the
/// Tektii provider does, then wait for the strategy to receive it.
async fn deliver_engine_quote(s: &mut Setup, id: &str) {
    s.bridge.register_pending(id.to_string()).await;
    s.gw.event_tx
        .send(ProviderEvent::engine(
            WsMessage::quote(test_quote("AAPL")),
            id.to_string(),
        ))
        .expect("event stream open");
    recv_frame_of_type(&mut s.client, "quote").await;
}

#[tokio::test]
async fn empty_acks_for_three_engine_events_cancel_the_token() {
    let mut s = setup().await;

    for id in ["evt-1", "evt-2", "evt-3"] {
        assert!(!s.token.is_cancelled(), "fired before the third delivery");
        deliver_engine_quote(&mut s, id).await;
        s.client.send_json(&event_ack(&[])).await;
        // Let the gateway process the ACK before the next delivery, as the
        // engine's ACK window guarantees in a real run.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    tokio::time::timeout(TIMEOUT, s.token.cancelled())
        .await
        .expect("token was not cancelled after three idless ACKs");
}

/// A conforming client that is slow on its first engine event answers
/// gateway-local events with empty ACKs meanwhile (after fewer than three
/// deliveries), then names the engine event — it is never flagged, however
/// many empty ACKs follow.
#[tokio::test]
async fn client_that_names_an_engine_event_is_never_flagged() {
    let mut s = setup().await;

    for id in ["evt-1", "evt-2"] {
        deliver_engine_quote(&mut s, id).await;
        // A gateway-local event after the delivery, answered empty.
        s.gw.inject_event(WsMessage::quote(test_quote("MSFT")));
        recv_frame_of_type(&mut s.client, "quote").await;
        s.client.send_json(&event_ack(&[])).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    deliver_engine_quote(&mut s, "evt-3").await;
    assert!(!s.token.is_cancelled(), "two counted, below the threshold");

    // One empty ACK now would fire the token. Naming evt-1 disarms the
    // check first.
    s.client.send_json(&event_ack(&["evt-1"])).await;
    let released = tokio::time::timeout(TIMEOUT, s.engine_ack_rx.recv())
        .await
        .expect("engine never received the ACK")
        .expect("bridge engine ACK channel closed");
    assert_eq!(released, vec!["evt-1".to_string()]);

    for id in ["evt-4", "evt-5", "evt-6"] {
        deliver_engine_quote(&mut s, id).await;
        s.client.send_json(&event_ack(&[])).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !s.token.is_cancelled(),
        "a client that named an engine event by id must not be flagged"
    );
}
