//! Moving a stop-loss or take-profit on the engine must never silently lose it.
//!
//! The engine cannot modify an order, so a move cancels the resting exit before
//! the new one is accepted. If the new one is rejected, the original has to be
//! put back, or the position reported as unprotected.

mod helpers;

use std::sync::{Arc, Mutex, MutexGuard};

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tektii_gateway_core::exit_management::{
    ExitHandler, ExitHandling, ExitLegType, ReplaceExitLegError,
};
use tektii_gateway_core::models::{ExitLegPlacement, OrderRequest, Side, TradingPlatform};
use tektii_gateway_tektii::TektiiAdapter;
use tektii_gateway_test_support::wiremock_helpers::start_mock_server;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use helpers::{engine_order_handle_json, engine_order_json, engine_position_json, test_adapter};

const PARENT: &str = "parent-1";
const POSITION_ID: &str = "pos-1";
/// The engine rejects a price that is off the instrument's tick size.
const OFF_TICK: Decimal = dec!(95.003);

#[derive(Clone)]
struct EngineOrder {
    id: String,
    client_order_id: String,
    order_type: String,
    price: Decimal,
    quantity: Decimal,
    reduce_only: bool,
    open: bool,
}

/// An engine in netting mode. It accepts exits as `exit-1`, `exit-2`, ... and
/// rejects off-tick prices, reduce-only orders for more than is left of the
/// position once other resting ones are taken off, and anything past `max_accepted`.
struct EngineState {
    position: Decimal,
    orders: Vec<EngineOrder>,
    submitted_prices: Vec<Decimal>,
    max_accepted: usize,
    reads_fail_after_cancel: bool,
}

impl EngineState {
    fn submit(&mut self, body: &Value) -> ResponseTemplate {
        let decimal = |field: &str| serde_json::from_value::<Decimal>(body[field].clone()).ok();
        let price = decimal("stop_price")
            .or_else(|| decimal("limit_price"))
            .expect("exit order carries a price");
        let quantity = decimal("quantity").expect("quantity");
        let reduce_only = body["reduce_only"] == true;
        self.submitted_prices.push(price);

        let resting: Decimal = self
            .open()
            .iter()
            .filter(|order| order.reduce_only)
            .map(|order| order.quantity)
            .sum();
        let refusal = if price == OFF_TICK {
            Some("Stop price is not aligned to tick size 0.01")
        } else if reduce_only && quantity > self.position - resting {
            Some("reduce_only=true but order quantity exceeds position size")
        } else if self.orders.len() == self.max_accepted {
            Some("order refused")
        } else {
            None
        };
        if let Some(message) = refusal {
            return ResponseTemplate::new(422).set_body_json(json!({
                "error": { "code": "VALIDATION_ERROR", "message": message }
            }));
        }

        let id = format!("exit-{}", self.orders.len() + 1);
        let client_order_id = body["client_order_id"].as_str().expect("client id");
        self.orders.push(EngineOrder {
            id: id.clone(),
            client_order_id: client_order_id.to_string(),
            order_type: body["order_type"].as_str().expect("type").to_string(),
            price,
            quantity,
            reduce_only,
            open: true,
        });
        ResponseTemplate::new(201).set_body_json(engine_order_handle_json(
            &json!({ "id": id, "client_order_id": client_order_id }),
        ))
    }

    fn read(&self, id: &str) -> ResponseTemplate {
        if self.reads_fail_after_cancel && self.orders.iter().any(|order| !order.open) {
            return ResponseTemplate::new(503);
        }
        let order = self.orders.iter().find(|order| order.id == id);
        let order = order.expect("order exists");
        ResponseTemplate::new(200).set_body_json(engine_order_json(&json!({
            "id": order.id,
            "client_order_id": order.client_order_id,
            "order_type": order.order_type,
            "side": "sell",
            "quantity": order.quantity,
            "price": order.price,
            "status": if order.open { "open" } else { "cancelled" },
        })))
    }

    fn cancel(&mut self, id: &str) -> ResponseTemplate {
        let order = self.orders.iter_mut().find(|order| order.id == id);
        order.expect("order exists").open = false;
        ResponseTemplate::new(200)
    }

    fn open(&self) -> Vec<EngineOrder> {
        self.orders.iter().filter(|o| o.open).cloned().collect()
    }

    /// Price and quantity of every order resting at the engine.
    fn resting(&self) -> Vec<(Decimal, Decimal)> {
        self.open().iter().map(|o| (o.price, o.quantity)).collect()
    }
}

struct Engine {
    state: Arc<Mutex<EngineState>>,
    adapter: TektiiAdapter,
    exits: ExitHandler,
    _server: MockServer,
}

