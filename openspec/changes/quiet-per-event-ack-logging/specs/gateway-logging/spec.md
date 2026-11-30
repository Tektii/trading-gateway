## Purpose

States what the gateway logs at its default level on the event-acknowledgement path, so gateway log volume does not grow with the number of events a strategy acknowledges.

## ADDED Requirements

### Requirement: Acknowledgement forwarding is silent at the default level

At the default log level (`RUST_LOG` unset, equivalent to `info`) the gateway SHALL NOT emit a log line for a successfully handled strategy event acknowledgement. Receiving the acknowledgement from the strategy, handing it to the acknowledgement bridge, releasing it from the bridge, and writing it to the engine SHALL each be logged at DEBUG.

#### Scenario: Strategy acknowledges an event batch

- **WHEN** a strategy sends `EventAck` for a batch of events and the gateway forwards it to the engine, with the log level at `info`
- **THEN** the gateway emits no log line for that acknowledgement, and the engine receives the acknowledgement as before

#### Scenario: Long backtest

- **WHEN** a backtest through the Tektii provider acknowledges 43,200 event batches at the default log level
- **THEN** the number of log lines the gateway emits does not depend on the number of batches

#### Scenario: Debug level restores the trail

- **WHEN** the gateway runs with `RUST_LOG=debug`
- **THEN** each forwarded acknowledgement logs `Received EventAck from strategy`, `Forwarding strategy ACK to bridge`, `Forwarded strategy ACK to engine` and `Sent EventAck to engine`

### Requirement: Acknowledgement failures stay visible

At the default log level the gateway SHALL still log failures on the acknowledgement path at their existing levels.

#### Scenario: Engine acknowledgement channel closed

- **WHEN** the bridge releases an acknowledgement and the channel to the engine is closed
- **THEN** the gateway logs `Engine ACK channel closed, dropping ACK` at WARN

#### Scenario: Write to the engine fails

- **WHEN** writing an acknowledgement to the engine WebSocket fails
- **THEN** the gateway logs `Failed to send EventAck to engine` at ERROR
