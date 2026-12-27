//! Runs the built gateway binary with `GATEWAY_PROVIDER=binance_spot`.
//!
//! Binance retired the endpoint the adapter gets its order events from, so the
//! gateway would never learn of a fill and never place a stop-loss or
//! take-profit. It must refuse to start instead of trading unprotected.

use std::process::{Output, Stdio};
use std::time::Duration;

use tokio::process::Command;

/// Start the gateway with `provider` and return its output once it exits.
/// Panics if it is still running after the time limit, i.e. if it started.
async fn run_gateway(provider: &str, env: &[(&str, &str)]) -> Output {
    let gateway = Command::new(env!("CARGO_BIN_EXE_tektii-gateway"))
        .env_clear()
        .env("GATEWAY_PROVIDER", provider)
        .env("GATEWAY_HOST", "127.0.0.1")
        .env("GATEWAY_PORT", "0")
        .env("NO_COLOR", "1")
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();

    tokio::time::timeout(Duration::from_secs(10), gateway)
        .await
        .unwrap_or_else(|_| panic!("gateway kept running with GATEWAY_PROVIDER={provider}"))
        .expect("run gateway binary")
}

fn assert_refused(output: &Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("GATEWAY_PROVIDER='binance_spot' is disabled"),
        "stderr: {stderr}"
    );
    assert!(stderr.contains("stop-loss"), "stderr: {stderr}");
}

#[tokio::test]
async fn refuses_to_start_with_valid_credentials() {
    let credentials = [("BINANCE_API_KEY", "key"), ("BINANCE_API_SECRET", "secret")];
    for mode in ["paper", "live"] {
        let mut env = credentials.to_vec();
        env.push(("GATEWAY_MODE", mode));
        assert_refused(&run_gateway("binance_spot", &env).await);
    }
}

/// Asking for keys first would send the user to fetch them for nothing.
#[tokio::test]
async fn refuses_before_asking_for_credentials() {
    assert_refused(&run_gateway("binance_spot", &[]).await);
}

#[tokio::test]
async fn is_not_offered_as_a_valid_provider() {
    let output = run_gateway("nope", &[]).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("valid values are alpaca"), "{stderr}");
    assert!(!stderr.contains("binance"), "{stderr}");
}
