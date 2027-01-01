"""Minimal tests for the RSI momentum template.

Run with: pip install -e .[test] && pytest -q
"""

from __future__ import annotations

import json
from decimal import Decimal

import httpx
import pytest
import respx

from tektii import AsyncTradingGateway, CandleEvent, OrderEvent

from strategy import (
    Config,
    RsiMomentumStrategy,
    RsiState,
    StrategyState,
    Zone,
    _rsi_from_avgs,
    bracket_prices,
    classify_zone,
)


def _config(
    *,
    equity_fraction: Decimal = Decimal("0.10"),
    period: int = 3,
    oversold: Decimal = Decimal("30"),
    overbought: Decimal = Decimal("70"),
    timeframe: str = "1m",
    stop_loss_pct: Decimal | None = None,
    take_profit_pct: Decimal | None = None,
) -> Config:
    """A test Config. The template is symbol-agnostic, so there is no symbol
    to configure — it trades whatever stream it receives.
    """
    return Config(
        equity_fraction=equity_fraction,
        period=period,
        oversold=oversold,
        overbought=overbought,
        timeframe=timeframe,
        stop_loss_pct=stop_loss_pct,
        take_profit_pct=take_profit_pct,
    )


def _mock_capabilities(respx_mock: respx.MockRouter) -> None:
    """Mock ``GET /v1/capabilities``. The SDK fetches it once per client before
    the first order to check the provider supports the order type, so every
    test that expects a ``POST /v1/orders`` needs it.
    """
    respx_mock.get("/v1/capabilities").mock(
        return_value=httpx.Response(
            200,
            json={
                "features": [],
                "position_mode": "HEDGING",
                "supported_asset_classes": ["CRYPTO"],
                "supported_order_types": ["MARKET"],
            },
        )
    )


def _account(equity: str = "85000") -> dict:
    """A minimal /v1/account payload. ``quantity_for_notional`` reads ``equity``
    to size by fraction; the other fields just satisfy the model.
    """
    return {
        "balance": equity,
        "currency": "USD",
        "equity": equity,
        "margin_available": equity,
        "margin_used": "0",
        "unrealized_pnl": "0",
    }


def _order_event(
    event: str,
    side: str,
    symbol: str = "EUR/USD",
    *,
    order_id: str = "ord_1",
    filled: str = "100.00",
) -> OrderEvent:
    return OrderEvent.model_validate(
        {
            "type": "order",
            "timestamp": "2026-04-20T10:00:00Z",
            "event": event,
            "order": {
                "id": order_id,
                "symbol": symbol,
                "side": side,
                "quantity": "100.00",
                "filled_quantity": filled,
                "remaining_quantity": "0",
                "status": "FILLED",
                "order_type": "MARKET",
                "time_in_force": "GTC",
                "created_at": "2026-04-20T10:00:00Z",
                "updated_at": "2026-04-20T10:00:00Z",
            },
        }
    )


def _bar(close: str, *, timestamp: str = "2026-04-20T10:00:00Z") -> dict:
    return {
        "symbol": "EUR/USD",
        "provider": "mock",
        "timeframe": "1m",
        "timestamp": timestamp,
        "open": close,
        "high": close,
        "low": close,
        "close": close,
        "volume": "1000",
    }


def _candle(close: str, symbol: str = "EUR/USD") -> CandleEvent:
    return CandleEvent.model_validate(
        {
            "type": "candle",
            "timestamp": "2026-04-20T10:00:00Z",
            "bar": {
                "symbol": symbol,
                "provider": "mock",
                "timeframe": "1m",
                "timestamp": "2026-04-20T10:00:00Z",
                "open": close,
                "high": close,
                "low": close,
                "close": close,
                "volume": "1000",
            },
        }
    )


def test_rsi_all_gains_saturates_at_100() -> None:
    # With avg_loss == 0, the guard returns 100 without dividing.
    assert _rsi_from_avgs(Decimal("5"), Decimal("0")) == Decimal(100)


def test_rsi_state_produces_zero_on_monotonic_decline() -> None:
    rsi = RsiState(period=3)
    # 3+1 closes declining by a constant: all losses, zero gains -> RSI = 0.
    assert rsi.update(Decimal("100")) is None
    assert rsi.update(Decimal("95")) is None
    assert rsi.update(Decimal("90")) is None
    value = rsi.update(Decimal("85"))
    assert value == Decimal(0)


