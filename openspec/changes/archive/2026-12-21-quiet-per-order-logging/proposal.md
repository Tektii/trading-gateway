## Why

Every accepted order makes the gateway log `Order submitted` at INFO (`crates/core/src/api/routes.rs:144`). The handler runs inside an `#[instrument]` span (`routes.rs:102`), so in the pretty format the gateway prints outside a `K_SERVICE` runtime that one event is three output lines: the message, ` at crates/core/src/api/routes.rs:144`, and ` in …::submit_order with symbol: …, correlation_id: …`. A log platform that ingests line by line stores three entries per order.

Measured on hosted backtests through the Tektii provider:

- A strategy submitting about 333 orders a second produced about 1,000 gateway log entries a second, half of everything the run logged. The run stored about 0.6 GiB of logs in five minutes; at a typical managed-logging ingestion price of $0.50/GiB that is more than the compute cost of the run.
- Across 117 ordinary backtests in one week, the `Order submitted` event and its two continuation lines were about 37% of all log bytes the runs stored — the largest single line.

The line reports a hot path working normally, and it scales with what the strategy does, so the strategy's author decides the gateway's log volume. Everything it carries is available elsewhere at the default level: the response body returns the order handle with its id, status and correlation id; the order's lifecycle arrives on the WebSocket stream; `gateway_orders_submitted_total` and `gateway_order_submit_duration_seconds` count and time submissions. A rejected or failed submission is logged by the error path, which this change does not touch.

The acknowledgement path was quieted for the same reason (`gateway-logging`, "Acknowledgement forwarding is silent at the default level"). That change left per-order lines alone; this one finishes the job for order submission.

## What Changes

- `Order submitted` is logged at DEBUG instead of INFO. At the default level (`RUST_LOG` unset, `info`) the gateway emits no log line for a successfully submitted order.
- `RUST_LOG=debug`, or the per-module directive `RUST_LOG=info,tektii_gateway_core::api::routes=debug`, restores it with its span context.
- The README's `RUST_LOG` row gains the directive that restores per-order lines.
- No other log line changes level or text: exit registration (`Registered pending SL/TP exits`, `Replayed buffered fill …`, `Pending exits already registered — skipping`), connection lifecycle, and every warning and error are untouched.

Expected gateway output after the change: 0 lines per plainly submitted order at the default level (was 1 event, 3 lines in the pretty format). An order carrying a stop-loss or take-profit still logs its exit registration.

Verification: a run through any provider whose gateway output contains no `Order submitted` at the default level and shows it under the per-module directive. No automated test asserts a log level — the change is one macro swap with no logic, as in `quiet-per-event-ack-logging`.

## Non-goals

- Changing the log format. In a batch-job runtime the gateway still prints the multi-line pretty format with no machine-readable severity; a single-line or JSON format there is a separate gap.
- Demoting exit-registration or connection lifecycle lines. They occur once per protected order or per connection, and they report something the response does not.
- Removing the `#[instrument]` span from `submit_order`. Errors raised inside the handler keep their span context.
- Rate-limited or sampled order logging.
- Any change to order handling, metrics, the REST contract or WebSocket events.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `gateway-logging`: adds what the gateway logs at the default level when an order is submitted. The capability's purpose line speaks only of the acknowledgement path; this change widens it to the gateway's hot paths, acknowledgement and order submission, by editing the purpose line of `openspec/specs/gateway-logging/spec.md` in the same pull request (a delta spec cannot carry a purpose edit).

## Impact

- **Providers:** all. `submit_order` is the shared REST handler in `crates/core`; Alpaca, Binance, Oanda, Saxo and Tektii all lose the INFO line.
- **Breaking:** no. No REST, WebSocket or configuration change; `openapi.json` is untouched (the handler, its `ToSchema` types and their doc comments are not edited). Anyone who relies on `Order submitted` in gateway output as an order audit trail — plausible for live trading — must set `RUST_LOG` to keep it. This is the one behaviour a user can notice, and it is why the README is updated.
- **Release notes:** the change ships as a `fix:` commit so the changelog lists it. `quiet-per-event-ack-logging` shipped as `chore:` and was left out; this one removes a line a user may read, so someone upgrading needs to see it.
- **Code:** one `info!` call site becomes `debug!`; `debug` joins the `tracing` import in `crates/core/src/api/routes.rs`; one README table row.

## Decided (2026-12-18)

- Losing the default-level order line is accepted for all providers, live trading included. The broker is the record of a live order, the response and the event stream carry the same fields, and one directive restores the line. The alternative that keeps it — a single-line log format when output is not a terminal — cuts three lines to one but leaves volume proportional to orders, and changes the format every existing log filter matches.

## Decided (2026-12-20)

- Exit-registration and fill-handling lines stay at INFO. An order carrying a stop-loss or take-profit still logs per order, so for a strategy that protects every order the gateway's log volume stays proportional to orders. The measurements above are for the plain `Order submitted` line; the exit lines are demoted in a later change only if measurements show they matter.
- The change ships as `fix(core):` on branch `fix/quiet-per-order-logging`, so the release notes carry it.
- Verification is a manual run in mock mode, which needs no credentials. No automated test asserts the log level.
- The living spec's purpose line is edited in the same pull request.
