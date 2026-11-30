No automated test asserts a log level: the change is five macro swaps with no logic, and a capturing-subscriber test would outweigh the code it guards. The failure lines (WARN on a closed engine channel, ERROR on a failed engine write) are untouched and likewise carry no new test. Verification is the backtest run in 2.1.

## 1. Demote the per-acknowledgement lines

- [x] 1.1 Change `info!` to `debug!` at the two `crates/core` sites: `Received EventAck from strategy` (`src/websocket/server.rs`) and `Forwarding strategy ACK to bridge` (`src/websocket/registry.rs`); verify `grep -rn 'info!' crates/core/src/websocket` shows neither message
- [x] 1.2 Change `info!` to `debug!` at the three `crates/tektii` sites: `Forwarded strategy ACK to engine` and `Forwarded deferred strategy ACK to engine` (`src/ack_bridge.rs`), and `Sent EventAck to engine` (`src/websocket.rs`); verify no `info!` remains on any of the three and the adjacent `warn!`/`error!` lines are unchanged

## 2. Gates

- [x] 2.1 Run a backtest through the Tektii provider twice: at the default level, verify the gateway output contains none of the five messages; with `RUST_LOG=debug`, verify the per-acknowledgement lines appear
- [x] 2.2 Run `make check`; verify it passes
- [x] 2.3 Open the pull request and work Copilot's review through the `pr-review` skill. Verify every thread is resolved and the pull request is ready to merge; do not merge.
