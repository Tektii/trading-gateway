## 1. ma_crossover

- [ ] 1.1 Move the logging set-up in `examples/python/ma_crossover/strategy.py` out of `main` into a small `configure_logging()` function with no behaviour change, called from `main`; verify the existing suite passes (`pytest` in `examples/python/ma_crossover`, as `examples/README.md` describes)
- [ ] 1.2 Write failing tests in `examples/python/ma_crossover/test_strategy.py`: with `LOG_LEVEL` unset, after `configure_logging()` the `httpx` logger's effective level is `WARNING`; with `LOG_LEVEL=DEBUG` it is `DEBUG`. Reset both loggers in the test's teardown. Verify the first test fails against current code
- [ ] 1.3 In `configure_logging()`, set `logging.getLogger("httpx")` to `WARNING` unless the configured level is `DEBUG`; verify the tests from 1.2 pass

## 2. rsi_momentum

- [ ] 2.1 Repeat 1.1 in `examples/python/rsi_momentum/strategy.py`; verify its suite passes
- [ ] 2.2 Repeat 1.2 in `examples/python/rsi_momentum/test_strategy.py`; verify the first test fails
- [ ] 2.3 Repeat 1.3; verify the tests from 2.2 pass

## 3. Document

- [ ] 3.1 In `examples/README.md`, in the section on running a template, add one sentence: the templates read `LOG_LEVEL` (default `INFO`), and HTTP request lines are hidden unless it is `DEBUG`. Verify `grep -n "LOG_LEVEL" examples/README.md` shows it

## 4. Gates

- [ ] 4.1 Run one example end to end against the mock provider as `examples/README.md` describes and place an order; verify its output has the strategy's own order lines and no line containing `httpx: HTTP Request`
- [ ] 4.2 Run `make check`; verify it passes

## 5. Ship

- [ ] 5.1 Open the pull request and work Copilot's review through the `pr-review` skill. Verify every thread is resolved and the pull request is ready to merge; do not merge.
