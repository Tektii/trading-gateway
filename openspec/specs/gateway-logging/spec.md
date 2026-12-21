# gateway-logging Specification

## Purpose
States what the gateway logs at its default level on its hot paths, event acknowledgement and order submission, so gateway log volume grows with neither the number of events a strategy acknowledges nor the number of orders it submits.

## Requirements

### Requirement: Acknowledgement forwarding is silent at the default level

At the default log level (`RUST_LOG` unset, equivalent to `info`) the gateway SHALL NOT emit a log line for a successfully handled strategy event acknowledgement. Receiving the acknowledgement from the strategy, handing it to the acknowledgement bridge, releasing it from the bridge (immediately, or deferred until delivery of the event is confirmed), and writing it to the engine SHALL each be logged at DEBUG.

#### Scenario: Strategy acknowledges an event batch

- **WHEN** a strategy sends `EventAck` for a batch of events and the gateway forwards it to the engine, with the log level at `info`
- **THEN** the gateway emits no log line for that acknowledgement, and the engine receives the acknowledgement as before

#### Scenario: Log volume does not grow with acknowledgements

- **WHEN** two otherwise identical backtests through the Tektii provider acknowledge N and 2N event batches at the default log level
- **THEN** the gateway emits the same number of log lines in both

### Requirement: Acknowledgement failures stay visible

At the default log level the gateway SHALL still log failures on the acknowledgement path at their existing levels.

#### Scenario: Engine acknowledgement channel closed

- **WHEN** the bridge releases an acknowledgement and the channel to the engine is closed
- **THEN** the gateway logs the dropped acknowledgement at WARN

#### Scenario: Write to the engine fails

- **WHEN** writing an acknowledgement to the engine WebSocket fails
- **THEN** the gateway logs the failure at ERROR

### Requirement: Order submission is silent at the default level

At the default log level (`RUST_LOG` unset, equivalent to `info`) the gateway SHALL NOT emit a log line for an order that a provider accepts. The accepted submission SHALL be logged at DEBUG, with the order id, correlation id, symbol, side, order type, quantity and status it carries today.

#### Scenario: Strategy submits an order

- **WHEN** a strategy submits a valid order with no stop-loss or take-profit, the provider accepts it, and the log level is `info`
- **THEN** the gateway emits no log line for that order, and the response carries the order handle with its id, status and correlation id as before

#### Scenario: Log volume does not grow with orders

- **WHEN** two otherwise identical runs submit N and 2N plain orders at the default log level
- **THEN** the gateway emits the same number of log lines in both

#### Scenario: Line restored for one module

- **WHEN** the gateway runs with `RUST_LOG=info,tektii_gateway_core::api::routes=debug` and a strategy submits an order the provider accepts
- **THEN** the gateway logs the submission with its order id and correlation id

#### Scenario: Submissions are still counted

- **WHEN** a provider accepts an order at the default log level
- **THEN** the submitted-orders counter and the submit-duration histogram are updated as before

### Requirement: Order submission failures stay visible

At the default log level the gateway SHALL still log a failed or rejected order submission, and the registration of stop-loss and take-profit exits for an accepted order, at their existing levels.

#### Scenario: Provider rejects an order

- **WHEN** a provider rejects a submitted order
- **THEN** the gateway returns the error response and logs what it logged for that rejection before this requirement

#### Scenario: Order with exits

- **WHEN** a provider accepts an order that carries a stop-loss or a take-profit
- **THEN** the gateway logs the exit registration at INFO, and a failure to place a replayed exit at ERROR
