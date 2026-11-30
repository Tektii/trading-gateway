## Context

See `proposal.md` for motivation. Read from the code:

- `TektiiAckBridge` (`crates/tektii/src/ack_bridge.rs`) holds the engine events awaiting a strategy acknowledgement, each with a `sent` flag set once the frame has been delivered to the strategy. `handle_strategy_ack` returns early on an empty id list.
- A current client sends an empty `EventAck` only for gateway-local events (connection, data-freshness, error, rate-limit), which carry no engine id.
- The gateway connects to the engine only after a strategy has connected, so the strategy's acknowledgement of its own `connection` event arrives while no engine event is pending.
- The engine continues after each acknowledgement timeout and sends the next event, so a client that never names an id still receives a new engine event every timeout window.
- The binary has no exit path of its own today: `main` returns when the HTTP server shuts down on SIGINT/SIGTERM.

## Goals / Non-Goals

**Goals:**

- Zero effect on a client that names ids, including a slow one.
- One signal an orchestrator can read without parsing log text.

**Non-Goals:**

- Everything under Non-goals in the proposal.

## Decisions

### 1. Count answered engine events, not empty acknowledgements

The bridge keeps two pieces of state: whether any acknowledgement naming an id has ever arrived, and a count of delivered engine events that have been "answered empty". An empty acknowledgement arriving while at least one delivered, not-yet-counted engine event is pending marks the oldest such event as counted and increments the count. At three, with no id-bearing acknowledgement ever seen, the bridge raises the condition once.

Why not simply count empty acknowledgements: a current client that is slow on its first event (a long warm-up in the candle handler) could receive several gateway-local events meanwhile and answer each with a legitimate empty acknowledgement. Tying each count to a different delivered engine event means that client would also have to sit unanswered across three engine events, and it is disarmed for good by its first real acknowledgement.

Why three: one or two could be coincidence with gateway-local events during start-up; three different engine events each followed by an empty acknowledgement, from a client that has never once named an id, is a client that does not speak the protocol. It costs two engine timeout windows (about 10 s) against the engine's 24.

Alternative considered: *detect on the first empty acknowledgement while an engine event is pending.* Fastest, but a single gateway-local event during a slow first candle would end a healthy run.

### 2. End the run by exiting with a dedicated status

On the condition, the bridge sends on a one-shot channel created with it; the binary awaits that channel alongside its shutdown signal, logs the ERROR line and returns `ExitCode::from(76)` after the normal shutdown sequence.

Why exit, not only log: the run cannot succeed, and each further engine event costs a full timeout. Why a status code: where the gateway runs as a container beside the strategy and engine, a container's exit status is reported by the platform as structured data attributed to that container, while its log lines are free text that may be filtered, sampled or reworded. `76` is `EX_PROTOCOL` in the BSD `sysexits` convention ("remote error in protocol"), which is what this is, and the gateway uses no other non-zero status deliberately (a start-up failure returns `1`).

Why through `main` and not `std::process::exit` in the bridge: the provider crate should not terminate the process; the binary owns its exit, and the existing shutdown sequence still runs.

Alternatives considered:

- *Close the engine connection and let the engine fail the run.* The engine then reports a dropped connection, which reads as a gateway fault and still needs log parsing to explain.
- *Send the strategy a WebSocket `error` event with a new code.* A contract change read only by clients that already do not follow the contract.

## Risks / Trade-offs

- **A conforming client is ended wrongly** → needs three different engine events answered empty with no id ever named; any real acknowledgement disarms the check permanently. Covered by tests for the slow-first-event case.
- **A client that mixes empty and id-bearing acknowledgements from the start** is never flagged → intended; it is pacing the engine, and unknown ids are already logged.
- **An orchestrator keyed on the engine's halt message for this case** sees a different first failure → called out under Impact; the exit status is documented in `README.md`.
- **The engine is still mid-timeout when the gateway exits** and may log its own connection error → expected; the gateway's exit comes first and is the stated cause.
