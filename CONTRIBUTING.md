# Contributing to Trading Gateway

Thanks for considering a contribution! Whether it's a bug report, feature suggestion, or pull request — all help is welcome.

Please open an [issue](https://github.com/tektii/trading-gateway/issues) for bugs or feature requests before starting large changes.

## Prerequisites

- **Rust 1.91.0** — handled automatically by [`rust-toolchain.toml`](rust-toolchain.toml)
- **cargo-nextest** — `cargo install cargo-nextest` (used for running tests)
- **cargo-deny** — `cargo install cargo-deny` (used for license and advisory audits)
- **Docker** — optional, for running the gateway locally

## Getting Started

```bash
git clone https://github.com/tektii/trading-gateway.git
cd trading-gateway
cargo check --workspace
```

If this compiles, your environment is ready.

## Development Workflow

1. Fork the repository and create a branch from `main`
2. Make your changes
3. Run all checks before opening a PR:

   ```bash
   cargo fmt --check
   cargo clippy --workspace --all-features -- -D warnings
   cargo nextest run --workspace --all-features
   cargo deny check
   ```

4. Open a pull request against `main`

## Broker Validation

A mock shows that the code does what we expect. Only the broker shows that it accepts it. So a change to how the gateway talks to a broker is run against that broker's own test environment before the pull request is opened.

| Changed | Run it against |
|---------|----------------|
| `crates/alpaca/src/` | Alpaca paper trading |
| `crates/oanda/src/` | An OANDA practice account. Use one with hedging off and one with it on when the change touches positions or exits |
| `crates/saxo/src/` | Saxo SIM |
| `crates/core/src/` or `src/main.rs`, and no adapter | At least one of the three: pick one that the change affects |

Binance is switched off and Tektii is a backtest engine, so neither is covered.

1. Put the test credentials in `.env` (see [`.env.example`](.env.example)). Never use a live account.
2. Load the file, because `cargo run` does not read it: `set -a; . ./.env 2>/dev/null; set +a`. Put single quotes around a value with special characters, such as a Saxo account key. For OANDA's hedging account, then run `export OANDA_ACCOUNT_ID="$OANDA_ACCOUNT_ID_HEDGING"`: the gateway reads only the first name.
3. Run the gateway from your branch and exercise what you changed through it, including the failure you fixed. Calling the broker directly does not count. Use the smallest size the instrument allows: test accounts accept huge orders too. One run at a time per account.
4. Cancel the orders and close the positions that you opened, and no others.
5. Add one block per broker to the pull request description, with no credentials or account numbers in it. The environment starts with `Alpaca paper`, `OANDA practice` or `Saxo SIM`:

   ````markdown
   ### Saxo
   - Environment: Saxo SIM, `EURUSD:FxSpot`
   - Commit: `abc1234`
   - Not exercised: none

   ```
   POST /v1/orders {"symbol":"EURUSD:FxSpot","order_type":"STOP", …}
   201 {"id":"…","status":"OPEN"}
   ```
   ````

If you change that code again, for example after a review, run it again and update the block.

The `Broker validation` check fails while a block is missing or incomplete. Test a description before you open the pull request:

```bash
git diff --name-only origin/main... | PR_BODY=$(cat body.md) scripts/check-broker-validation.sh
```

If you have no account with the broker, say so in the pull request. A maintainer can run it for you, or waive the check with the `broker-validation-waived` label when a run would show nothing, such as for a renamed variable.

## Code Standards

- **Formatting:** `rustfmt` with `max_width = 100` (see [`rustfmt.toml`](rustfmt.toml))
- **Lints:** clippy with `pedantic` + `nursery` groups enabled, warnings treated as errors in CI
- **No unsafe code:** `unsafe_code = "deny"` is set workspace-wide
- **Error handling:** Use `Result<T, E>` with [`thiserror`](https://docs.rs/thiserror) for custom error types — never `unwrap()` or `expect()` in production code
- **Logging:** Use [`tracing`](https://docs.rs/tracing) macros (`tracing::info!`, `tracing::error!`, etc.) — not `println!`

## API Spec

The OpenAPI spec (`openapi.json`) is source-controlled. If you change API routes, update it before opening your PR:

```bash
cargo run --bin openapi-export > openapi.json
```

CI will fail if the committed spec is stale.

## Feature Flags

The gateway uses Cargo feature flags for broker adapters:

| Feature | Default | Description |
|---------|---------|-------------|
| `alpaca` | Yes | Alpaca adapter |
| `binance` | Yes | Binance adapter (switched off: the gateway refuses to start with it) |
| `oanda` | Yes | Oanda adapter |
| `saxo` | Yes | Saxo adapter |
| `tektii` | No | Tektii backtesting adapter |

To check compilation with a specific adapter:

```bash
cargo check --no-default-features --features alpaca
```

To check with all adapters:

```bash
cargo check --all-features
```

## CI

The `CI gate` check must pass before a PR can merge. It passes only if every job below does:

| Job | Command |
|-----|---------|
| Format | `cargo fmt --check` |
| Clippy | `cargo clippy --workspace --all-features -- -D warnings` |
| Test | `cargo nextest run --workspace --all-features` |
| Deny | `cargo deny check bans licenses sources` |
| Features | `cargo check` with each feature flag individually and `--all-features` |

`Broker validation` also runs: see [Broker Validation](#broker-validation).

`Advisories` (`cargo deny check advisories`) also runs. It does not block a merge, because a newly published advisory can fail it on a PR that changed no dependency.

## License

By submitting a pull request, you agree that your contribution is licensed under the [Elastic License 2.0](LICENSE).
