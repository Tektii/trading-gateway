## ADDED Requirements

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
