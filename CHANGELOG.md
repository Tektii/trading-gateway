# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [0.4.0](https://github.com/Tektii/trading-gateway/compare/v0.3.0...v0.4.0) (2027-01-02)


### ⚠ BREAKING CHANGES

* **saxo:** `average_entry_price`, `current_price` and `unrealized_pnl` of a position can be null. The Python SDK reads that from version 3.0.0.
* **alpaca:** on Alpaca, the gateway does not start if SUBSCRIPTIONS asks for prices and names both stocks and crypto. Run a separate gateway for each. Before, it started and Alpaca sent no prices for either.
* **oanda,saxo:** on OANDA and Saxo, an order with `oco_group_id` is refused with a 400. Before, it was accepted and the group was ignored. Saxo no longer lists `oco` in its capabilities.
* **binance:** GATEWAY_PROVIDER=binance_spot is no longer supported and the gateway refuses to start with it. Binance retired the endpoint that delivers order fills, so stop-loss and take-profit orders were never placed. Check any position opened through the gateway on Binance Spot for a missing stop-loss.

### Bug Fixes

* **alpaca,tektii:** return the new order when a modify went through but errored ([#281](https://github.com/Tektii/trading-gateway/issues/281)) ([7363b7d](https://github.com/Tektii/trading-gateway/commit/7363b7d1a749c6567f943da38814751cf7621cb0))
* **alpaca:** close a crypto position when the fee is all that is left ([#315](https://github.com/Tektii/trading-gateway/issues/315)) ([8ee3625](https://github.com/Tektii/trading-gateway/commit/8ee3625f913e9e7a9166cd2b9898e3624bf2e7a2))
* **alpaca:** close at the limit price instead of at market ([#208](https://github.com/Tektii/trading-gateway/issues/208)) ([4905da8](https://github.com/Tektii/trading-gateway/commit/4905da81ae06e701789a977aee070307dcf3644d))
* **alpaca:** keep a modified order in its OCO pair ([#300](https://github.com/Tektii/trading-gateway/issues/300)) ([2db29a3](https://github.com/Tektii/trading-gateway/commit/2db29a383aed63c1d23cbe17b0b33297bdae1a1d))
* **alpaca:** look up an order before resending a failed submit ([#203](https://github.com/Tektii/trading-gateway/issues/203)) ([8c4278b](https://github.com/Tektii/trading-gateway/commit/8c4278b76c62dcde5bba9a40acf6ceee34e9fab0))
* **alpaca:** read an order as ended only when Alpaca says so ([#240](https://github.com/Tektii/trading-gateway/issues/240)) ([6917888](https://github.com/Tektii/trading-gateway/commit/6917888159a8ff08b941432343203816b7b0097b))
* **alpaca:** read the per-position results of closing all positions ([#248](https://github.com/Tektii/trading-gateway/issues/248)) ([5824732](https://github.com/Tektii/trading-gateway/commit/58247326c1aea9906dae21c34bc13fc3eb0b520a))
* **alpaca:** reconnect when only one of the two streams drops ([#250](https://github.com/Tektii/trading-gateway/issues/250)) ([e0f7f8b](https://github.com/Tektii/trading-gateway/commit/e0f7f8b95f8ccd8792619b6037e77ac1790aa388))
* **alpaca:** tell stocks from crypto by one test and refuse a mix ([#316](https://github.com/Tektii/trading-gateway/issues/316)) ([7415bf1](https://github.com/Tektii/trading-gateway/commit/7415bf1041bffe6cad21750d05e62dbdbcb4f0e9))
* **binance:** refuse to start with Binance Spot ([#222](https://github.com/Tektii/trading-gateway/issues/222)) ([a2c8941](https://github.com/Tektii/trading-gateway/commit/a2c8941bf0787d78712a07271b96fa3c90d79fb0))
* cancel the other OCO order after an early fill or a reused group ID ([#317](https://github.com/Tektii/trading-gateway/issues/317)) ([eee4747](https://github.com/Tektii/trading-gateway/commit/eee4747f04f7f872450a359b8bd05dfd525d9818))
* **core:** alert the strategy when an entry order's exits are lost ([#334](https://github.com/Tektii/trading-gateway/issues/334)) ([2e77eee](https://github.com/Tektii/trading-gateway/commit/2e77eee30054d9bc9242dbcbda55322db6a2ee07))
* **core:** apply every filter of the order and trade lists ([#271](https://github.com/Tektii/trading-gateway/issues/271)) ([4e9f6d9](https://github.com/Tektii/trading-gateway/commit/4e9f6d908fdc3410eb3eb4b70c7015845f536702))
* **core:** count each fill once, per position where fills name one ([#221](https://github.com/Tektii/trading-gateway/issues/221)) ([bdef145](https://github.com/Tektii/trading-gateway/commit/bdef1455bf13817c80cf78795b93ee31d29a7d8b))
* **core:** count positions the broker already held ([#270](https://github.com/Tektii/trading-gateway/issues/270)) ([129542e](https://github.com/Tektii/trading-gateway/commit/129542eedd45def642a5465798e7b619cdbd3e3e))
* **core:** deliver unprotected-position alerts to strategies ([#229](https://github.com/Tektii/trading-gateway/issues/229)) ([e840f43](https://github.com/Tektii/trading-gateway/commit/e840f43aa1c0185192686f51d05560ac2571b49b))
* **core:** disconnect a strategy whose queue is full ([#239](https://github.com/Tektii/trading-gateway/issues/239)) ([d43937a](https://github.com/Tektii/trading-gateway/commit/d43937aaac29b389c65b39adbe80625440a47b3e))
* **core:** keep an entry order's exits when it is modified ([#210](https://github.com/Tektii/trading-gateway/issues/210)) ([ce686ef](https://github.com/Tektii/trading-gateway/commit/ce686efcc449a3a459152ca20f36df09b32ebb18))
* **core:** keep an OCO group working across a broker disconnect ([#280](https://github.com/Tektii/trading-gateway/issues/280)) ([a29d54d](https://github.com/Tektii/trading-gateway/commit/a29d54d353a0b802fbebe3537c8012f99ad33cde))
* **core:** keep exits of an unfilled entry when a position closes ([#212](https://github.com/Tektii/trading-gateway/issues/212)) ([ae7db92](https://github.com/Tektii/trading-gateway/commit/ae7db926519eec7391e9e806569ba037a321ed9b))
* **core:** keep exits tracked while their order may be live ([#197](https://github.com/Tektii/trading-gateway/issues/197)) ([4a223a7](https://github.com/Tektii/trading-gateway/commit/4a223a78802c1fad3cad0a3a66f460136ca5d1d5))
* **core:** protect and report what orders did during a broker disconnect ([#258](https://github.com/Tektii/trading-gateway/issues/258)) ([2728a6f](https://github.com/Tektii/trading-gateway/commit/2728a6f43824beb3fe696499d0df48c697acb596))
* **core:** raise the unprotected alert when the broker refuses an exit ([#204](https://github.com/Tektii/trading-gateway/issues/204)) ([1539000](https://github.com/Tektii/trading-gateway/commit/15390006cdb3dc4f74b4ac54b5c4fb0e9db8f639))
* **core:** size a refused crypto exit to what the fee left ([#268](https://github.com/Tektii/trading-gateway/issues/268)) ([0dc2888](https://github.com/Tektii/trading-gateway/commit/0dc28883714fdb7fe991bbc2c003b0c084d7cdfe))
* **core:** size exits to what a fill opened, and cancel those of a reversed position ([#247](https://github.com/Tektii/trading-gateway/issues/247)) ([acd3dbc](https://github.com/Tektii/trading-gateway/commit/acd3dbc5528d11b52a5b25b2acde9324c7c2b500))
* **core:** track an order as soon as the broker accepts it ([#313](https://github.com/Tektii/trading-gateway/issues/313)) ([4e2cb89](https://github.com/Tektii/trading-gateway/commit/4e2cb89c5b7de7b011b707a4f41603fd8ace0a98))
* **examples:** exit the RSI strategy without order events ([#327](https://github.com/Tektii/trading-gateway/issues/327)) ([8bf0db3](https://github.com/Tektii/trading-gateway/commit/8bf0db32606bc0a9dafb1ddf23b8a789b6409e42))
* finish a submit or an exit move when the caller stops waiting ([#308](https://github.com/Tektii/trading-gateway/issues/308)) ([dc6eb5b](https://github.com/Tektii/trading-gateway/commit/dc6eb5b59e6e17e989600f825e81b03460bb6262))
* **oanda,saxo:** refuse an order with an OCO group instead of ignoring it ([#299](https://github.com/Tektii/trading-gateway/issues/299)) ([ef36f69](https://github.com/Tektii/trading-gateway/commit/ef36f697fe1f729195a59eedaad24924d200c86a))
* **oanda:** close at the limit price instead of refusing ([#211](https://github.com/Tektii/trading-gateway/issues/211)) ([2779d49](https://github.com/Tektii/trading-gateway/commit/2779d493c2c0852022d88b2c482329e75c41cfc8))
* **oanda:** keep an entry's exits when it is modified ([#246](https://github.com/Tektii/trading-gateway/issues/246)) ([d242ecd](https://github.com/Tektii/trading-gateway/commit/d242ecd1e3f4b958d3ca141395dc55b93c331e43))
* **oanda:** list orders despite one the gateway cannot read ([#282](https://github.com/Tektii/trading-gateway/issues/282)) ([4854b07](https://github.com/Tektii/trading-gateway/commit/4854b07786600116265af6473a928621542726d0))
* **oanda:** move the stop or take-profit of an open trade ([#305](https://github.com/Tektii/trading-gateway/issues/305)) ([864bd2e](https://github.com/Tektii/trading-gateway/commit/864bd2e1d99c5e52d61aa8a59bb2ba957ddf3d2a))
* **oanda:** report a replaced order as modified, not cancelled ([#279](https://github.com/Tektii/trading-gateway/issues/279)) ([4fcdb9a](https://github.com/Tektii/trading-gateway/commit/4fcdb9a01255ca146347a7a7efc919f22c768811))
* **oanda:** say what an exit attached to a trade closes ([#338](https://github.com/Tektii/trading-gateway/issues/338)) ([971b1e6](https://github.com/Tektii/trading-gateway/commit/971b1e61f746848d32f593fda8ab2fbd51d3c149))
* **oanda:** send order events missed while the transaction stream was down ([#328](https://github.com/Tektii/trading-gateway/issues/328)) ([97e11db](https://github.com/Tektii/trading-gateway/commit/97e11dbd5cb0cd32630811fe5a05496ae9ec3fbe))
* **oanda:** tell strategies when a broker stream is lost ([#249](https://github.com/Tektii/trading-gateway/issues/249)) ([d8bafcf](https://github.com/Tektii/trading-gateway/commit/d8bafcf3fb1d0d8987740309bea58b82686e2919))
* place exits whatever the strategy subscribed to ([#298](https://github.com/Tektii/trading-gateway/issues/298)) ([7d84987](https://github.com/Tektii/trading-gateway/commit/7d84987814bd62febfd62b49ce62193ba321e5f0))
* **saxo:** bring the stream back after a drop, a reset or a disconnect ([#290](https://github.com/Tektii/trading-gateway/issues/290)) ([7a1d35c](https://github.com/Tektii/trading-gateway/commit/7a1d35c9d55457d0a21000c3c8d5ec351d8023c9))
* **saxo:** close at the limit price instead of refusing ([#228](https://github.com/Tektii/trading-gateway/issues/228)) ([d78e3ba](https://github.com/Tektii/trading-gateway/commit/d78e3ba8257ecbef06ea013e6a7109c00d13a6dc))
* **saxo:** modify an order with the request Saxo documents ([#289](https://github.com/Tektii/trading-gateway/issues/289)) ([5f7eb03](https://github.com/Tektii/trading-gateway/commit/5f7eb039a94c4530c7d2be58d9dec87766d9f0ab))
* **saxo:** place stop orders and exits as Saxo lists them ([#344](https://github.com/Tektii/trading-gateway/issues/344)) ([03fc9d7](https://github.com/Tektii/trading-gateway/commit/03fc9d700c55fd3839d646f041d58867bc64ca39))
* **saxo:** return null for a position value Saxo does not give ([#337](https://github.com/Tektii/trading-gateway/issues/337)) ([a15e9ed](https://github.com/Tektii/trading-gateway/commit/a15e9edb11cf684fb7db7e0767543437c4651d26))
* **saxo:** send a stop-limit order's stop price ([#288](https://github.com/Tektii/trading-gateway/issues/288)) ([1865eb6](https://github.com/Tektii/trading-gateway/commit/1865eb6227ebc0b47b64e44a42080392e071e8c6))
* **saxo:** send market orders and market closes as day orders ([#314](https://github.com/Tektii/trading-gateway/issues/314)) ([810e0eb](https://github.com/Tektii/trading-gateway/commit/810e0ebf72ab9f7675715453a9ead4ff224045b3))
* **saxo:** send order events for CFDs, not only spot FX ([#291](https://github.com/Tektii/trading-gateway/issues/291)) ([7fd60a1](https://github.com/Tektii/trading-gateway/commit/7fd60a1394a49f7b68c5ce83aa1d7282c1a62077))
* **saxo:** show the real entry price, current price and profit of a position ([#287](https://github.com/Tektii/trading-gateway/issues/287)) ([0eea4ac](https://github.com/Tektii/trading-gateway/commit/0eea4ac37e8ef383802e3aa911eb29ca1d6711f2))
* **saxo:** tell the strategy when an order fills or ends ([#286](https://github.com/Tektii/trading-gateway/issues/286)) ([dfe2fc7](https://github.com/Tektii/trading-gateway/commit/dfe2fc720109a746488ad35ee661936fb4233d50))
* **saxo:** use a token with no refresh token until Saxo refuses it ([#309](https://github.com/Tektii/trading-gateway/issues/309)) ([1c515fa](https://github.com/Tektii/trading-gateway/commit/1c515fad229e3217245a3631bb60c705473741ab))
* stop claiming trailing stops and refuse a new trailing distance ([#333](https://github.com/Tektii/trading-gateway/issues/333)) ([85f962c](https://github.com/Tektii/trading-gateway/commit/85f962ce48bc50428c3b51b0d898d163a57bf3ac))
* **tektii,mock:** close at the limit price instead of refusing ([#220](https://github.com/Tektii/trading-gateway/issues/220)) ([fc43462](https://github.com/Tektii/trading-gateway/commit/fc434623b818a4a573a12973cfcb907d81f30744))
* **tektii:** cancel the exits of a liquidated position ([#269](https://github.com/Tektii/trading-gateway/issues/269)) ([d53ca7a](https://github.com/Tektii/trading-gateway/commit/d53ca7a053564c6b4a3ab9cd4baf9d91971cffe2))
* **tektii:** restore an exit when moving it is rejected ([#205](https://github.com/Tektii/trading-gateway/issues/205)) ([463ab2c](https://github.com/Tektii/trading-gateway/commit/463ab2c8b5e478a2f0ceb0bba3b3c15878ee4ecc))
* **tektii:** send a backtest only the order events it subscribed to ([#238](https://github.com/Tektii/trading-gateway/issues/238)) ([f52a9b6](https://github.com/Tektii/trading-gateway/commit/f52a9b6ba26c0f8a0c6e0560cd19948a4d3c39b6))

## [0.3.0](https://github.com/Tektii/trading-gateway/compare/v0.2.0...v0.3.0) (2026-12-22)


### ⚠ BREAKING CHANGES

* **core:** cancel_associated_orders is removed from ClosePositionRequest and no longer appears in the OpenAPI spec. Requests that still include it are accepted and the field is ignored.

### Features

* **alpaca,saxo:** report the entry order behind native bracket legs ([#134](https://github.com/Tektii/trading-gateway/issues/134)) ([edf97da](https://github.com/Tektii/trading-gateway/commit/edf97da6fbf4bd35f7770408b01d39f6cf117221))
* **alpaca:** record bracket links from the trade_updates stream ([#143](https://github.com/Tektii/trading-gateway/issues/143)) ([48049eb](https://github.com/Tektii/trading-gateway/commit/48049eb5e2c39c85f168e25a4023e9e42e4d0b84))
* **core:** add position endpoint for moving resting SL/TP ([#128](https://github.com/Tektii/trading-gateway/issues/128)) ([8d4d8d7](https://github.com/Tektii/trading-gateway/commit/8d4d8d7500f74d08b9a03789b72a92185bfc9de3))
* **core:** expose parent order id for gateway-synthesized exit legs ([#121](https://github.com/Tektii/trading-gateway/issues/121)) ([fdb1c67](https://github.com/Tektii/trading-gateway/commit/fdb1c678586a68948b85f9f6acbb07e439d1a3c2))
* **examples:** size ma_crossover template by equity fraction ([#77](https://github.com/Tektii/trading-gateway/issues/77)) ([896beab](https://github.com/Tektii/trading-gateway/commit/896beab07c4b870d1a1b00495001d399113c49de))
* **examples:** size rsi_momentum by equity fraction; fix README env vars ([#83](https://github.com/Tektii/trading-gateway/issues/83)) ([20cd49d](https://github.com/Tektii/trading-gateway/commit/20cd49d9864934dfb3ab507cfcac238f7141a2e4))
* **exit-management:** seed synthesized-exit client_order_id from parent ([#79](https://github.com/Tektii/trading-gateway/issues/79)) ([f106bb5](https://github.com/Tektii/trading-gateway/commit/f106bb56ac69dacf44287bb3c901769d1574912e))
* fail fast when a strategy acknowledges engine events without event ids ([#162](https://github.com/Tektii/trading-gateway/issues/162)) ([f005681](https://github.com/Tektii/trading-gateway/commit/f00568143913b6e3f8a1b264b90ae28803453faa))
* **gateway:** propagate clean end-of-backtest terminal to strategies ([#67](https://github.com/Tektii/trading-gateway/issues/67)) ([69c802e](https://github.com/Tektii/trading-gateway/commit/69c802eda7f0373f1fc0c939b54802f0d78b7b4b))
* **mock:** simulate partial fills in the mock provider ([#133](https://github.com/Tektii/trading-gateway/issues/133)) ([e7691fa](https://github.com/Tektii/trading-gateway/commit/e7691fa733aeda3b29411ec6255b5462122e6986))
* **oanda:** emit per-fill account snapshots on the live WS stream ([#80](https://github.com/Tektii/trading-gateway/issues/80)) ([134fbc0](https://github.com/Tektii/trading-gateway/commit/134fbc067db185ddd1809dfcdae3f891339302cd))
* **oanda:** forward per-fill commission and financing on the stream ([#74](https://github.com/Tektii/trading-gateway/issues/74)) ([fca88d7](https://github.com/Tektii/trading-gateway/commit/fca88d79d377a90b67e261ac055530f591ee8003))
* **oanda:** target a specific trade when reducing on a hedging account ([#131](https://github.com/Tektii/trading-gateway/issues/131)) ([832ce00](https://github.com/Tektii/trading-gateway/commit/832ce00fa2b3836fd10f87ff27fe40adfda123fd))
* **tektii:** forward time-in-force to the engine and map it back ([#90](https://github.com/Tektii/trading-gateway/issues/90)) ([b7fce58](https://github.com/Tektii/trading-gateway/commit/b7fce58eb324885d0bc21a9a66243177183bdfba))


### Bug Fixes

* **core:** drop unused cancel_associated_orders from close request ([#139](https://github.com/Tektii/trading-gateway/issues/139)) ([15eef92](https://github.com/Tektii/trading-gateway/commit/15eef92650afa3dc45a6d625580d3e58afe0a5ac))
* **core:** log accepted order submissions at debug ([#167](https://github.com/Tektii/trading-gateway/issues/167)) ([6b8e858](https://github.com/Tektii/trading-gateway/commit/6b8e858124399a40c773d2f65a8cd111ed7c179a))
* **core:** register attached SL/TP exits in the order-submit path ([#81](https://github.com/Tektii/trading-gateway/issues/81)) ([6e0d677](https://github.com/Tektii/trading-gateway/commit/6e0d67789f3051c162ef1b84b96cb39186e3f2c5))
* **core:** stop forgetting exits that are live or awaiting a fill ([#177](https://github.com/Tektii/trading-gateway/issues/177)) ([5ac4afe](https://github.com/Tektii/trading-gateway/commit/5ac4afe882309953981b6aef66f2243fa254983f))
* **core:** wait for strategy close frames before shutdown returns ([35aa488](https://github.com/Tektii/trading-gateway/commit/35aa48896b247650bdbd12c7ee675662fb4d504c))
* **deps:** clear cargo-deny advisories and move to utoipa 6 ([#153](https://github.com/Tektii/trading-gateway/issues/153)) ([5d6fc10](https://github.com/Tektii/trading-gateway/commit/5d6fc10c9f1a7fcfcd1c2f7d2e1444834e37f5b5))
* **examples:** allow tektii 2.x in the python templates ([#168](https://github.com/Tektii/trading-gateway/issues/168)) ([dd7af6a](https://github.com/Tektii/trading-gateway/commit/dd7af6a279bd8b57600877aae6cb6abbf1ff87cd))
* **examples:** make ma_crossover and rsi_momentum templates symbol-agnostic ([#75](https://github.com/Tektii/trading-gateway/issues/75)) ([97e5763](https://github.com/Tektii/trading-gateway/commit/97e57638980d18344cf32963e2a1f2728e4502ef))
* **examples:** make ma_crossover template trade in backtests ([#72](https://github.com/Tektii/trading-gateway/issues/72)) ([e139e27](https://github.com/Tektii/trading-gateway/commit/e139e27a1e181e86f17ed4f39a35b02257b89e59))
* **examples:** pin linux/amd64 in template Dockerfiles ([#103](https://github.com/Tektii/trading-gateway/issues/103)) ([00477e9](https://github.com/Tektii/trading-gateway/commit/00477e97f8b252da941ddc938e128a3c2add1783))
* **exit-management:** target the parent position on synthesized exit legs ([#122](https://github.com/Tektii/trading-gateway/issues/122)) ([860fef7](https://github.com/Tektii/trading-gateway/commit/860fef7579e69214040101552c97c3720f5a56e1))
* **gateway:** echo engine event_id so local acks don't pace the sim ([#115](https://github.com/Tektii/trading-gateway/issues/115)) ([a8e4401](https://github.com/Tektii/trading-gateway/commit/a8e4401d1d0d3a43db4a957578908b98d72cb1a1))
* **gateway:** exit 76 before telling the strategy the run is ending ([#169](https://github.com/Tektii/trading-gateway/issues/169)) ([2997cba](https://github.com/Tektii/trading-gateway/commit/2997cbac225a1168f7a2d8a627ffa0964cf53f10))
* **gateway:** relay engine's end-of-backtest terminal and flush-ack ([#68](https://github.com/Tektii/trading-gateway/issues/68)) ([9be83f7](https://github.com/Tektii/trading-gateway/commit/9be83f730955dfa99fc5388a5f4142abf99f1437))
* **gateway:** release engine ACKs by echoed event_id, not queue position ([#116](https://github.com/Tektii/trading-gateway/issues/116)) ([cbc24ae](https://github.com/Tektii/trading-gateway/commit/cbc24ae4990ee14781a8ae6a8ff1a1cf2173b799))
* **main:** silence unused_async on register_adapter for saxo-less builds ([#137](https://github.com/Tektii/trading-gateway/issues/137)) ([9e8fe1c](https://github.com/Tektii/trading-gateway/commit/9e8fe1c28829a4730ea17c6e77e0c7a9bd2130e8))
* **oanda:** derive stream-fill order context from the fill reason ([#92](https://github.com/Tektii/trading-gateway/issues/92)) ([e63f798](https://github.com/Tektii/trading-gateway/commit/e63f7989f91fa969d07f2a247c60f5993d1a4f0d))
* **oanda:** deserialize orderID/tradeID wire spelling on transactions ([#87](https://github.com/Tektii/trading-gateway/issues/87)) ([eb12373](https://github.com/Tektii/trading-gateway/commit/eb12373f74fad73767e2484b4e15d4ed6ff2c6a0))
* **oanda:** emit per-fill account snapshots from the REST fill path ([#86](https://github.com/Tektii/trading-gateway/issues/86)) ([036fcdc](https://github.com/Tektii/trading-gateway/commit/036fcdc7d0ab3fbfe506e3124673094077757476))
* **oanda:** emit transaction-stream events inline and dedupe against REST fills ([#91](https://github.com/Tektii/trading-gateway/issues/91)) ([3dc4f0e](https://github.com/Tektii/trading-gateway/commit/3dc4f0ee661a2db9c0f970c25c819eae4791adcb))
* **oanda:** propagate client ids onto native TP/SL legs ([#82](https://github.com/Tektii/trading-gateway/issues/82)) ([3f8bbd1](https://github.com/Tektii/trading-gateway/commit/3f8bbd1067f5a6798ed18617c5a7ac77d1ddd834))
* **oanda:** read the same REST URL override for adapter and stream ([#155](https://github.com/Tektii/trading-gateway/issues/155)) ([60d2a85](https://github.com/Tektii/trading-gateway/commit/60d2a8547a263594b07df302bb12dd5b4af774ec))
* **oanda:** report real quantities for partially filled IOC orders ([#88](https://github.com/Tektii/trading-gateway/issues/88)) ([e918283](https://github.com/Tektii/trading-gateway/commit/e9182832b3f6121ef42cf0c5b721535f06e7b7a9))
* **oanda:** report synchronous order cancels from the REST create response ([#85](https://github.com/Tektii/trading-gateway/issues/85)) ([b6d55c8](https://github.com/Tektii/trading-gateway/commit/b6d55c84ea9ef22b7f9f0f66ca71c9fc763a0f0a))
* **oanda:** report the position each fill acted on ([#129](https://github.com/Tektii/trading-gateway/issues/129)) ([b6b976e](https://github.com/Tektii/trading-gateway/commit/b6b976edc8bb91f40e60a58e0ab5ae3ef18ca276))
* **oanda:** retry the candle poll on transient HTTP failures ([#93](https://github.com/Tektii/trading-gateway/issues/93)) ([5553fbf](https://github.com/Tektii/trading-gateway/commit/5553fbf17d140014a6b30f0755f76e73ccfdf950))
* **oanda:** send positionFill so reduce-only exits cannot open a trade ([#130](https://github.com/Tektii/trading-gateway/issues/130)) ([188081e](https://github.com/Tektii/trading-gateway/commit/188081e8815e4d3d72c5599dfb434385dd5b4731))
* **oanda:** surface native bracket SL/TP legs as order events ([#99](https://github.com/Tektii/trading-gateway/issues/99)) ([7ee948f](https://github.com/Tektii/trading-gateway/commit/7ee948f5225cd9e85346645a1b140608135d9bbe))
* **registry:** don't mark undelivered engine events as sent (TEK-1315) ([#110](https://github.com/Tektii/trading-gateway/issues/110)) ([c33a059](https://github.com/Tektii/trading-gateway/commit/c33a059eb2c3b10fb233025d34ec7484902b7946))
* **tektii:** advertise stop-limit in provider capabilities ([#140](https://github.com/Tektii/trading-gateway/issues/140)) ([45d6854](https://github.com/Tektii/trading-gateway/commit/45d68548422c40ae416b1627eac64f48b22e94a0))
* **tektii:** connect to the engine only after a strategy attaches ([#104](https://github.com/Tektii/trading-gateway/issues/104)) ([b5abab1](https://github.com/Tektii/trading-gateway/commit/b5abab1cb66b2ba66047c5f5efcc9230db782889))
* **tektii:** drop empty strategy ACKs so they don't pop the engine FIFO ([#109](https://github.com/Tektii/trading-gateway/issues/109)) ([dac10bc](https://github.com/Tektii/trading-gateway/commit/dac10bcc56f6af43e73d0d964c19e7650a9d36bd))
* **tektii:** preserve engine error distinction on 404s ([#101](https://github.com/Tektii/trading-gateway/issues/101)) ([d518fbd](https://github.com/Tektii/trading-gateway/commit/d518fbd905a0f5950d4d241c537aa1a97b09864b))
* **tektii:** release engine events FIFO one-per-ack instead of drain-all ([#89](https://github.com/Tektii/trading-gateway/issues/89)) ([a854882](https://github.com/Tektii/trading-gateway/commit/a8548828a404768bfdf0ef99a6c01364a283de62))
* **tektii:** restore auto-correlation ACK pacing (revert [#109](https://github.com/Tektii/trading-gateway/issues/109)) ([#114](https://github.com/Tektii/trading-gateway/issues/114)) ([0f71e1a](https://github.com/Tektii/trading-gateway/commit/0f71e1a090038db52615edc8ff4eacde6c59b562))
* **tektii:** send every requested order status to the engine ([#135](https://github.com/Tektii/trading-gateway/issues/135)) ([5d7060a](https://github.com/Tektii/trading-gateway/commit/5d7060acade13cb2c82207ec9463b9d4c83f7f0f))
* **tektii:** set TCP_NODELAY on the engine socket to kill the ~40ms ACK stall ([#111](https://github.com/Tektii/trading-gateway/issues/111)) ([3dc4221](https://github.com/Tektii/trading-gateway/commit/3dc422147d28ff0a7cce0c3cc755634d278bbd73))
* **tektii:** surface engine validation message on rejected orders ([#123](https://github.com/Tektii/trading-gateway/issues/123)) ([dffb561](https://github.com/Tektii/trading-gateway/commit/dffb56105d9aa4c8e5e84785f53ecf89d0ce56fd))

## [0.2.0](https://github.com/Tektii/trading-gateway/compare/v0.1.0...v0.2.0) (2026-05-26)


### Features

* Add issue templates, changelog, and reorganise README ([6fc091b](https://github.com/Tektii/trading-gateway/commit/6fc091b65e13bb1e7567f095302117dcf028b440))
* **cleanup:** add comprehensive cleanup script for build artifacts and Docker resources ([58c4409](https://github.com/Tektii/trading-gateway/commit/58c44098759e68d4efb9802599eca6a4538adbe0))
* Enhance AlpacaAdapter with data feed support and improve error handling ([5635b42](https://github.com/Tektii/trading-gateway/commit/5635b42848784bd7aa076b28ae30205440b0a978))
* enhance WebSocket provider to support upstream event filtering ([c06f1c0](https://github.com/Tektii/trading-gateway/commit/c06f1c0b1bcbc694ad17e2cabc933154daf09154))
* **examples:** warm indicator state from history on live start ([767a586](https://github.com/Tektii/trading-gateway/commit/767a58688d84752d1fef6b5aa779daa4f6f96fdb))
* **examples:** warm indicator state from history on live start ([8f62e6f](https://github.com/Tektii/trading-gateway/commit/8f62e6fc9e1a77fde0e0c191595e29536380a882))
* **health:** expose build git SHA and version at runtime (TEK-580) ([#52](https://github.com/Tektii/trading-gateway/issues/52)) ([9561b44](https://github.com/Tektii/trading-gateway/commit/9561b44af3a0ee2b9a6d30bf7fab52c714cb94d2))
* **mock:** default to candle event streaming ([bec872f](https://github.com/Tektii/trading-gateway/commit/bec872f9c1d8cf06f3b62e336b8708c3e87be5e7))
* **oanda:** emit live M1 candle stream via REST poll (TEK-599) ([#53](https://github.com/Tektii/trading-gateway/issues/53)) ([7946896](https://github.com/Tektii/trading-gateway/commit/79468967d7800a89dc3b0736a4fe622a2a7495dc))
* **templates:** SDK-based Python strategy templates ([040ebcb](https://github.com/Tektii/trading-gateway/commit/040ebcb2b5a82851ba892702fde13112df88ca8b))


### Bug Fixes

* **adapter:** map HTTP 403 errors to OrderRejected for better clarity on order-level issues ([68fd254](https://github.com/Tektii/trading-gateway/commit/68fd25457150ae88a4da07dd79b3cbe23af2519c))
* **alpaca:** allow data_url to be configured independently of base_url ([f4d4f09](https://github.com/Tektii/trading-gateway/commit/f4d4f09a8825af55b96c601e8bb524f86e5d0ca4))
* **alpaca:** handle binary WebSocket frames on trading stream (TEK-573) ([#48](https://github.com/Tektii/trading-gateway/issues/48)) ([a14444f](https://github.com/Tektii/trading-gateway/commit/a14444f048795d4f04496a4e82408ed70310c056))
* **api:** allow OptionalValidatedJson with no Content-Type ([882c896](https://github.com/Tektii/trading-gateway/commit/882c896b298a1adb0cce43637dfc5c7924621f1f))
* **ci:** use simple release-type for cargo workspace ([#27](https://github.com/Tektii/trading-gateway/issues/27)) ([6774c7b](https://github.com/Tektii/trading-gateway/commit/6774c7bbe8ab45e88db93ea9c671aef4c9f07631))
* Correct provider connection task logging in main function ([6e7a822](https://github.com/Tektii/trading-gateway/commit/6e7a822417a8f60dac8dfc7ad99411c0cf1cb3c5))
* **dependencies:** update rand version to 0.9.4 for improved functionality ([6352d98](https://github.com/Tektii/trading-gateway/commit/6352d98e49e7138719cdc283679c78cf8e5ea0d5))
* **dependencies:** update tektii version constraint to &gt;=1.5.1,&lt;2 in pyproject.toml ([55d76bf](https://github.com/Tektii/trading-gateway/commit/55d76bf69179c9d9f0ac6cf4a1072f6ea2439764))
* Improve logging for subscriptions and provider connections in main function ([125f839](https://github.com/Tektii/trading-gateway/commit/125f8398945f0a58362ce1b0dc83c7647f135f19))
* **oanda:** broadcast REST market-order fills to WS clients (TEK-602) ([#54](https://github.com/Tektii/trading-gateway/issues/54)) ([0a94134](https://github.com/Tektii/trading-gateway/commit/0a94134c2e05546fdb55310699e1a7eb8d8ec5f3))
* **oanda:** cancel per-task tokens in disconnect (TEK-658) ([#65](https://github.com/Tektii/trading-gateway/issues/65)) ([009e451](https://github.com/Tektii/trading-gateway/commit/009e451bfe108567fce8ac72aac706b8d5c3cba4))
* **oanda:** cancel-and-replace transaction stream task on reconnect (TEK-601) ([#63](https://github.com/Tektii/trading-gateway/issues/63)) ([651bfbf](https://github.com/Tektii/trading-gateway/commit/651bfbf4b0281db341e3422a8b76539c7cc55a26))
* **protocol:** default Trade.liquidation when omitted by engine (TEK-286) ([#41](https://github.com/Tektii/trading-gateway/issues/41)) ([16472dc](https://github.com/Tektii/trading-gateway/commit/16472dc1d7187aa65bc369332f966aecb513a722))
* Reorder imports for consistency in main.rs ([26b2bda](https://github.com/Tektii/trading-gateway/commit/26b2bda5ed4622b691ebf6edfe8f3c0a6911d07b))
* Resolve breaking changes from reqwest 0.13 and hmac 0.13 upgrades ([3e2e019](https://github.com/Tektii/trading-gateway/commit/3e2e019401bec8f95118c4e73f24addb092b5ba1))
* **symbols:** gateway is symbol pass-through, align templates to engine-native form (TEK-269) ([#49](https://github.com/Tektii/trading-gateway/issues/49)) ([fadd605](https://github.com/Tektii/trading-gateway/commit/fadd6055caa55d211d3bf99d0f6907c3f00f2f2d))
* **tektii:** propagate engine average_fill_price to clients (TEK-603) ([c968f9d](https://github.com/Tektii/trading-gateway/commit/c968f9dc857e558dbe6fb5cc5d16539b1774909c))
* **tektii:** tie pending-ID drain to actual send_to success ([#39](https://github.com/Tektii/trading-gateway/issues/39)) ([660e561](https://github.com/Tektii/trading-gateway/commit/660e5614db7ffcd31056efe31e3abea1b33e8d56))
* Update account information description to include buying power ([39ae4a7](https://github.com/Tektii/trading-gateway/commit/39ae4a7e18df2b7656ba61a4832a0f4f227cda91))
* Update dependencies to use 'tektii' instead of 'tektii-gateway' in examples ([1f3b81a](https://github.com/Tektii/trading-gateway/commit/1f3b81a8eb42ad53feef44d9c83a14311f2b8513))
* Update deploy-pages action version in GitHub Actions workflow ([db8f97a](https://github.com/Tektii/trading-gateway/commit/db8f97a38a86f37782d39df87d3234b2959cee72))

## [Unreleased]

### Added

- Unified REST + WebSocket trading API with support for multiple brokers
- Broker-agnostic exit management (stop-loss, take-profit, trailing stops) with state persistence
- Automatic reconnection with exponential backoff
- Prometheus metrics at `/metrics`
- API key authentication with network isolation guidance
- Docker images (Debian and distroless) for amd64 and arm64
- OpenAPI specification with hosted API docs
- Python and Node.js example strategies
- Mock provider for zero-credential testing
