//! Runs the built gateway binary with no `SUBSCRIPTIONS`, which is the default.
//!
//! The gateway places exits when it hears of a fill, so it must follow the broker's
//! order events even when the strategy asked for nothing.

#![cfg(feature = "oanda")]

use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;
use wiremock::MockServer;

const TIME_LIMIT: Duration = Duration::from_secs(20);

#[tokio::test]
async fn the_configured_broker_is_connected_with_no_subscriptions() {
    let broker = MockServer::start().await;
    let state_dir = tempfile::tempdir().expect("temp dir");
    let _gateway = Command::new(env!("CARGO_BIN_EXE_tektii-gateway"))
        .env_clear()
        .env("GATEWAY_PROVIDER", "oanda")
        .env("OANDA_API_KEY", "key")
        .env("OANDA_ACCOUNT_ID", "account")
        .env("OANDA_BASE_URL", broker.uri())
        .env("OANDA_STREAM_URL", broker.uri())
        .env("GATEWAY_PORT", "0")
        .env(
            "EXIT_STATE_FILE",
            state_dir.path().join("gateway-exit-state.json"),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("start gateway binary");

    tokio::time::timeout(TIME_LIMIT, async {
        loop {
            let requests = broker.received_requests().await.expect("requests");
            if requests
                .iter()
                .any(|r| r.url.path() == "/v3/accounts/account/transactions/stream")
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the gateway never asked the broker for order events");
}
