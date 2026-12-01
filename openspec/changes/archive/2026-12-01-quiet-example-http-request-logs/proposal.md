## Why

The Python example strategies (`examples/python/ma_crossover`, `examples/python/rsi_momentum`) log one line for every HTTP request the SDK makes. They call `logging.basicConfig(level=INFO)` on the root logger, so `httpx`'s own `HTTP Request: POST … "HTTP/1.1 201 Created"` INFO lines are printed alongside the strategy's.

Measured on one backtest of `ma_crossover` (1,437 trades): 4,310 of the strategy's 10,060 log lines, 43%, were `httpx` request lines, three per trade (two `POST /v1/orders`, one `GET /v1/account`). They repeat what the strategy already logs for each order (`golden cross … submitting BUY`, `order accepted id=…`) and carry nothing a reader of a strategy log uses. These examples are the starting point people copy, so the noise is copied too.

## What Changes

- Both example strategies set the `httpx` logger to `WARNING` when they configure logging, so request lines are not printed at the default `LOG_LEVEL=INFO`. Only `httpx` is touched; no other logger prints per-request lines at `INFO`. A failed request's `httpx` line is hidden too, but the failure still surfaces as the strategy's own warning or as an exception.
- `LOG_LEVEL=DEBUG` brings the request lines back, for someone tracing calls. The check is an exact match on the upper-cased value; a numeric level such as `10` does not count.
- `examples/README.md` notes `LOG_LEVEL` and this behaviour.

Expected effect for the measured run: about 5,750 strategy log lines instead of 10,060.

No gateway code, REST or WebSocket contract, or `openapi.json` change. No provider is affected. Not breaking.

## Non-goals

- Changing what the strategies themselves log per order.
- Changing the SDK's or `httpx`'s logging. The SDK is a separate package; an application chooses its own log levels.
- Tests asserting logger levels. The change is verified by running an example.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

None. The examples are sample code, not part of the gateway's specified behaviour; `.openspec.yaml` sets `skip_specs: true`.

## Impact

- **Code:** `examples/python/ma_crossover/strategy.py` and `examples/python/rsi_momentum/strategy.py` (the logging set-up in `main`), and `examples/README.md`.
- **Downstream:** anything that builds images from these example directories picks the change up on its next build.
