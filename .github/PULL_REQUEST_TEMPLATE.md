## What

<!-- Brief description of the change -->

## Why

<!-- Link to issue or explain motivation -->

## Evidence

<!-- Each command you ran and its result, including any that failed or were skipped.
     `make check` runs the format, lint, test and audit checks. -->

- New dependencies: <!-- name each one, or "none" -->
- Tests deleted, ignored or loosened: <!-- name each one and why, or "none" -->
- Not checked: <!-- what you did not verify -->

## Broker impact

<!-- Which adapters does this affect? All / specific / none -->

## Broker validation

<!-- Required when crates/{alpaca,oanda,saxo,core}/src or src/main.rs changed: one
     "### <Broker>" block for each, from a run against its test environment.
     The format is in CONTRIBUTING.md, "Broker Validation". Otherwise: "none". -->

## Checklist

- [ ] OpenAPI spec regenerated if routes changed (`cargo run --bin openapi-export`)
- [ ] No new `unwrap()` or `expect()` in non-test code
