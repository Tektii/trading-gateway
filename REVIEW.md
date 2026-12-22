# Review guide

A merge to `main` publishes new public images within about 20 minutes: `ghcr.io/tektii/gateway:latest`, `latest-slim` and `sha-<short>`. Nothing tests them against a real broker first. Anyone who pulls `latest` trades with it, some of them with real money. A changed `openapi.json` also updates the public API docs.

This repository is public, and so is every review comment.

## What failure looks like here

- **Exits**: a position loses its stop-loss or take-profit, or an exit opens a new position instead of closing one, and the strategy is not told.
- **Orders**: one request places two orders, or a paper setup trades on a live account.
- **Events**: a strategy misses a fill, sees it twice, or sees it before its exits are placed.
- **Backtests**: the engine moves on before the strategy has seen an event, so results are wrong, or it waits for an acknowledgement that never comes.
- **API contract**: a released client or engine can no longer read a message, or a route answers without the API key.
- **Release**: `latest` does not start, or a breaking change ships as a patch version.

## Check these

**Exits** (`crates/core/src/exit_management/`)
1. An exit entry is forgotten only once it has finished (`ExitEntryStatus::finished_at`). One that is waiting for a fill, or may have an order live at the broker, stays tracked. When an entry order ends unfilled, only untouched `Pending` legs are released (`release_waiting_exits`).
2. Stop-loss and take-profit rest at the same time. A full fill of one cancels the other; a partial fill does not. If that cancel fails, the entry stays tracked (`cancel_exit_leg_orders`).
3. An exit for a known position names it and is reduce-only (`build_exit_order_request`). On OANDA that is `positionFill: REDUCE_ONLY`, in `submit_order` and again in `modify_order`, because its PUT replaces the whole order.
4. A fill can arrive before its exits are registered: it is buffered, then replayed (`process_buffered_fill`). Code that places, moves or sweeps exits holds `fill_processing_lock`. `Order.filled_quantity` is read as the running total, so an adapter that sends the last fill's size gets later fills skipped as duplicates.
5. When an exit is cancelled and can be neither replaced nor restored, `replace_exit_leg` returns `Unprotected` and the strategy gets `PositionUnprotected`. For a tripped breaker, that alert depends on the reason text containing `Circuit breaker` (`broadcast_unprotected_position_if_needed`).

**Orders and adapters** (`crates/{alpaca,binance,oanda,saxo}/src/`)

6. An order POST that is sent again after a timeout or a 5xx (`execute_with_retry`) carries a client order id that is the same on every attempt. Otherwise the broker can accept it twice.
7. With `GATEWAY_MODE` unset or `paper`, no request reaches a live host. Adapters pick hosts separately for REST, streaming and (Saxo) tokens: all follow the platform. OANDA's adapter and stream share their URL overrides (`oanda_credentials`). In the Binance adapters the fallback arm is the live host, so a new platform needs its own arm.
8. `ProviderError` and `ProviderUnavailable` are retried and count towards the breaker that blocks calls to the broker until someone resets it (`is_retryable`, `is_outage_error`). A business refusal, such as no funds or a closed market, maps to `OrderRejected`.
9. An OANDA fill arrives by REST and by stream, and is published once: the path that claims its transaction id sends it. A fill and its cancel are claimed together (`try_claim_all`), and never while no strategy channel is connected.
10. Binance futures, margin and coin futures stay refused in `register_adapter` (`src/main.rs`).

**Events** (`crates/core/src/events/router.rs`, `crates/core/src/websocket/registry.rs`)

11. State is updated first, then exits are handled, then strategies are told (`handle_order_event`). `reconcile_after_reconnect` keeps that order and sends `Connected` last, only after orders and positions were both fetched.
12. The entry order behind an exit leg is looked up before the event is routed, because routing a final event drops the link (`route_event_through_router`, `BracketLinks::release`).

**Backtests** (`crates/tektii/src/{ack_bridge,websocket}.rs`, `crates/protocol/src/`)

13. An acknowledgement releases exactly the event ids it names. Empty, unknown and repeated ones release nothing (`handle_strategy_ack`).
14. An event is marked sent only after `send_to` succeeded for a strategy, or the subscription filter declined it. An engine event that is not forwarded is acknowledged at once (`immediate_ack`), or the engine waits for it.
15. The engine connection opens only after a strategy has attached (`wait_for_strategy`), and a run ends with one `backtest_complete`. Exit status 76 means only that acknowledgements had no ids, and skips the graceful shutdown on purpose.
16. The gateway and the engine are released separately. A new field in `crates/protocol/` is optional or has a serde default. An engine message that does not parse is logged and never acknowledged.

**Everywhere**

17. A new route is added before the `auth_middleware` layer in `src/main.rs`, and `is_public_path` does not grow. Secrets stay in `SecretBox`, with a `Debug` that redacts them, and errors reach clients through `to_api_error`, which scrubs them.
18. Prices, quantities and money are `Decimal`. `f64` appears only where a broker's or the engine's wire format uses it.
19. The log lines under "Do not reword" in `CLAUDE.md` keep their text and file, or the description says so.
20. The pull request title is the commit release-please reads. Removing or renaming a public route, field, event or environment variable needs `!` in it.
21. No test is deleted, ignored or loosened without the description saying so. CI does not run the Python tests in `examples/`, or `smoke-tests/`.

## Risk tier

The highest matching tier wins. The change sets the tier, not the author. The paths are a guide: a change that affects a High area from elsewhere is still High.

| Tier | What | Paths | Maintainer |
| --- | --- | --- | --- |
| High | Exits, order events, state | `crates/core/src/{exit_management,events,state,trailing_stop,adapter}/**` | Reads the diff |
| High | Live orders at a broker | `crates/{alpaca,binance,oanda,saxo}/src/**`, `crates/core/src/http/**`, `crates/core/src/{circuit_breaker,error}.rs` | Reads the diff |
| High | Backtest pacing, wire format | `crates/tektii/src/**`, `crates/protocol/src/**`, `crates/core/src/websocket/**` | Reads the diff |
| High | Public API, auth, startup | `crates/core/src/{api,models}/**`, `crates/core/src/{config,shutdown}.rs`, `src/main.rs`, `openapi.json` | Reads the diff |
| High | CI, images, release | `.github/**`, `docker/**`, `release-please-config.json`, `.release-please-manifest.json` | Reads the diff |
| High | Claude's own rules | `.claude/**`, `CLAUDE.md`, `REVIEW.md` | Reads the diff |
| Medium | Other code and dependencies | everything else under `crates/*/src/**` and `src/**`, `examples/**`, `Cargo.toml`, `Cargo.lock`, `deny.toml` | Reads the summary and evidence |
| Low | Docs, comments, tests that are only added | `docs/**`, other `*.md`, `tests/**`, `crates/*/tests/**` | Skims |

## Do not report

- **A security hole that already exists in `main`.** Do not describe it, or hint at where it is, in a comment or the summary. The summary says only that something needs the maintainer's private attention, through the route in `SECURITY.md`. A hole that the pull request itself adds is a normal finding.
- Style, naming, or anything fmt, clippy or `cargo deny` catches. A stale `openapi.json` fails `tests/openapi_freshness.rs`.
- Generated files (`openapi.json`, `Cargo.lock`, `CHANGELOG.md`), unless they disagree with the code.
- A decision the pull request description states as deliberate.
- Problems that were there before, unless the diff makes them worse.
- More than 3 nits.
