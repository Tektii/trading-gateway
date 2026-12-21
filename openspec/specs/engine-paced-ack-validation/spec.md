# engine-paced-ack-validation Specification

## Purpose
States what the gateway does when a strategy on an engine-paced provider acknowledges engine events without naming them, so a client that does not follow the event-id acknowledgement protocol fails quickly with a stated cause.

## Requirements

### Requirement: Acknowledgements without event ids end the run

On the Tektii provider, the gateway SHALL count an `EventAck` whose `events_processed` is empty when at least one engine event has been delivered to the strategy since the last counted one (or since the run began). When the count reaches three and the strategy has not acknowledged any pending engine event by its id during the run, the gateway SHALL log one ERROR line stating that the strategy acknowledges engine events without event ids and that it must be rebuilt on a client that echoes `event_id`, and SHALL then exit with status code `76`.

#### Scenario: Client never names an event id

- **WHEN** a strategy answers each of the first three engine events delivered to it with an `EventAck` whose `events_processed` is empty
- **THEN** the gateway logs the ERROR line once and exits with status code `76`

#### Scenario: Burst of empty acknowledgements counts once

- **WHEN** one engine event has been delivered and the strategy then sends three empty acknowledgements before any further engine event is delivered
- **THEN** the gateway keeps running

#### Scenario: Several engine events delivered together

- **WHEN** three engine events are delivered before the strategy sends anything, and the strategy then sends three empty acknowledgements
- **THEN** only the first counts and the gateway keeps running

### Requirement: Clients that name event ids are unaffected

Once a strategy has sent an `EventAck` naming the id of at least one engine event awaiting acknowledgement, the gateway SHALL NOT end the run for empty acknowledgements for the rest of that run, including after the strategy reconnects. An empty `EventAck` received before any engine event has been delivered SHALL NOT count toward the condition.

Until a strategy has named an engine event, the gateway cannot tell an empty acknowledgement for a gateway-local event from one for an engine event. A strategy that, before naming any engine event, sends an empty acknowledgement after each of three separate engine deliveries meets the condition even if those acknowledgements were for gateway-local events.

#### Scenario: Slow first event with gateway-local events

- **WHEN** a strategy is slow to handle its first engine event, answers gateway-local events with empty acknowledgements in the meantime after fewer than three separate engine deliveries, and then acknowledges the engine event by id
- **THEN** the gateway keeps running and releases the event to the engine

#### Scenario: Empty acknowledgement before any engine event

- **WHEN** a strategy sends empty acknowledgements for gateway-local events before the first engine event has been delivered
- **THEN** none of them counts toward the condition

#### Scenario: Conforming client later sends empty acknowledgements

- **WHEN** a strategy has acknowledged an engine event by id and later sends an empty acknowledgement after each of any number of further engine deliveries
- **THEN** the gateway keeps running

#### Scenario: Strategy reconnects after acknowledging by id

- **WHEN** a strategy has acknowledged an engine event by id, disconnects, reconnects during the same run and sends empty acknowledgements
- **THEN** the gateway keeps running

### Requirement: Acknowledgements naming unknown ids change nothing

An `EventAck` whose `events_processed` names only ids that match no engine event awaiting acknowledgement SHALL neither count toward the condition nor exempt the strategy from it.

#### Scenario: Unknown id does not exempt

- **WHEN** a strategy sends an `EventAck` naming an id the gateway never delivered, and then answers three separately delivered engine events with empty acknowledgements
- **THEN** the gateway logs the ERROR line and exits with status code `76`

#### Scenario: Unknown ids alone do not end the run

- **WHEN** a strategy answers every engine event with an `EventAck` naming an id the gateway never delivered
- **THEN** the gateway does not exit with status code `76`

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
