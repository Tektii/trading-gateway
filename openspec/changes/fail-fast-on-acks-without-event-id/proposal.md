## Why

A strategy built on a client that acknowledges events without naming them can no longer complete a backtest through the Tektii provider, and nothing tells its author why.

Since the acknowledgement bridge moved to strict-ID release (#116), an `EventAck` releases exactly the engine events whose `event_id` it lists in `events_processed`; an `EventAck` with an empty list releases nothing. That is correct for a current client, which sends an empty list only for gateway-local events. But an older client (for example one written before the gateway echoed `event_id` on outbound frames, #115) acknowledges every engine event with an empty list. The gateway drops each one silently (`crates/tektii/src/ack_bridge.rs`, the empty-list early return, logged at TRACE). The engine sees no acknowledgement at all, waits out its timeout on every event, and after its start-up allowance (24 events at 5 s each, two minutes) halts the run with an error that reads as a strategy that never started.

The gateway is the only component that can tell the two cases apart: it sees a strategy that is connected, receiving engine events and answering each one, only without an id. Today it says nothing and lets the run die slowly of a different-looking cause.

## What Changes

- **The gateway detects a strategy that acknowledges engine events without event ids.** Tektii provider only. The condition is: the strategy has not acknowledged any pending engine event by its id during the run, and three times it has sent an empty acknowledgement after a new engine event was delivered to it. A burst of empty acknowledgements after one delivery counts once.
- **On detection the gateway ends the run at once**, in place of the engine's two-minute wait: it logs one ERROR line naming the cause and the remedy (rebuild the strategy on a client that echoes `event_id`), then exits with status code `76`. With the engine's 5 s acknowledgement window the condition is met about 10 s after the first engine event.
- **Exit status `76` is a documented, stable signal** meaning "the strategy's acknowledgements do not follow the event-id protocol". An orchestrator running the gateway beside a strategy can map it to a precise failure reason. The gateway uses it for nothing else.
- A client that names event ids is never affected, however slow it is: one acknowledgement naming a pending engine event's id disarms the check for the rest of the run, across strategy reconnects. Live providers are unaffected: acknowledgements do not pace them.
- No change to the REST or WebSocket contract. `openapi.json` is untouched.

Not breaking: a strategy that meets the condition already cannot complete a run. It now fails in seconds with a stated cause.

## Non-goals

- **Accepting acknowledgements without ids again**, by position or otherwise. Strict-ID release stays; #116 records why positional release was removed.
- **A new WebSocket error event or error code** telling the strategy itself. The clients concerned predate it and the run is ending; the log line and exit status carry the cause.
- **Detecting other acknowledgement faults**: a client that sends no acknowledgements at all, or names unknown ids. The engine's own timeout halt covers silence; unknown ids are already logged at WARN, and naming one neither counts toward this condition nor exempts a client from it.
- **Making the threshold configurable.** Three is a constant.
- **How an orchestrator presents the failure to its user.** Out of this repository.

## Capabilities

### New Capabilities

- `engine-paced-ack-validation`: what the gateway does when a strategy on an engine-paced provider acknowledges engine events without naming them.

### Modified Capabilities

None. `gateway-logging` covers per-acknowledgement log lines on the success path; the one line added here is a failure line and is specified in the new capability.

## Impact

- **Providers:** Tektii only.
- **Code:** `crates/tektii/src/ack_bridge.rs` (count the condition, log it, raise it), `crates/tektii/src/websocket.rs` (the provider takes a cancellation token from the binary and hands it to the bridge; see `design.md`), and `src/main.rs` (create the token, stop on it, exit `76`).
- **Tests:** unit tests in `ack_bridge.rs`; integration tests beside `tests/e2e_engine_event_id_echo.rs` that drive a real bridge through the WebSocket acknowledgement path with a client that sends empty acknowledgements. The exit status itself is verified by running the binary, not by an automated test.
- **Docs:** `README.md` ("WebSocket API" → "Client → Server Messages") gains the acknowledgement rule and the exit status with its meaning.
- **Public API:** none.
- **Operational:** a run that used to end after about two minutes with the engine's acknowledgement-threshold error now ends after about ten seconds with the gateway exiting `76`. Anything that classifies failed runs by the engine's error for this case will see the gateway's exit first.
