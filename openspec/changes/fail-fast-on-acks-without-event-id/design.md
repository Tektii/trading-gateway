## Context

See `proposal.md` for motivation. Read from the code:

- `TektiiAckBridge` (`crates/tektii/src/ack_bridge.rs`) holds the engine events awaiting a strategy acknowledgement, each with a `sent` flag set by `mark_sent` once the frame has been delivered to the strategy. `handle_strategy_ack` returns early on an empty id list.
- The bridge is created inside `TektiiWebSocketProvider::connect` (`crates/tektii/src/websocket.rs`), which runs in a background task spawned by `main` and only after a strategy has attached. `main` holds no handle to the bridge when it starts serving. The bridge lives for one engine connection; the Tektii provider does not reconnect to the engine, so that is one run.
- A current client sends an empty `EventAck` only for gateway-local events (connection, data-freshness, error, rate-limit), which carry no engine id.
- The gateway connects to the engine only after a strategy has connected, so the strategy's acknowledgement of its own `connection` event arrives before any engine event has been delivered.
- The engine continues after each acknowledgement timeout and sends the next event, so a client that never names an id still receives a new engine event every timeout window. Events it never releases stay pending in the bridge.
- The binary has no exit path of its own today: `main` returns when the HTTP server shuts down on SIGINT/SIGTERM.
- The test harness (`spawn_test_gateway`) runs the router and registry over a mock adapter. It does not run `main` and installs no acknowledgement bridge.

## Goals / Non-Goals

**Goals:**

- Zero effect on a client that names ids, including a slow one.
- One signal an orchestrator can read without parsing log text.

**Non-Goals:**

- Everything under Non-goals in the proposal.

## Decisions

### 1. Count empty acknowledgements that follow a new engine delivery

The bridge keeps three pieces of state for its lifetime: whether the check is disarmed, whether an engine event has been delivered since the last counted empty acknowledgement, and a count.

- `mark_sent` newly marking an event delivered sets the "delivered since" flag.
- An empty acknowledgement while the check is armed and the flag is set clears the flag and increments the count. An empty acknowledgement while the flag is clear does nothing.
- At three, the bridge raises the condition (decision 2). Raising is idempotent; further empty acknowledgements change nothing.

Why not simply count empty acknowledgements: a current client that handles frames concurrently and is slow on its first event could answer a burst of gateway-local events with legitimate empty acknowledgements. Requiring a new engine delivery before each count means a burst counts once, and a legacy client still counts once per engine event.

Why not a per-event "answered" flag (count against the oldest uncounted delivered event): the engine keeps sending on timeout, and may send several events in one tick, so several delivered events are pending almost at once and a burst of three empties would then count three times. The single flag is less state and stricter.

Why three: one or two could be coincidence with gateway-local events during start-up; three separate engine deliveries each followed by an empty acknowledgement, from a client that has never acknowledged an engine event by id, is a client that does not speak the protocol. It costs two engine timeout windows against the engine's 24.

Alternative considered: *detect on the first empty acknowledgement after an engine delivery.* Fastest, but a single gateway-local event during a slow first candle would end a healthy run.

### 2. What disarms the check

An acknowledgement disarms the check, for the life of the bridge, when at least one id it names matches a pending engine event: one already delivered (released now) or one still in the `mark_sent` micro-race (recorded as acknowledged, released on delivery).

An acknowledgement naming only unknown ids neither disarms nor counts. Such a client is not pacing the engine; it keeps the existing WARN per unknown id and ends on the engine's own halt, which the proposal leaves out of scope.

The state is per run, not per strategy connection: a strategy that reconnects mid-run keeps its disarmed (or armed) state, because the bridge outlives the strategy connection.

### 3. Raise the condition through a cancellation token owned by the binary

`main` creates a `CancellationToken` for this one purpose before it builds the provider, passes a clone to the Tektii provider's constructor, and the provider clones it into each bridge it creates. On the condition the bridge logs the ERROR line and cancels the token. `main` serves until either its shutdown signal or this token fires, runs the existing shutdown sequence either way, and when the token fired logs one INFO line and returns `ExitCode::from(76)`.

Why a token created in `main` and not a channel created with the bridge: the bridge does not exist when `main` starts serving and is created in a task `main` does not await. A token made up front needs no hand-back, is created whether or not the `tektii` feature is compiled (it then never fires), and cancelling twice is harmless.

Why the bridge logs the ERROR line: it holds the context, and the line is written at the moment of detection even if shutdown is slow.

Why through `main` and not `std::process::exit` in the bridge: the provider crate should not terminate the process; the binary owns its exit, and the existing shutdown sequence still runs.

### 4. End the run by exiting with a dedicated status

Why exit, not only log: the run cannot succeed, and each further engine event costs a full timeout. Why a status code: where the gateway runs as a container beside the strategy and engine, a container's exit status is reported by the platform as structured data attributed to that container, while its log lines are free text that may be filtered, sampled or reworded. `76` is `EX_PROTOCOL` in the BSD `sysexits` convention ("remote error in protocol"), which is what this is, and the gateway uses no other non-zero status deliberately (a start-up failure returns `1`).

Alternatives considered:

- *Close the engine connection and let the engine fail the run.* The engine then reports a dropped connection, which reads as a gateway fault and still needs log parsing to explain.
- *Send the strategy a WebSocket `error` event with a new code.* A contract change read only by clients that already do not follow the contract.

### 5. Test at the bridge and the registry; verify the exit by running it

Automated tests cover the counting and disarm rules in the bridge, and one integration test drives a real `TektiiAckBridge` through the harness's WebSocket acknowledgement path and asserts the token is cancelled. The exit status and the log line are verified once by running the binary against an engine with a client that acknowledges everything empty.

Why not an automated test of the exit status: nothing in the test suite runs `main`, and making it runnable in-process means extracting it into a library function, a refactor larger than this change. The part `main` adds is a `select` and a return value.

Why no test of the log line: log text and level are verified by running, not by capturing subscriber output.

## Risks / Trade-offs

- **A conforming client is ended wrongly** → needs a client that handles frames concurrently, has not yet acknowledged any engine event by id, and sends an empty acknowledgement after each of three separate engine deliveries. A client that handles frames in order cannot meet it: its acknowledgement of the first engine event precedes any later empty one. Any real acknowledgement disarms the check for the run. Covered by tests for the slow-first-event case.
- **A client that mixes empty and id-bearing acknowledgements from the start** is never flagged → intended; it is pacing the engine, and unknown ids are already logged.
- **The exit path in `main` has no automated test** → it is a few lines, and a regression shows as the old slow failure, not a wrong result. Verified by a manual run before the pull request.
- **An orchestrator keyed on the engine's halt message for this case** sees a different first failure → called out under Impact; the exit status is documented in `README.md`.
- **The engine is still mid-timeout when the gateway exits** and may log its own connection error → expected; the gateway's exit comes first and is the stated cause.