def test_classify_zone_boundaries() -> None:
    oversold, overbought = Decimal("30"), Decimal("70")
    assert classify_zone(Decimal("25"), oversold, overbought) == Zone.OVERSOLD
    assert classify_zone(Decimal("30"), oversold, overbought) == Zone.OVERSOLD
    assert classify_zone(Decimal("50"), oversold, overbought) == Zone.NEUTRAL
    assert classify_zone(Decimal("70"), oversold, overbought) == Zone.OVERBOUGHT
    assert classify_zone(Decimal("85"), oversold, overbought) == Zone.OVERBOUGHT


def test_bracket_prices_handles_none_and_pct() -> None:
    sl, tp = bracket_prices(Decimal("100"), None, None)
    assert sl is None and tp is None

    sl, tp = bracket_prices(Decimal("100"), Decimal("0.02"), Decimal("0.05"))
    assert sl == Decimal("98.00")
    assert tp == Decimal("105.00")


def test_config_defaults_to_equity_fraction(monkeypatch: pytest.MonkeyPatch) -> None:
    """The template sizes by a fraction of equity, not a fixed unit quantity.

    With nothing configured, ``ORDER_EQUITY_FRACTION`` defaults to 0.10 (10%
    of equity) and there is no longer a fixed ``quantity`` field. A stray
    SYMBOL in the environment is still ignored (the template is
    symbol-agnostic).
    """
    monkeypatch.setenv("SYMBOL", "C:BTCUSD")
    cfg = Config.from_env()
    assert not hasattr(cfg, "symbol")
    assert not hasattr(cfg, "quantity")
    assert cfg.equity_fraction == Decimal("0.10")
    # The other defaults still load.
    assert cfg.period == 14
    assert cfg.oversold == Decimal("30")


