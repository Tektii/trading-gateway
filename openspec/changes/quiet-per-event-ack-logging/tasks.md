## 1. Core: strategy acknowledgement receipt and hand-off

- [ ] 1.1 Write a failing test in `crates/core` that, with a capturing `tracing` subscriber scoped to the test at INFO (`tracing-subscriber` is already a dependency), handles a `WsMessage::EventAck` from a strategy connection with an acknowledgement bridge registered, and asserts no event with message `Received EventAck from strategy …` or `Forwarding strategy ACK to bridge` is captured while the bridge still receives the acknowledged ids; verify it fails against current code
- [ ] 1.2 Change the `info!` at `crates/core/src/websocket/server.rs:294` (`Received EventAck from strategy`) and at `crates/core/src/websocket/registry.rs:370` (`Forwarding strategy ACK to bridge`) to `debug!`; verify the test from 1.1 passes
- [ ] 1.3 Add a test that both lines are captured when the subscriber is at DEBUG; verify it passes

## 2. Tektii provider: bridge release and engine write

- [ ] 2.1 Write a failing test in `crates/tektii` that, with the capturing subscriber at INFO, drives `handle_strategy_ack` so the bridge releases an acknowledgement, and asserts no `Forwarded strategy ACK to engine` event is captured while the released ids arrive on the engine channel; verify it fails against current code
- [ ] 2.2 Change the `info!` at `crates/tektii/src/ack_bridge.rs:249` to `debug!`; verify the test from 2.1 passes
- [ ] 2.3 Write a failing test for the engine ACK writer in `crates/tektii/src/websocket.rs` asserting no `Sent EventAck to engine` event is captured at INFO after a successful write (use the existing mock engine WebSocket from `crates/test-support` if the writer is not directly callable); verify it fails against current code
- [ ] 2.4 Change the `info!` at `crates/tektii/src/websocket.rs:219` to `debug!`; verify the test from 2.3 passes
- [ ] 2.5 Add a test that `Engine ACK channel closed, dropping ACK` is still captured at WARN when the engine channel is closed; verify it passes

## 3. Gates

- [ ] 3.1 Run `make check`; verify it passes
- [ ] 3.2 Open the pull request and work Copilot's review through the `pr-review` skill. Verify every thread is resolved and the pull request is ready to merge; do not merge.
