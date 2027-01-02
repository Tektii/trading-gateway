# CLAUDE.md

## What This Is

Trading Gateway is a unified trading API gateway. It normalises multiple broker APIs (Alpaca, Binance, Oanda, Saxo) into a single REST + WebSocket interface. A strategy connects to the gateway and trades through one API regardless of which broker is behind it.

**IMPORTANT — Single-provider model:** Each gateway instance serves exactly one trading provider, selected at startup by which credential env vars are set. The first provider with valid credentials wins; others are warned and ignored.

## Commands

```bash
# Build
cargo build --release
cargo build                         # debug

# Run (requires .env with broker credentials)
cargo run --release

# Test — ALWAYS use nextest, not cargo test
cargo nextest run --workspace --all-features
cargo nextest run -p tektii-gateway-core          # single crate
cargo nextest run -E 'test(test_name)'            # single test
cargo nextest run --no-capture                     # show stdout

# Lint — run before completing any task
cargo fmt --check                   # format check
cargo fmt                           # format fix
cargo clippy --workspace --all-features -- -D warnings

# Security audit
cargo deny check

# Feature-gated builds
cargo check --workspace --no-default-features --features alpaca
cargo check --workspace --all-features

# OpenAPI spec export
cargo run --bin openapi-export > openapi.json
```

CI runs fmt, clippy, nextest, cargo-deny and a feature matrix (each provider solo + all-features). On a pull request, `CI gate` passes only if all of them do. `Advisories` (security advisories) is outside the gate, because a new advisory can fail a pull request that changed no dependency; read it anyway.

## Architecture

Rust workspace monorepo. Root binary (`src/main.rs`) wires everything together. Provider crates (`crates/{alpaca,binance,oanda,saxo}`) are feature-gated — default on, `tektii` is opt-in. `crates/core` holds all shared traits, models, routes, and WebSocket server. `crates/protocol` defines shared REST + WebSocket protocol types. `crates/test-support` provides `MockTradingAdapter`, `TestGateway` harness, and wiremock helpers.

### Key Abstractions

- **`TradingAdapter` trait** — the central abstraction every broker implements (account, orders, positions, market data). All handler code operates on `dyn TradingAdapter`.
- **`ProviderCapabilities` trait** — synchronous queries about what a provider supports (bracket orders, OCO, OTO). Drives `BracketStrategy` selection.
- **`WebSocketProvider` trait** — broker real-time stream with connect, reconnect with backoff, normalised `WsMessage` events.
- **`EventRouter`** — per-adapter event routing: normalises broker events, feeds exit management, broadcasts to strategy clients.
- **`ExitHandlerRegistry`** — SL/TP lifecycle: pending entries, fill detection, TTL cleanup, circuit breakers. State is in memory only: shutdown writes a snapshot for the operator, and nothing restores it.

### Port

All traffic on port `8080`: REST API, WebSocket (`/v1/ws`), and Prometheus metrics (`/metrics`).

## How changes ship

Start from one failing test that describes the behaviour, see it fail, then write the minimum code to pass it. For a bug, that test reproduces the defect. Logging-only changes need no test.

Agree the intent with the maintainer before building when it is unsettled, or when the change touches the public REST or WebSocket contract, `crates/protocol`, or how live orders and exits behave. Otherwise start.

Keep a pull request to one slice that can be reviewed in one sitting. Split a change heading past about 400 hand-written lines; generated files such as `openapi.json` do not count.

Every code change ships as a branch and a pull request, never a commit to `main`. Name the branch `<type>/<short-slug>` with a Conventional Commits type. Documentation-only edits — `CLAUDE.md`, other Markdown — need no branch and are committed directly to `main`. An agent session may work in its own checkout with `claude --worktree <name>`. Once the pull request is open, work Copilot's review with the `pr-review` skill (`.claude/skills/pr-review/`), then stop — never merge, never enable auto-merge.

**Validate against the broker before opening a pull request.** A change under `crates/{alpaca,oanda,saxo}/src` is run through the gateway against that broker's test environment (Alpaca paper, OANDA practice, Saxo SIM). A change to `crates/core/src` or `src/main.rs` alone is run against at least one broker it affects. Mocks do not count. Follow "Broker Validation" in `CONTRIBUTING.md`, which has the format of the evidence; the `Broker validation` check enforces it.

- No working credentials, or the market is closed for what you need to test: commit, do not open the pull request, and tell the maintainer exactly what is missing.
- The broker behaves differently from what the mock assumed: the mock is wrong. Correct the test as well as the code.
- Never write evidence for a run you did not make, and never add the `broker-validation-waived` label. That is the maintainer's decision.
- The gateway reads `.env` itself. Never print it, and never point it at a live account.

State the what and the why in the pull request description: there is no separate spec to carry them. Give the evidence too: each command run and its result, each new dependency by name, and every test deleted, ignored or loosened, with the reason. Regenerate the OpenAPI spec (`cargo run --bin openapi-export > openapi.json`) when a `ToSchema` type, its doc comments, or a handler changes.

**After merge**, `main` publishes `ghcr.io/tektii/gateway:latest` and an immutable `sha-<short>` tag. The build takes about 20 minutes and a later push to `main`, even a documentation one, cancels it, so an overtaken commit has no image of its own. When checking a merged change, report the commit, what was exercised and when, the output, and what was not checked. To roll back, run the earlier `sha-<short>` image and revert the commit on `main`; without the revert, the next build ships it again.

**This repo is public.** Code, commits and pull requests must stand on their own — no private ticket ids, internal links, or commercial context.

## Do not reword

Log filters outside this repo match the text and source path of these lines. Rewording one, or moving its file, breaks the filter without any error here. If a change needs to, say so in the pull request description.

- `Order submitted` — `crates/core/src/api/routes.rs`
- `Forwarding strategy ACK to bridge` — `crates/core/src/websocket/registry.rs`
- `Received EventAck from strategy` — `crates/core/src/websocket/server.rs`
- `Forwarded strategy ACK to engine` — `crates/tektii/src/ack_bridge.rs`
- `Sent EventAck to engine` — `crates/tektii/src/websocket.rs`

## Conventions

- Rust 2024 edition, MSRV 1.91.0
- `unsafe_code = "deny"` — no unsafe, ever
- Clippy pedantic + nursery enabled (individual lints suppressed in `Cargo.toml`)
- `rustfmt` max width 100
- `rust_decimal` for all monetary values — NEVER `f64` for money
- Structured logging with `tracing` — NEVER `println!`
- `thiserror` for error types, `anyhow` only at the binary boundary
- Env-var-only configuration (no config files)
- Event-driven — strategies consume the WebSocket stream; REST reads are for reconnect reconciliation, never a polling loop
- `wiremock` for mocking broker HTTP APIs in tests
- `cargo-nextest` as test runner — NEVER `cargo test`
- Integration tests live in `tests/` at workspace root; per-adapter tests in `crates/{adapter}/tests/`