def test_config_rejects_non_positive_equity_fraction(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv("ORDER_EQUITY_FRACTION", "0")
    with pytest.raises(SystemExit):
        Config.from_env()


@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_trades_on_subscribed_symbol_without_config(
    respx_mock: respx.MockRouter,
) -> None:
    """Regression for the silent no-trade bug: with no symbol configured, the
    strategy must trade whatever instrument the stream delivers — here a
    crypto symbol that never matched the old `F:EURUSD` default — and submit
    the order on that same symbol.
    """
    # Warm-up fetches history on the stream's symbol; return none so the
    # strategy cold-starts off the live bars below.
    bars_route = respx_mock.get(url__regex=r".*/v1/bars/.*").mock(
        return_value=httpx.Response(200, json=[])
    )
    respx_mock.get("/v1/account").mock(
        return_value=httpx.Response(200, json=_account())
    )
    _mock_capabilities(respx_mock)
    route = respx_mock.post("/v1/orders").mock(
        return_value=httpx.Response(201, json={"id": "ord_1", "status": "PENDING"}),
    )

    cfg = _config()
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = RsiMomentumStrategy(gw, cfg)
        # Monotonic decline → RSI = 0 → oversold entry, on a symbol the old
        # default would have filtered out entirely.
        for close in ("100", "95", "90", "85"):
            await strat.on_candle(_candle(close, symbol="C:BTCUSD"))

    assert route.called, "expected a BUY even though no symbol was configured"
    body = json.loads(route.calls.last.request.content)
    assert body["side"] == "buy"
    assert body["symbol"] == "C:BTCUSD", "order must target the stream's symbol"
    assert strat._state == StrategyState.LONG
    # Lazy warm-up must fire exactly once, not on every candle.
    assert bars_route.call_count == 1


@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_oversold_entry_sizes_by_equity_fraction(
    respx_mock: respx.MockRouter,
) -> None:
    """The entry is sized by a fraction of account equity, not a fixed unit
    quantity. With equity 85,000 and the default 10% fraction, the signal-bar
    close of 85 yields qty = 85000 * 0.10 / 85 = 100. The signal close is
    passed as the reference price, so NO quote endpoint is hit (an unmocked
    request would make respx raise).

    SL/TP are still derived from the signal-bar close.
    """
    respx_mock.get(url__regex=r".*/v1/bars/.*").mock(
        return_value=httpx.Response(200, json=[])
    )
    respx_mock.get("/v1/account").mock(
        return_value=httpx.Response(200, json=_account(equity="85000"))
    )
    _mock_capabilities(respx_mock)
    route = respx_mock.post("/v1/orders").mock(
        return_value=httpx.Response(
            201,
            json={"id": "ord_1", "status": "PENDING"},
        )
    )

    cfg = _config(stop_loss_pct=Decimal("0.02"), take_profit_pct=Decimal("0.05"))
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = RsiMomentumStrategy(gw, cfg)
        for close in ("100", "95", "90", "85"):
            await strat.on_candle(_candle(close))

    assert route.called, "expected a POST /v1/orders on oversold entry"
    body = json.loads(route.calls.last.request.content)
    assert body["side"] == "buy"
    assert body["symbol"] == "EUR/USD"
    # equity * fraction / price = 85000 * 0.10 / 85 = 100 (not the old 0.01).
    assert body["quantity"] == "100.00"
    # SL/TP off the signal-bar close (85) with 2% / 5%.
    assert body["stop_loss"] == "83.30"
    assert body["take_profit"] == "89.25"
    assert strat._state == StrategyState.LONG


@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_exit_sells_entered_quantity_not_recomputed(
    respx_mock: respx.MockRouter,
) -> None:
    """Sizing is dynamic per-entry, so the exit must sell the *stored* entry
    quantity, not a quantity recomputed at the exit bar — otherwise it would
    not flatten the position. No account route is registered: a wrongful
    re-size on exit would make respx raise on the unmocked GET.
    """
    _mock_capabilities(respx_mock)
    route = respx_mock.post("/v1/orders").mock(
        return_value=httpx.Response(201, json={"id": "ord_1", "status": "PENDING"}),
    )

    cfg = _config()
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = RsiMomentumStrategy(gw, cfg)
        strat._state = StrategyState.LONG
        strat._position_qty = Decimal("100.00")
        await strat._exit_long(symbol="EUR/USD", rsi=Decimal("75"))

    assert route.called, "expected a SELL on the overbought exit"
    body = json.loads(route.calls.last.request.content)
    assert body["side"] == "sell"
    assert body["quantity"] == "100.00", "exit must flatten the entered quantity"
    assert strat._state == StrategyState.FLAT


@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_entry_to_exit_round_trip_sells_entered_quantity(
    respx_mock: respx.MockRouter,
) -> None:
    """Full lifecycle through the state machine: oversold entry stores the
    sized quantity, the BUY fill leaves it LONG, and the overbought exit sells
    exactly what was entered (not a re-size at the exit-bar price).

    Uses a non-default fraction so a hardcoded 0.10 would be caught:
    equity 85,000 * 0.25 / signal close 85 = 250 units.
    """
    respx_mock.get(url__regex=r".*/v1/bars/.*").mock(
        return_value=httpx.Response(200, json=[])
    )
    respx_mock.get("/v1/account").mock(
        return_value=httpx.Response(200, json=_account(equity="85000"))
    )
    _mock_capabilities(respx_mock)
    route = respx_mock.post("/v1/orders").mock(
        return_value=httpx.Response(201, json={"id": "ord_1", "status": "PENDING"}),
    )

    cfg = _config(equity_fraction=Decimal("0.25"))
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = RsiMomentumStrategy(gw, cfg)
        # Monotonic decline → RSI = 0 → oversold entry at close=85.
        for close in ("100", "95", "90", "85"):
            await strat.on_candle(_candle(close))
        assert strat._state == StrategyState.LONG
        assert strat._position_qty == Decimal("250.00")

        # The BUY fill changes nothing: the accepted entry already did.
        strat.on_order(_order_event("ORDER_FILLED", "BUY"))
        assert strat._state == StrategyState.LONG

        # Rally drives RSI from oversold through NEUTRAL into OVERBOUGHT
        # (zone *entry*), firing the exit.
        for close in ("100", "200"):
            await strat.on_candle(_candle(close))

    assert route.call_count == 2, "expected a BUY entry and a SELL exit"
    buy = json.loads(route.calls[0].request.content)
    sell = json.loads(route.calls[-1].request.content)
    assert buy["side"] == "buy"
    assert sell["side"] == "sell"
    assert buy["quantity"] == "250.00"
    assert sell["quantity"] == buy["quantity"], "exit must flatten the entered quantity"
    assert strat._state == StrategyState.FLAT


@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_entry_reject_keeps_flat(respx_mock: respx.MockRouter) -> None:
    """A rejected entry submit must NOT leave the strategy LONG —
    a 422 ORDER_REJECTED keeps it FLAT (holding no position quantity)
    so the next oversold entry can retry.
    """
    respx_mock.get("/v1/account").mock(
        return_value=httpx.Response(200, json=_account())
    )
    _mock_capabilities(respx_mock)
    respx_mock.post("/v1/orders").mock(
        return_value=httpx.Response(
            422, json={"code": "ORDER_REJECTED", "message": "insufficient margin"}
        )
    )
    cfg = _config()
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = RsiMomentumStrategy(gw, cfg)
        await strat._enter_long(
            symbol="EUR/USD", entry_ref=Decimal("85"), rsi=Decimal("25")
        )  # must not raise

    assert strat._state == StrategyState.FLAT
    assert strat._position_qty == 0


@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_exit_reject_keeps_long(respx_mock: respx.MockRouter) -> None:
    """A rejected exit submit must NOT pretend the position closed — the
    strategy stays LONG, keeps the stored quantity, and can retry the exit
    on a later bar.
    """
    _mock_capabilities(respx_mock)
    respx_mock.post("/v1/orders").mock(
        return_value=httpx.Response(
            422, json={"code": "ORDER_REJECTED", "message": "market closed"}
        )
    )
    cfg = _config()
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = RsiMomentumStrategy(gw, cfg)
        strat._state = StrategyState.LONG
        strat._position_qty = Decimal("100.00")
        await strat._exit_long(symbol="EUR/USD", rsi=Decimal("75"))  # must not raise

    assert strat._state == StrategyState.LONG
    assert strat._position_qty == Decimal("100.00")


@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_entry_skips_on_account_fetch_failure(
    respx_mock: respx.MockRouter,
) -> None:
    """Sizing reads account equity. If that fetch fails (transient outage),
    the entry is skipped best-effort — the strategy stays FLAT rather than
    crashing — mirroring the warm-up fallback.
    """
    account_route = respx_mock.get("/v1/account").mock(
        return_value=httpx.Response(500, json={"code": "ERR", "message": "boom"})
    )
    # No /v1/orders route is registered: if the strategy wrongly submitted an
    # order despite the sizing failure, respx would raise on the unmocked POST.
    cfg = _config()
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = RsiMomentumStrategy(gw, cfg)
        await strat._enter_long(
            symbol="EUR/USD", entry_ref=Decimal("85"), rsi=Decimal("25")
        )  # must not raise

    assert account_route.called
    assert strat._state == StrategyState.FLAT
    assert strat._position_qty == 0


@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_entry_skips_on_non_positive_price(respx_mock: respx.MockRouter) -> None:
    """A degenerate bar (close <= 0) must not crash sizing. Dividing equity by
    a non-positive price is undefined, so the entry is skipped and the strategy
    stays FLAT. No HTTP route is registered: bailing out before sizing means
    neither the account nor the orders endpoint is hit (respx would raise).
    """
    cfg = _config()
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = RsiMomentumStrategy(gw, cfg)
        await strat._enter_long(
            symbol="EUR/USD", entry_ref=Decimal("0"), rsi=Decimal("25")
        )  # must not raise

    assert strat._state == StrategyState.FLAT
    assert strat._position_qty == 0


@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_exit_without_tracked_quantity_is_noop(respx_mock: respx.MockRouter) -> None:
    """Defensive guard on the LONG ⟺ tracked-quantity invariant: if an exit is
    somehow requested with no entered quantity recorded, the strategy must not
    submit a null-quantity order — it stays put. No /v1/orders route is
    registered, so a wrongful submit would make respx raise.
    """
    cfg = _config()
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = RsiMomentumStrategy(gw, cfg)
        strat._state = StrategyState.LONG
        strat._position_qty = Decimal(0)
        await strat._exit_long(
            symbol="EUR/USD", rsi=Decimal("75")
        )  # must not raise / must not submit

    assert strat._state == StrategyState.LONG


@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_bracket_sell_fill_while_long_reconciles_to_flat(
    respx_mock: respx.MockRouter,
) -> None:
    """In a *live* run a bracket SL/TP can close the position behind the
    strategy's back — a SELL fill that is not its own exit, arriving while LONG.
    It must reconcile to FLAT and clear the stored quantity so a later
    oversold entry can re-enter. (No-op in backtest, where it never fires.)
    """
    cfg = _config()
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = RsiMomentumStrategy(gw, cfg)
        strat._state = StrategyState.LONG
        strat._position_qty = Decimal("100.00")

        strat.on_order(_order_event("ORDER_FILLED", "SELL"))

    assert strat._state == StrategyState.FLAT
    assert strat._position_qty == 0


async def _round_trip(
    gw: AsyncTradingGateway, respx_mock: respx.MockRouter, cfg: Config
) -> RsiMomentumStrategy:
    """A strategy that has entered with order ``buy_1`` and exited with
    ``sell_1``, 100 units each, without receiving any order event. Further
    orders get ``buy_2``, ``sell_2`` and ``buy_3``.
    """
    respx_mock.get(url__regex=r".*/v1/bars/.*").mock(
        return_value=httpx.Response(200, json=[])
    )
    respx_mock.get("/v1/account").mock(return_value=httpx.Response(200, json=_account()))
    _mock_capabilities(respx_mock)
    respx_mock.post("/v1/orders").mock(
        side_effect=[
            httpx.Response(201, json={"id": order_id, "status": "PENDING"})
            for order_id in ("buy_1", "sell_1", "buy_2", "sell_2", "buy_3")
        ]
    )
    strat = RsiMomentumStrategy(gw, cfg)
    for close in ("100", "95", "90", "85", "100", "200"):
        await strat.on_candle(_candle(close))
    return strat


@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_trades_round_trips_without_order_events(
    respx_mock: respx.MockRouter,
) -> None:
    """A subscription without ``order_update`` delivers candles but no order
    events. The strategy must still exit on overbought, then enter again on the
    next oversold signal.
    """
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = await _round_trip(gw, respx_mock, _config())
        for close in ("100", "50"):
            await strat.on_candle(_candle(close))

    orders = [
        json.loads(call.request.content)
        for call in respx_mock.calls
        if call.request.url.path == "/v1/orders"
    ]
    assert [order["side"] for order in orders] == ["buy", "sell", "buy"]
    assert orders[1]["quantity"] == orders[0]["quantity"]
    assert strat._state == StrategyState.LONG


@pytest.mark.parametrize("event", ["ORDER_REJECTED", "ORDER_CANCELLED", "ORDER_EXPIRED"])
@pytest.mark.parametrize(
    ("filled", "state", "quantity"),
    [("0", StrategyState.FLAT, Decimal(0)), ("40.00", StrategyState.LONG, Decimal("40.00"))],
)
@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_entry_that_ends_early_keeps_only_what_filled(
    respx_mock: respx.MockRouter,
    event: str,
    filled: str,
    state: StrategyState,
    quantity: Decimal,
) -> None:
    """The broker can accept an entry and then end it before it fills in full.
    The strategy then holds only the part that filled, or nothing.
    """
    respx_mock.get("/v1/account").mock(return_value=httpx.Response(200, json=_account()))
    _mock_capabilities(respx_mock)
    respx_mock.post("/v1/orders").mock(
        return_value=httpx.Response(201, json={"id": "buy_1", "status": "PENDING"})
    )
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = RsiMomentumStrategy(gw, _config())
        await strat._enter_long(
            symbol="EUR/USD", entry_ref=Decimal("85"), rsi=Decimal("25")
        )
        strat.on_order(_order_event(event, "BUY", order_id="buy_1", filled=filled))

    assert strat._state == state
    assert strat._position_qty == quantity


@pytest.mark.parametrize("event", ["ORDER_REJECTED", "ORDER_CANCELLED", "ORDER_EXPIRED"])
@pytest.mark.parametrize(
    ("filled", "left"), [("0", Decimal("100.00")), ("40.00", Decimal("60.00"))]
)
@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_exit_that_ends_early_goes_back_to_long(
    respx_mock: respx.MockRouter, event: str, filled: str, left: Decimal
) -> None:
    """The broker can accept an exit and then end it before it fills in full.
    The unsold part is still held, so the strategy is LONG again and can retry.
    """
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = await _round_trip(gw, respx_mock, _config())
        strat.on_order(_order_event(event, "SELL", order_id="sell_1", filled=filled))

    assert strat._state == StrategyState.LONG
    assert strat._position_qty == left


def _mock_order_ended_at_submit(
    respx_mock: respx.MockRouter, status: str, filled: str | None
) -> None:
    """The gateway accepts the order, but the broker has already ended it.
    ``filled=None`` makes the order lookup fail.
    """
    _mock_capabilities(respx_mock)
    respx_mock.post("/v1/orders").mock(
        return_value=httpx.Response(201, json={"id": "ord_1", "status": status})
    )
    lookup = (
        httpx.Response(404, json={"code": "ORDER_NOT_FOUND", "message": "gone"})
        if filled is None
        else httpx.Response(
            200,
            json=_order_event("ORDER_CANCELLED", "BUY", filled=filled).order.model_dump(
                mode="json"
            ),
        )
    )
    respx_mock.get("/v1/orders/ord_1").mock(return_value=lookup)


@pytest.mark.parametrize("status", ["CANCELLED", "REJECTED", "EXPIRED"])
@pytest.mark.parametrize(
    ("filled", "state", "quantity"),
    [
        ("0", StrategyState.FLAT, Decimal(0)),
        (None, StrategyState.FLAT, Decimal(0)),
        ("40.00", StrategyState.LONG, Decimal("40.00")),
    ],
)
@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_entry_ended_at_submit_holds_only_what_filled(
    respx_mock: respx.MockRouter,
    status: str,
    filled: str | None,
    state: StrategyState,
    quantity: Decimal,
) -> None:
    """The broker can end a market order at once, for example when it cannot
    fill in full. Without order events, the submit answer is the only sign.
    """
    respx_mock.get("/v1/account").mock(return_value=httpx.Response(200, json=_account()))
    _mock_order_ended_at_submit(respx_mock, status, filled)
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = RsiMomentumStrategy(gw, _config())
        await strat._enter_long(
            symbol="EUR/USD", entry_ref=Decimal("85"), rsi=Decimal("25")
        )

    assert strat._state == state
    assert strat._position_qty == quantity


@pytest.mark.parametrize("status", ["CANCELLED", "REJECTED", "EXPIRED"])
@pytest.mark.parametrize(
    ("filled", "left"),
    [("0", Decimal("100.00")), (None, Decimal("100.00")), ("40.00", Decimal("60.00"))],
)
@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_exit_ended_at_submit_stays_long(
    respx_mock: respx.MockRouter, status: str, filled: str | None, left: Decimal
) -> None:
    """An exit that the broker ends at once leaves the unsold part held. Its
    order event, if one follows, must not count the sold part twice.
    """
    _mock_order_ended_at_submit(respx_mock, status, filled)
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = RsiMomentumStrategy(gw, _config())
        strat._state = StrategyState.LONG
        strat._position_qty = Decimal("100.00")
        await strat._exit_long(symbol="EUR/USD", rsi=Decimal("75"))
        strat.on_order(_order_event("ORDER_CANCELLED", "SELL", filled=filled or "0"))

    assert strat._state == StrategyState.LONG
    assert strat._position_qty == left


@pytest.mark.parametrize(
    ("entry_filled", "state", "quantity"),
    [("0", StrategyState.FLAT, Decimal(0)), ("40.00", StrategyState.LONG, Decimal("40.00"))],
)
@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_entry_that_ends_after_the_exit_was_accepted(
    respx_mock: respx.MockRouter,
    entry_filled: str,
    state: StrategyState,
    quantity: Decimal,
) -> None:
    """An entry can end early once the exit is already on its way. If the exit
    then fails, only the part of the entry that filled is held.
    """
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = await _round_trip(gw, respx_mock, _config())
        strat.on_order(
            _order_event("ORDER_CANCELLED", "BUY", order_id="buy_1", filled=entry_filled)
        )
        assert strat._state == StrategyState.FLAT
        strat.on_order(_order_event("ORDER_REJECTED", "SELL", order_id="sell_1", filled="0"))

    assert strat._state == state
    assert strat._position_qty == quantity


@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_exit_that_sold_everything_before_it_ended_stays_flat(
    respx_mock: respx.MockRouter,
) -> None:
    """Nothing is left to hold, so there is no position to go back to."""
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = await _round_trip(gw, respx_mock, _config())
        strat.on_order(_order_event("ORDER_CANCELLED", "SELL", order_id="sell_1"))

    assert strat._state == StrategyState.FLAT


@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_entry_event_corrects_a_failed_lookup(respx_mock: respx.MockRouter) -> None:
    """If the lookup of an ended entry fails, its order event still counts."""
    respx_mock.get("/v1/account").mock(return_value=httpx.Response(200, json=_account()))
    _mock_order_ended_at_submit(respx_mock, "CANCELLED", None)
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = RsiMomentumStrategy(gw, _config())
        await strat._enter_long(
            symbol="EUR/USD", entry_ref=Decimal("85"), rsi=Decimal("25")
        )
        strat.on_order(_order_event("ORDER_CANCELLED", "BUY", filled="40.00"))

    assert strat._state == StrategyState.LONG
    assert strat._position_qty == Decimal("40.00")


@pytest.mark.parametrize("exit_first", [True, False])
@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_entry_and_exit_that_both_end_early_keep_the_difference(
    respx_mock: respx.MockRouter, exit_first: bool
) -> None:
    """40 bought and 20 sold leaves 20, whichever event comes first."""
    events = [
        _order_event("ORDER_CANCELLED", "SELL", order_id="sell_1", filled="20.00"),
        _order_event("ORDER_CANCELLED", "BUY", order_id="buy_1", filled="40.00"),
    ]
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = await _round_trip(gw, respx_mock, _config())
        for event in events if exit_first else reversed(events):
            strat.on_order(event)

    assert strat._state == StrategyState.LONG
    assert strat._position_qty == Decimal("20.00")


@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_exit_that_fails_after_the_next_entry_adds_to_the_position(
    respx_mock: respx.MockRouter,
) -> None:
    """The unsold units of the last position are held as well as the new ones."""
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = await _round_trip(gw, respx_mock, _config())
        for close in ("100", "50"):
            await strat.on_candle(_candle(close))
        entered = strat._position_qty
        strat.on_order(_order_event("ORDER_REJECTED", "SELL", order_id="sell_1", filled="0"))

    assert strat._state == StrategyState.LONG
    assert strat._position_qty == entered + Decimal("100.00")


@pytest.mark.parametrize("entry_completes", [False, True])
@pytest.mark.parametrize(
    ("sold", "state", "left"),
    [
        ("40.00", StrategyState.LONG, Decimal("60.00")),
        # A broker that takes its fee from the units bought leaves less to sell.
        ("99.75", StrategyState.FLAT, Decimal(0)),
    ],
)
@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_bracket_fill_takes_off_only_what_it_sold(
    respx_mock: respx.MockRouter,
    entry_completes: bool,
    sold: str,
    state: StrategyState,
    left: Decimal,
) -> None:
    """Each partial fill of an entry can have its own stop-loss. When the first
    one sells, the rest of the entry is still held or on its way.
    """
    respx_mock.get("/v1/account").mock(return_value=httpx.Response(200, json=_account()))
    _mock_capabilities(respx_mock)
    respx_mock.post("/v1/orders").mock(
        return_value=httpx.Response(201, json={"id": "buy_1", "status": "OPEN"})
    )
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = RsiMomentumStrategy(gw, _config(stop_loss_pct=Decimal("0.02")))
        await strat._enter_long(
            symbol="EUR/USD", entry_ref=Decimal("85"), rsi=Decimal("25")
        )
        entry_event = "ORDER_FILLED" if entry_completes else "ORDER_PARTIALLY_FILLED"
        strat.on_order(_order_event(entry_event, "BUY", order_id="buy_1", filled=sold))
        strat.on_order(_order_event("ORDER_FILLED", "SELL", order_id="sl_1", filled=sold))

    assert strat._state == state
    assert strat._position_qty == left


@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_cancelled_bracket_legs_do_not_change_state(
    respx_mock: respx.MockRouter,
) -> None:
    """Cancelled SL/TP orders also send ORDER_CANCELLED. They are neither the
    entry nor the exit, so they change nothing, whether flat or long.
    """
    cfg = _config(stop_loss_pct=Decimal("0.02"), take_profit_pct=Decimal("0.05"))
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = await _round_trip(gw, respx_mock, cfg)
        strat.on_order(_order_event("ORDER_CANCELLED", "SELL", order_id="sl_1", filled="0"))
        assert strat._state == StrategyState.FLAT

        for close in ("100", "50"):
            await strat.on_candle(_candle(close))
        quantity = strat._position_qty
        strat.on_order(_order_event("ORDER_CANCELLED", "SELL", order_id="tp_1", filled="0"))

    assert strat._state == StrategyState.LONG
    assert strat._position_qty == quantity


@pytest.mark.parametrize(
    "closes", [("100", "50"), ("100", "50", "100", "200", "100", "1")]
)
@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_late_exit_fill_does_not_close_the_next_position(
    respx_mock: respx.MockRouter, closes: tuple[str, ...]
) -> None:
    """The fill of an exit can arrive after the next entry, or the one after
    that. It is the strategy's own exit, not a bracket closing the position.
    """
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = await _round_trip(gw, respx_mock, _config())
        for close in closes:
            await strat.on_candle(_candle(close))
        assert strat._state == StrategyState.LONG
        strat.on_order(_order_event("ORDER_FILLED", "SELL", order_id="sell_1"))

    assert strat._state == StrategyState.LONG
    assert strat._position_qty > 0


@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_exit_rejected_after_bracket_fill_stays_flat(
    respx_mock: respx.MockRouter,
) -> None:
    """A bracket leg can close the position just before the exit reaches the
    broker, which then rejects the exit. Nothing is held, so stay FLAT.
    """
    cfg = _config(stop_loss_pct=Decimal("0.02"))
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = await _round_trip(gw, respx_mock, cfg)
        strat.on_order(_order_event("ORDER_FILLED", "SELL", order_id="sl_1"))
        strat.on_order(_order_event("ORDER_REJECTED", "SELL", order_id="sell_1", filled="0"))

    assert strat._state == StrategyState.FLAT
    assert strat._position_qty == 0


@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_warmup_fires_signal_on_first_live_bar(respx_mock: respx.MockRouter) -> None:
    """Warm-up runs lazily on the first candle, seeding the Wilder RSI from
    history on that candle's symbol so the first live bar can already fire.

    History is a mixed sequence that leaves the Wilder state in the NEUTRAL
    zone after warmup. The first live bar is a sharp drop that pulls RSI into
    OVERSOLD — which fires a BUY on bar #1 instead of waiting `period + 1`
    live bars.
    """
    bars_route = respx_mock.get("/v1/bars/EUR%2FUSD").mock(
        return_value=httpx.Response(
            200,
            # Alternating gains/losses leave RSI ~mid-band → NEUTRAL.
            json=[_bar(c) for c in ("100", "101", "100", "101")],
        )
    )
    respx_mock.get("/v1/account").mock(
        return_value=httpx.Response(200, json=_account())
    )
    _mock_capabilities(respx_mock)
    orders_route = respx_mock.post("/v1/orders").mock(
        return_value=httpx.Response(201, json={"id": "ord_1", "status": "PENDING"}),
    )

    cfg = _config()
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = RsiMomentumStrategy(gw, cfg)

        # First live bar both triggers warm-up (history fetch, ending NEUTRAL)
        # and processes a sharp drop (close=10) → RSI into OVERSOLD → BUY.
        await strat.on_candle(_candle("10"))

    assert bars_route.called, "expected lazy warm-up to fetch history on the first candle"
    assert orders_route.called, "expected BUY on the very first live bar"
    assert strat._state == StrategyState.LONG


@pytest.mark.asyncio
@respx.mock(base_url="http://localhost:8080")
async def test_warmup_falls_back_cleanly_on_fetch_failure(
    respx_mock: respx.MockRouter,
) -> None:
    """A 5xx from the bars endpoint must not kill the strategy — warm_up
    logs and returns, leaving the strategy in cold-start state.
    """
    respx_mock.get("/v1/bars/EUR%2FUSD").mock(
        return_value=httpx.Response(500, json={"code": "ERR", "message": "boom"})
    )

    cfg = _config()
    async with AsyncTradingGateway(base_url="http://localhost:8080") as gw:
        strat = RsiMomentumStrategy(gw, cfg)
        await strat.warm_up("EUR/USD")  # must not raise

    assert strat._zone == Zone.UNKNOWN
    assert strat._state == StrategyState.FLAT
