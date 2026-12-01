## 1. Detect the condition in the bridge

- [x] 1.1 Write failing unit tests in `crates/tektii/src/ack_bridge.rs`: three engine events registered and marked sent one after another, each followed by `handle_strategy_ack(&[])`, cancel the bridge's token on the third and not before; a fourth empty acknowledgement is harmless. Verify they fail (the bridge has no token)
- [x] 1.2 Give the bridge a `CancellationToken` (constructors take it; existing tests pass a fresh one) and add to `PendingState` a disarmed flag, a "delivered since last counted" flag and the count. Set the flag in `mark_sent` when an event is newly marked sent; count in the empty branch of `handle_strategy_ack`; at three log the ERROR line (cause and remedy) and cancel the token, as in `design.md` decisions 1 and 3. Verify the tests from 1.1 pass
- [x] 1.3 Add tests for the cases that must not cancel: an empty acknowledgement with no event pending; with an event registered but not yet marked sent; three empty acknowledgements after a single delivery; three events delivered together then three empty acknowledgements. Verify they pass
- [x] 1.4 Add disarm tests (`design.md` decision 2): two deliveries answered empty, then one acknowledged by id, then an empty acknowledgement after each of several further deliveries does not cancel; an acknowledgement by id that arrives before `mark_sent` (the micro-race) also disarms. Verify they pass
- [x] 1.5 Add tests that an acknowledgement naming only an unknown id does not disarm (three deliveries answered empty afterwards still cancel) and does not count (unknown-id acknowledgements after three deliveries do not cancel). Verify they pass
- [x] 1.6 Verify the existing `ack_bridge` tests pass with only their constructor calls changed: `cargo nextest run -p tektii-gateway-tektii -E 'test(ack_bridge)'`

## 2. End the run

- [x] 2.1 Write a failing integration test `tests/e2e_ack_without_event_id.rs` (compiled only with the `tektii` feature), built like `tests/e2e_engine_event_id_echo.rs`: create a `TektiiAckBridge` with a token and install it with `set_tektii_ack_bridge` on the harness's provider registry; for each of three engine events, register it pending on the bridge, send it as `ProviderEvent::engine`, and have the `StrategyClient` answer with `EventAck { events_processed: [] }`. Assert the token is cancelled within the test's time limit. If the harness does not expose its provider registry, add an accessor in `crates/test-support`. Verify the test fails before 1.2 is wired through the registry path, or, if 1.2 already makes it pass, that it fails with the counting branch disabled
- [x] 2.2 In the same file, add the negative: three engine events are delivered, and the client answers gateway-local events injected after the first two deliveries only with empty acknowledgements (two counted, below the threshold), then acknowledges the first engine event by id, then answers further deliveries empty. Assert the token is never cancelled and the first event's id reaches the engine acknowledgement channel. Verify it passes, and that `tests/e2e_engine_event_id_echo.rs` still passes
- [x] 2.3 In `src/main.rs`, create the token before the provider is built and pass it through to `TektiiWebSocketProvider::new`, which hands a clone to each bridge it creates. Serve until the shutdown signal or the token fires; run the existing shutdown sequence; when the token fired, log one INFO line and return exit status `76` (`main` returns `anyhow::Result<ExitCode>`; other failures keep returning `1`). Verify `cargo check --workspace --no-default-features --features alpaca` and `cargo check --workspace --all-features` both pass
- [x] 2.4 Verify by running: on the local end-to-end stack, run a backtest with a throwaway WebSocket client (not committed) that answers every frame with an empty `EventAck`. Confirm the gateway logs the ERROR line once, exits with status `76` about two engine acknowledgement windows after the first engine event, and that a normal run with a current client stopped by SIGTERM exits `0`. Record the observed exit statuses and the log line in the pull request description

## 3. Document

- [x] 3.1 In `README.md` under "WebSocket API" → "Client → Server Messages", state the rule for the Tektii provider (an `EventAck` must list the `event_id` of each engine event it acknowledges) and exit status `76` with its meaning and remedy. Verify `grep -n "76" README.md` shows the new text inside that section

## 4. Gates

- [x] 4.1 Confirm no public contract moved: `cargo run --bin openapi-export > openapi.json` and verify `git diff openapi.json` is empty
- [x] 4.2 Run `make check`; verify it passes

## 5. Ship

- [ ] 5.1 Open the pull request and work Copilot's review through the `pr-review` skill. Verify every thread is resolved and the pull request is ready to merge; do not merge.
