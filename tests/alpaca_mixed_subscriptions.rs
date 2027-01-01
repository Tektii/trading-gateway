//! Runs the built gateway binary with stocks and crypto in `SUBSCRIPTIONS`.
//!
//! Alpaca serves their prices at different addresses, and answers a request that names
//! both with an error and no prices at all. The gateway opens one of the two, so it must
//! refuse to start instead of leaving the strategy waiting.

use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

#[tokio::test]
async fn refuses_to_start_with_prices_for_stocks_and_crypto() {
    let gateway = Command::new(env!("CARGO_BIN_EXE_tektii-gateway"))
        .env_clear()
        .env("GATEWAY_PROVIDER", "alpaca")
        .env("GATEWAY_HOST", "127.0.0.1")
        .env("GATEWAY_PORT", "0")
        .env("NO_COLOR", "1")
        .env("ALPACA_API_KEY", "key")
        .env("ALPACA_API_SECRET", "secret")
        .env(
            "SUBSCRIPTIONS",
            r#"[{"platform": "alpaca-paper", "instrument": "AAPL", "events": ["quote"]},
                {"platform": "alpaca-paper", "instrument": "BTC/USD", "events": ["quote"]}]"#,
        )
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(Duration::from_secs(10), gateway)
        .await
        .expect("gateway kept running with stocks and crypto mixed")
        .expect("run gateway binary");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    for expected in ["SUBSCRIPTIONS", "AAPL", "BTC/USD", "separate gateway"] {
        assert!(stderr.contains(expected), "no {expected} in: {stderr}");
    }
}
