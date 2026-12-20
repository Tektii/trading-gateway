No automated test asserts a log level: the change is one macro swap with no logic, and a capturing-subscriber test would outweigh the code it guards (the same call as `quiet-per-event-ack-logging`). There is therefore no failing-test task before 1.1. The untouched lines (exit registration, errors) carry no new test. Verification is the run in 2.1.

## 1. Demote the order-submitted line

- [x] 1.1 In `crates/core/src/api/routes.rs`, change the `Order submitted` call in `submit_order` from `info!` to `debug!` and add `debug` to the `tracing` import; verify `grep -n 'Order submitted' -B9 crates/core/src/api/routes.rs` shows `debug!(` above the message and that the three exit-registration `info!` calls and the `error!` call in `register_pending_exits` are unchanged
- [x] 1.2 Add to the `RUST_LOG` row of the Server table in `README.md` that successful order submissions log at `debug`, with the directive `RUST_LOG=info,tektii_gateway_core::api::routes=debug` to show them; verify the table still renders as one row
- [x] 1.3 Confirm `openapi.json` is unaffected: `cargo run --bin openapi-export | diff - openapi.json` prints nothing (no `ToSchema` type, doc comment or handler signature was edited, so no regeneration is expected)
- [x] 1.4 In `openspec/specs/gateway-logging/spec.md`, widen the Purpose line to cover the gateway's hot paths: event acknowledgement and order submission, so log volume grows with neither acknowledged events nor submitted orders; verify `openspec validate --all` passes and no requirement text changed

## 2. Gates

- [x] 2.1 Run the gateway in mock mode, which needs no credentials (`GATEWAY_PROVIDER=mock cargo run`, REST on port 8080), and submit orders twice: at the default level, verify its output contains no `Order submitted` and that each response still returns the order handle; with `RUST_LOG=info,tektii_gateway_core::api::routes=debug`, verify the line appears with its order id and correlation id. Also submit one order with a stop-loss at the default level and verify `Registered pending SL/TP exits` is logged
- [x] 2.2 Run `make check`; verify it passes
- [x] 2.3 Commit as `fix(core): log accepted order submissions at debug` on branch `fix/quiet-per-order-logging`, so release-please lists the change in the changelog; verify `git log origin/main..HEAD --oneline` shows that subject
- [ ] 2.4 Open the pull request and work Copilot's review through the `pr-review` skill. Verify every thread is resolved and the pull request is ready to merge; do not merge.