impl Engine {
    async fn start(position: Decimal) -> Self {
        let (server, base_url) = start_mock_server().await;
        let state = Arc::new(Mutex::new(EngineState {
            position,
            orders: Vec::new(),
            submitted_prices: Vec::new(),
            max_accepted: usize::MAX,
            reads_fail_after_cancel: false,
        }));

        let engine = Arc::clone(&state);
        Mock::given(method("POST"))
            .and(path("/api/v1/orders"))
            .respond_with(move |request: &Request| {
                let body = request.body_json().expect("order body");
                engine.lock().expect("lock").submit(&body)
            })
            .mount(&server)
            .await;
        for http_method in ["GET", "DELETE"] {
            let engine = Arc::clone(&state);
            Mock::given(method(http_method))
                .and(path_regex("^/api/v1/orders/exit-"))
                .respond_with(move |request: &Request| {
                    let id = request.url.path().rsplit('/').next().expect("order id");
                    let mut engine = engine.lock().expect("lock");
                    if http_method == "GET" {
                        engine.read(id)
                    } else {
                        engine.cancel(id)
                    }
                })
                .mount(&server)
                .await;
        }
        let engine = Arc::clone(&state);
        Mock::given(method("GET"))
            .and(path("/api/v1/positions"))
            .respond_with(move |_: &Request| {
                let quantity = engine.lock().expect("lock").position;
                let position = json!({ "id": POSITION_ID, "quantity": quantity });
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "positions": [engine_position_json(&position)] }))
            })
            .mount(&server)
            .await;

        Self {
            state,
            adapter: test_adapter(&base_url),
            exits: ExitHandler::with_defaults(TradingPlatform::Tektii),
            _server: server,
        }
    }

    fn state(&self) -> MutexGuard<'_, EngineState> {
        self.state.lock().expect("lock")
    }

    /// Fill `parent`, an entry for `total` whose exit at 90 follows each fill.
    async fn enter(&self, parent: &str, leg_type: ExitLegType, total: Decimal, fills: &[Decimal]) {
        let mut entry = OrderRequest::market("AAPL", Side::Buy, total);
        match leg_type {
            ExitLegType::StopLoss => entry.stop_loss = Some(dec!(90)),
            ExitLegType::TakeProfit => entry.take_profit = Some(dec!(90)),
        }
        self.exits.register(parent, &entry).expect("register exit");
        for filled in fills {
            self.exits
                .handle_fill(
                    parent,
                    *filled,
                    total,
                    None,
                    Some(POSITION_ID),
                    &self.adapter,
                )
                .await;
        }
    }

    async fn move_exit(
        &self,
        leg_type: ExitLegType,
        price: Decimal,
    ) -> Result<ExitLegPlacement, ReplaceExitLegError> {
        let leg = self
            .exits
            .live_exit_leg(POSITION_ID, leg_type)
            .expect("exit is resting before the move");
        self.exits
            .replace_exit_leg(&leg.placeholder_id, price, &self.adapter)
            .await
    }
}

/// A position of 2 with one stop for all of it.
async fn position_with_stop() -> Engine {
    let engine = Engine::start(dec!(2)).await;
    engine
        .enter(PARENT, ExitLegType::StopLoss, dec!(2), &[dec!(2)])
        .await;
    engine
}

async fn assert_rejected_move_restores(leg_type: ExitLegType) {
    let engine = Engine::start(dec!(1)).await;
    engine.enter(PARENT, leg_type, dec!(1), &[dec!(1)]).await;

    let error = engine.move_exit(leg_type, OFF_TICK).await.unwrap_err();

    assert!(
        matches!(error, ReplaceExitLegError::StillProtected(_)),
        "got {error:?}"
    );
    assert_eq!(
        engine.state().submitted_prices,
        [dec!(90), OFF_TICK, dec!(90)],
        "the original exit must be placed again after the rejection"
    );
    let leg = engine
        .exits
        .live_exit_leg(POSITION_ID, leg_type)
        .expect("the restored exit is tracked");
    assert_eq!(leg.trigger_price, dec!(90));
    assert_eq!(leg.status.actual_orders()[0].order_id, "exit-2");
}

#[tokio::test]
async fn a_rejected_stop_loss_move_restores_the_original() {
    assert_rejected_move_restores(ExitLegType::StopLoss).await;
}

#[tokio::test]
async fn a_rejected_take_profit_move_restores_the_original() {
    assert_rejected_move_restores(ExitLegType::TakeProfit).await;
}

