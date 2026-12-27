# tektii-gateway-binance

Binance broker adapter for Trading Gateway (Spot, Margin, Futures, Coin-M).

**Switched off.** The gateway refuses to start with any Binance provider. Spot
gets its order events through `POST /api/v3/userDataStream`, which Binance
retired on 2026-02-20, so the gateway would never see a fill or place an exit.
Margin and futures are restricted for UK retail customers by the FCA.
