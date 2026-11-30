## Why

When a strategy acknowledges an event batch, the gateway logs four INFO lines on the way to the engine: `Received EventAck from strategy`, `Forwarding strategy ACK to bridge`, `Forwarded strategy ACK to engine` and `Sent EventAck to engine`. With the Tektii provider a backtest acknowledges every simulated bar, so the gateway writes four lines per bar for the whole run.

Measured on a hosted one-minute-bar backtest, the gateway emitted 8 log entries per bar (each line is two entries in the pretty format) — about 6.1 KB per bar once the log platform's per-entry metadata is counted, and 75% of everything the run logged. That is about 0.25 GiB for a 30-day backtest and 3.1 GiB for a one-year backtest (525,600 bars). At a typical managed-logging ingestion price of $0.50/GiB, the one-year run costs about $1.50 in gateway log ingestion alone, many times the compute cost of running it. Locally the same lines scroll every useful message out of the terminal.

The lines describe a hot path working normally. Failures on the same path already log at WARN or ERROR (`Engine ACK channel closed, dropping ACK`, `Failed to send EventAck to engine`).

## What Changes

- The four per-acknowledgement lines are logged at DEBUG instead of INFO. At the default level (`RUST_LOG` unset, `info`) the gateway emits no log line per acknowledged event batch.
- `RUST_LOG=debug`, or a per-module directive such as `RUST_LOG=info,tektii_gateway_tektii::ack_bridge=debug`, restores them.
- No other log line changes level or text. Connection lifecycle, order, warning and error lines are untouched.

Expected gateway log volume after the change: 0 entries per acknowledged batch in steady state (was 4 lines / 8 entries, about 6.1 KB). What remains scales with orders and connections, not with events.

Verification: unit tests asserting nothing is emitted at INFO on each of the four sites, and a full backtest through the Tektii provider whose gateway output contains none of the four messages at the default level and all four with `RUST_LOG=debug`.

## Non-goals

- Changing the log format. The gateway selects JSON only when `K_SERVICE` is set, so in a batch-job runtime it prints the two-line pretty format without a machine-readable severity; that is a separate gap, not addressed now and out of scope.
- Demoting per-order lines (`Order submitted`, …) or connection lifecycle lines.
- Rate-limited or sampled progress logging.
- Any change to ACK semantics, ordering or the bridge's in-flight accounting.

## Capabilities

### New Capabilities

- `gateway-logging`: what the gateway logs at the default level on the event-acknowledgement path.

### Modified Capabilities

None.

## Impact

- **Providers:** Tektii only in practice. Two of the four sites are in `crates/tektii` (`src/ack_bridge.rs`, `src/websocket.rs`); the other two are in `crates/core` (`src/websocket/server.rs`, `src/websocket/registry.rs`) and run only when a strategy sends `EventAck`, which only the Tektii provider's engine consumes. Alpaca, Binance, Oanda and Saxo are unaffected.
- **Breaking:** no. No REST, WebSocket or configuration change; `openapi.json` is untouched. Anyone scraping these four INFO lines from gateway output must set `RUST_LOG` to keep them.
- **Code:** four `info!` call sites become `debug!`.
