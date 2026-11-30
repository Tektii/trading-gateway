## Purpose

States what the gateway does when a strategy on an engine-paced provider acknowledges engine events without naming them, so a client that does not follow the event-id acknowledgement protocol fails quickly with a stated cause.

## ADDED Requirements

### Requirement: Acknowledgements without event ids end the run

On the Tektii provider, when a strategy has sent no `EventAck` naming an event id and has answered three different delivered engine events with an `EventAck` whose `events_processed` is empty, the gateway SHALL log one ERROR line stating that the strategy acknowledges engine events without event ids and that it must be rebuilt on a client that echoes `event_id`, and SHALL then exit with status code `76`.

#### Scenario: Client never names an event id

- **WHEN** a strategy answers each of the first three engine events delivered to it with an `EventAck` whose `events_processed` is empty
- **THEN** the gateway logs the ERROR line once and exits with status code `76`

#### Scenario: Detection does not wait for the engine's halt

- **WHEN** the engine sends its next event after each 5-second acknowledgement timeout and the strategy answers every event with an empty `EventAck`
- **THEN** the gateway exits within 15 seconds of delivering the first engine event

### Requirement: Clients that name event ids are unaffected

Once a strategy has sent an `EventAck` naming at least one event id, the gateway SHALL NOT end the run for empty acknowledgements for the rest of that run. An empty `EventAck` received while no delivered engine event is awaiting acknowledgement SHALL NOT count toward the condition.

#### Scenario: Slow first event with gateway-local events

- **WHEN** a strategy takes 30 seconds to handle its first engine event, answers several gateway-local events with empty acknowledgements in the meantime, and then acknowledges the engine event by id
- **THEN** the gateway keeps running and releases the event to the engine

#### Scenario: Empty acknowledgement before any engine event

- **WHEN** a strategy sends empty acknowledgements for gateway-local events before the first engine event has been delivered
- **THEN** none of them counts toward the condition

#### Scenario: Conforming client later sends empty acknowledgements

- **WHEN** a strategy has acknowledged an engine event by id and later sends any number of empty acknowledgements while engine events are pending
- **THEN** the gateway keeps running

### Requirement: Status code 76 has one meaning

The gateway SHALL exit with status code `76` only for the condition in this capability.

#### Scenario: Clean end of backtest

- **WHEN** a backtest completes and the gateway is stopped
- **THEN** the gateway's exit status is not `76`

### Requirement: Other providers are unaffected

On providers that are not engine-paced, the gateway SHALL NOT end a run because of empty acknowledgements.

#### Scenario: Live provider

- **WHEN** a strategy connected through a live provider sends only empty acknowledgements
- **THEN** the gateway keeps running