#[tokio::test]
async fn a_move_that_cannot_be_undone_reports_the_position_unprotected() {
    let engine = position_with_stop().await;
    engine.state().max_accepted = 1;

    let moved = engine.move_exit(ExitLegType::StopLoss, OFF_TICK).await;

    assert!(
        matches!(
            &moved,
            Err(ReplaceExitLegError::Unprotected { cancelled_order_id, .. })
                if cancelled_order_id == "exit-1"
        ),
        "got {moved:?}"
    );
}

#[tokio::test]
async fn a_stop_moved_after_a_partial_close_covers_what_is_left() {
    let engine = position_with_stop().await;
    engine.state().position = dec!(1);

    let moved = engine.move_exit(ExitLegType::StopLoss, dec!(95)).await;

    assert!(moved.is_ok(), "got {moved:?}");
    assert_eq!(engine.state().resting(), [(dec!(95), dec!(1))]);
    let leg = engine
        .exits
        .live_exit_leg(POSITION_ID, ExitLegType::StopLoss)
        .expect("the moved stop is tracked");
    assert_eq!(leg.status.actual_orders()[0].quantity, dec!(1));
}

#[tokio::test]
async fn a_move_rejected_after_a_partial_close_restores_what_is_left() {
    let engine = position_with_stop().await;
    engine.state().position = dec!(1);

    let moved = engine.move_exit(ExitLegType::StopLoss, OFF_TICK).await;

    assert!(
        matches!(moved, Err(ReplaceExitLegError::StillProtected(_))),
        "got {moved:?}"
    );
    assert_eq!(engine.state().resting(), [(dec!(90), dec!(1))]);
}

/// The engine counts the leg's other orders against the position, so the first
/// one moved has no room until the rest have moved too.
#[tokio::test]
async fn a_stop_resting_as_several_orders_moves_after_a_partial_close() {
    let engine = Engine::start(dec!(2)).await;
    engine
        .enter(PARENT, ExitLegType::StopLoss, dec!(2), &[dec!(1), dec!(2)])
        .await;
    assert_eq!(engine.state().resting().len(), 2, "one stop per fill");
    engine.state().position = dec!(1);

    let moved = engine.move_exit(ExitLegType::StopLoss, dec!(95)).await;

    assert_eq!(moved.expect("moved").order_ids, ["exit-3"]);
    assert_eq!(engine.state().resting(), [(dec!(95), dec!(1))]);
}

#[tokio::test]
async fn a_stop_with_nothing_left_to_cover_is_not_cancelled() {
    let engine = Engine::start(dec!(5)).await;
    for (parent, quantity) in [(PARENT, dec!(2)), ("parent-2", dec!(3))] {
        engine
            .enter(parent, ExitLegType::StopLoss, quantity, &[quantity])
            .await;
    }
    engine.state().position = dec!(2);

    let moved = engine
        .exits
        .replace_exit_leg("exit:sl:parent-1", dec!(95), &engine.adapter)
        .await;

    assert!(
        matches!(moved, Err(ReplaceExitLegError::StillProtected(_))),
        "got {moved:?}"
    );
    assert_eq!(engine.state().resting().len(), 2, "both stops still rest");
}

#[tokio::test]
async fn a_failed_read_after_the_cancel_does_not_stop_the_move() {
    let engine = position_with_stop().await;
    engine.state().reads_fail_after_cancel = true;

    let moved = engine.move_exit(ExitLegType::StopLoss, dec!(95)).await;

    assert!(moved.is_ok(), "got {moved:?}");
    assert_eq!(engine.state().resting(), [(dec!(95), dec!(2))]);
}

#[tokio::test]
async fn moved_exits_never_share_a_client_order_id() {
    let engine = Engine::start(dec!(2)).await;
    engine
        .enter(PARENT, ExitLegType::StopLoss, dec!(3), &[dec!(1), dec!(2)])
        .await;
    for price in [dec!(95), dec!(96)] {
        let moved = engine.move_exit(ExitLegType::StopLoss, price).await;
        assert_eq!(moved.expect("moved").order_ids.len(), 2);
    }
    // The rest of the entry fills after the moves and adds another stop.
    engine.state().position = dec!(3);
    engine
        .exits
        .handle_fill(
            PARENT,
            dec!(3),
            dec!(3),
            None,
            Some(POSITION_ID),
            &engine.adapter,
        )
        .await;

    let orders = engine.state().orders.clone();
    let ids: Vec<&str> = orders.iter().map(|o| o.client_order_id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "parent-1-sl",
            "parent-1-sl-1",
            "parent-1-sl-2",
            "parent-1-sl-3",
            "parent-1-sl-4",
            "parent-1-sl-5",
            "parent-1-sl-6",
        ]
    );
}
