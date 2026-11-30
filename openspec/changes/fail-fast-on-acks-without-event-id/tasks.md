## 1. Detect the condition in the bridge

- [ ] 1.1 Write failing unit tests in `crates/tektii/src/ack_bridge.rs`: three engine events registered and marked sent one after another, each followed by `handle_strategy_ack(&[])`, raise the condition exactly once on the third; a fourth empty acknowledgement does not raise it again. Verify they fail (no such signal exists)
- [ ] 1.2 Add the state to `PendingState` (an "id ever named" flag, a per-event "counted" flag, the count) and a one-shot signal created alongside the bridge; implement the counting in the empty branch of `handle_strategy_ack` as described in `design.md` decision 1. Verify the tests from 1.1 pass
- [ ] 1.3 Add tests for the cases that must not raise it: an empty acknowledgement with no event pending; with an event registered but not yet marked sent; three empty acknowledgements while only one delivered event is pending; two events answered empty, then one acknowledged by id, then any number of empty acknowledgements against further pending events. Verify they pass
- [ ] 1.4 Add a test that an acknowledgement naming only an unknown id does not disarm the check and does not count toward it; verify it passes
- [ ] 1.5 Verify the existing `ack_bridge` tests pass unchanged: `cargo nextest run -p tektii-gateway-tektii -E 'test(ack_bridge)'`

## 2. End the run

- [ ] 2.1 Write a failing end-to-end test `tests/e2e_ack_without_event_id.rs`, built like `tests/e2e_engine_event_id_echo.rs`: a mock engine that sends an event, waits a shortened acknowledgement window and sends the next; a strategy client that answers every frame with `EventAck { events_processed: [] }`. Assert the gateway's run future resolves with the dedicated outcome within the test's time limit and that one ERROR line naming the cause was logged. Verify it fails against current code (the gateway keeps running)
- [ ] 2.2 Carry the signal from the bridge to the binary and, in `src/main.rs`, await it alongside the shutdown signal; on it, log the ERROR line, run the existing shutdown sequence and return exit status `76` (`main` returns `ExitCode`; other failures keep returning `1`). Verify the test from 2.1 passes
- [ ] 2.3 Add an end-to-end test that a client which takes longer than three acknowledgement windows on its first engine event, sends empty acknowledgements for gateway-local events meanwhile, then acknowledges by id, completes the run; verify it passes and `tests/e2e_engine_event_id_echo.rs` still passes
- [ ] 2.4 Add a test that a normal shutdown (SIGTERM path used by `tests/graceful_shutdown.rs`) does not produce status `76`; verify it passes

## 3. Document

- [ ] 3.1 In `README.md` under "WebSocket API" → "Client → Server Messages", state the rule for the Tektii provider (an `EventAck` must list the `event_id` of each engine event it acknowledges) and exit status `76` with its meaning and remedy. Verify `grep -n "76" README.md` shows the new text inside that section

## 4. Gates

- [ ] 4.1 Confirm no public contract moved: `cargo run --bin openapi-export > openapi.json` and verify `git diff openapi.json` is empty
- [ ] 4.2 Run `make check`; verify it passes

## 5. Ship

- [ ] 5.1 Open the pull request and work Copilot's review through the `pr-review` skill. Verify every thread is resolved and the pull request is ready to merge; do not merge.
