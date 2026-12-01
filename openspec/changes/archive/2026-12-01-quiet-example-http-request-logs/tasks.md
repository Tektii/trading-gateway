## 1. ma_crossover

- [x] 1.1 In `main` in `examples/python/ma_crossover/strategy.py`, directly after `logging.basicConfig(...)`, set `logging.getLogger("httpx")` to `WARNING` unless the upper-cased `LOG_LEVEL` is exactly `DEBUG`. Keep it inline: no helper function, no new tests. Verify `grep -n '"httpx"' examples/python/ma_crossover/strategy.py` shows the line

## 2. rsi_momentum

- [x] 2.1 Repeat 1.1 in `examples/python/rsi_momentum/strategy.py`; verify with the same grep on that file

## 3. Document

- [x] 3.1 In `examples/README.md`, in the section on running a template, add one sentence: the templates read `LOG_LEVEL` (default `INFO`), and HTTP request lines are hidden unless it is `DEBUG`. Verify `grep -n "LOG_LEVEL" examples/README.md` shows it

## 4. Gates

- [x] 4.1 Run one backtest of `ma_crossover` end to end at the default `LOG_LEVEL`, comparable to the run measured in the proposal; verify the strategy's output has its own order lines, no line containing `httpx: HTTP Request`, and a total near the proposal's estimate of 5,750 lines. Done with a stand-in order-placing strategy with the same logging set-up, since the templates place no trades on the local dataset: 0 request lines at `INFO`, 28 at `DEBUG`, own order lines intact; the 5,750-line total was not reproduced
- [x] 4.2 Run `pytest -q` in `examples/python/ma_crossover` and in `examples/python/rsi_momentum`, as `examples/README.md` describes; verify both suites pass

## 5. Ship

- [x] 5.1 Open the pull request and work Copilot's review through the `pr-review` skill. Verify every thread is resolved and the pull request is ready to merge; do not merge.
