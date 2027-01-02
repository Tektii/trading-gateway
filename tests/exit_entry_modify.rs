//! Modifying an entry order must not lose the exits waiting on it.
//!
//! Some brokers modify by replacing the order with a new one under a new id. The
//! exits wait on the entry order's id, so they have to move to the replacement.
//!
//! As in `exit_registration_submit_path`, tests await the strategy broadcast of
//! each injected event, which is sent only after exit processing has finished.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tektii_gateway_core::adapter::BracketStrategy;
use tektii_gateway_core::error::{GatewayError, GatewayResult};
use tektii_gateway_core::exit_management::{ExitHandler, ExitHandling};
use tektii_gateway_core::models::{
    ModifyOrderResult, OrderHandle, OrderStatus, OrderType, PositionSide, TradingPlatform,
};
use tektii_gateway_core::websocket::messages::{OrderEventType, WsErrorCode, WsMessage};
use tektii_gateway_test_support::harness::{
    StrategyClient, TestGateway, spawn_test_gateway_with_exit_management,
};
use tektii_gateway_test_support::mock_adapter::MockTradingAdapter;
use tektii_gateway_test_support::models::{test_order, test_order_request};

const PLATFORM: TradingPlatform = TradingPlatform::AlpacaPaper;
const TIMEOUT: Duration = Duration::from_secs(2);
const ORIGINAL: &str = "entry-1";
const REPLACEMENT: &str = "entry-2";

/// Accepts the entry as `ORIGINAL` and answers its modify with `response`.
fn adapter(response: GatewayResult<ModifyOrderResult>) -> MockTradingAdapter {
    MockTradingAdapter::new(PLATFORM)
        .with_bracket_strategy(BracketStrategy::PendingSlTp)
        .with_submit_order_response(Ok(OrderHandle {
            id: ORIGINAL.to_string(),
            client_order_id: None,
            correlation_id: None,
            status: OrderStatus::Open,
        }))
        .with_modify_order_response(ORIGINAL, response)
}

fn replaced() -> GatewayResult<ModifyOrderResult> {
    replaced_by(REPLACEMENT)
}

fn replaced_by(id: &str) -> GatewayResult<ModifyOrderResult> {
    let mut order = test_order();
    order.id = id.to_string();
    order.client_order_id = Some("client-2".to_string());
    order.quantity = dec!(3);
    Ok(ModifyOrderResult {
        order,
        previous_order_id: Some(ORIGINAL.to_string()),
    })
}

struct Fixture {
    gw: TestGateway,
    client: StrategyClient,
    adapter: Arc<MockTradingAdapter>,
}

impl Fixture {
    /// Start a gateway and submit the entry, with `exits` merged into the request.
    async fn new(adapter: MockTradingAdapter, exits: Value) -> Self {
        let adapter = Arc::new(adapter);
        let gw = spawn_test_gateway_with_exit_management(Arc::clone(&adapter)).await;
        let client = StrategyClient::connect(&gw).await;

        let mut body = json!({
            "symbol": "AAPL",
            "side": "BUY",
            "order_type": "LIMIT",
            "limit_price": "100",
            "quantity": "2",
            "client_order_id": "client-1",
        });
        let fields = body.as_object_mut().expect("object");
        fields.extend(exits.as_object().expect("object").clone());
        let response = reqwest::Client::new()
            .post(format!("{}/orders", gw.base_url()))
            .json(&body)
            .send()
            .await
            .expect("submit");
        assert_eq!(response.status(), 201);

        Self {
            gw,
            client,
            adapter,
        }
    }

    async fn modify(&self, body: Value) -> reqwest::StatusCode {
        reqwest::Client::new()
            .patch(format!("{}/orders/{ORIGINAL}", self.gw.base_url()))
            .json(&body)
            .send()
            .await
            .expect("modify")
            .status()
    }

    async fn event(&mut self, event: OrderEventType, order_id: &str, filled: Decimal) {
        let mut order = test_order();
        order.id = order_id.to_string();
        order.quantity = dec!(3);
        order.filled_quantity = filled;
        self.gw.inject_event(WsMessage::Order {
            event,
            order,
            parent_order_id: None,
            timestamp: Utc::now(),
        });
        match self.client.recv_message(TIMEOUT).await {
            Some(WsMessage::Order { order, .. }) => assert_eq!(order.id, order_id),
            other => panic!("expected order broadcast, got {other:?}"),
        }
    }

    /// Trigger price and quantity of each stop-loss and take-profit placed so far.
    fn placed(&self) -> (Vec<(Decimal, Decimal)>, Vec<(Decimal, Decimal)>) {
        let submitted = self.adapter.submitted_orders();
        let exits = &submitted[1..];
        let of_type = |order_type| {
            exits
                .iter()
                .filter(move |o| o.order_type == order_type)
                .map(|o| (o.stop_price.or(o.limit_price).expect("price"), o.quantity))
                .collect()
        };
        (of_type(OrderType::Stop), of_type(OrderType::Limit))
    }

    fn exits(&self) -> Arc<ExitHandler> {
        self.gw
            .state
            .exit_handler_registry()
            .get(&PLATFORM)
            .expect("exit handler")
    }
}

fn both_exits() -> Value {
    json!({ "stop_loss": "90", "take_profit": "120" })
}

#[tokio::test]
async fn replacement_keeps_the_waiting_exits() {
    let mut f = Fixture::new(adapter(replaced()), both_exits()).await;

    assert_eq!(f.modify(json!({ "limit_price": "101" })).await, 200);
    let still_on_original = f.exits().has_pending_for_primary(ORIGINAL);
    f.event(OrderEventType::OrderCancelled, ORIGINAL, dec!(0))
        .await;
    f.event(OrderEventType::OrderFilled, REPLACEMENT, dec!(3))
        .await;

    assert_eq!(
        f.placed(),
        (vec![(dec!(90), dec!(3))], vec![(dec!(120), dec!(3))])
    );
    assert!(!still_on_original);
}

#[tokio::test]
async fn exit_prices_in_the_modify_request_apply() {
    for (submitted, modify, expected_sl, expected_tp) in [
        (both_exits(), json!({ "stop_loss": "95" }), 95, Some(120)),
        (json!({ "take_profit": "120" }), both_exits(), 90, Some(120)),
        (json!({}), json!({ "stop_loss": "95" }), 95, None),
        // Not a usable price: the exit the order already has must survive.
        (both_exits(), json!({ "stop_loss": "0" }), 90, Some(120)),
    ] {
        let mut f = Fixture::new(adapter(replaced()), submitted).await;

        assert_eq!(f.modify(modify).await, 200);
        f.event(OrderEventType::OrderFilled, REPLACEMENT, dec!(3))
            .await;

        let leg = |price: i64| (Decimal::from(price), dec!(3));
        assert_eq!(
            f.placed(),
            (
                vec![leg(expected_sl)],
                expected_tp.map(leg).into_iter().collect()
            )
        );
    }
}

/// The original's cancel event releases its exits while the modify is running.
#[tokio::test]
async fn original_ending_before_the_modify_returns_keeps_the_exits() {
    let adapter = adapter(replaced()).with_modify_order_delay(Duration::from_millis(300));
    let mut f = Fixture::new(adapter, both_exits()).await;

    let url = format!("{}/orders/{ORIGINAL}", f.gw.base_url());
    let modify = tokio::spawn(
        reqwest::Client::new()
            .patch(url)
            .json(&json!({ "limit_price": "101" }))
            .send(),
    );
    while f.adapter.modified_orders().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    f.event(OrderEventType::OrderCancelled, ORIGINAL, dec!(0))
        .await;
    assert_eq!(f.exits().pending_count(), 0);
    assert_eq!(modify.await.expect("join").expect("modify").status(), 200);

    f.event(OrderEventType::OrderFilled, REPLACEMENT, dec!(3))
        .await;

    assert_eq!(
        f.placed(),
        (vec![(dec!(90), dec!(3))], vec![(dec!(120), dec!(3))])
    );
}

/// A broker can take longer to answer than the caller waits.
#[tokio::test]
async fn caller_giving_up_on_the_modify_does_not_cost_the_replacement_its_exits() {
    let adapter = adapter(replaced()).with_modify_order_delay(Duration::from_millis(500));
    let mut f = Fixture::new(adapter, both_exits()).await;

    let gave_up = reqwest::Client::new()
        .patch(format!("{}/orders/{ORIGINAL}", f.gw.base_url()))
        .json(&json!({ "limit_price": "101" }))
        .timeout(Duration::from_millis(200))
        .send()
        .await
        .expect_err("no answer yet");
    assert!(gave_up.is_timeout());
    assert_eq!(f.adapter.modified_orders().len(), 1);
    tokio::time::sleep(Duration::from_secs(1)).await;
    f.event(OrderEventType::OrderFilled, REPLACEMENT, dec!(3))
        .await;

    assert_eq!(
        f.placed(),
        (vec![(dec!(90), dec!(3))], vec![(dec!(120), dec!(3))])
    );
}

#[tokio::test]
async fn replacement_filling_before_the_modify_returns_gets_its_exits() {
    let mut f = Fixture::new(adapter(replaced()), both_exits()).await;
    f.event(OrderEventType::OrderFilled, REPLACEMENT, dec!(3))
        .await;

    assert_eq!(f.modify(json!({ "limit_price": "101" })).await, 200);

    assert_eq!(
        f.placed(),
        (vec![(dec!(90), dec!(3))], vec![(dec!(120), dec!(3))])
    );
}

/// As above, but the position closes before the exits have moved, because another
/// symbol's fill is being handled. Nothing is left for them to protect.
#[tokio::test]
async fn replacement_filled_and_closed_before_its_exits_move_places_nothing() {
    let adapter = adapter(replaced()).with_get_order_delay(Duration::from_millis(500));
    let mut f = Fixture::new(adapter, both_exits()).await;
    let mut other = test_order_request();
    other.symbol = "MSFT".to_string();
    other.stop_loss = Some(dec!(50));
    f.exits().register("other", &other).expect("register exit");
    f.event(OrderEventType::OrderFilled, REPLACEMENT, dec!(3))
        .await;

    let exits = f.exits();
    let (_, _, modified) = tokio::join!(
        exits.handle_fill("other", dec!(1), dec!(1), None, None, f.adapter.as_ref()),
        async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            f.exits()
                .cancel_for_position_close("AAPL", PositionSide::Long, None, f.adapter.as_ref())
                .await
        },
        async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            f.modify(json!({ "limit_price": "101" })).await
        },
    );

    assert_eq!(modified, 200);
    assert_eq!(f.placed(), (vec![(dec!(50), dec!(1))], vec![]));
}

/// Alpaca accepts a replace before it takes effect. If the original fills first,
/// the replacement is rejected and the fill still needs the original's exits.
#[tokio::test]
async fn original_filling_after_the_modify_still_gets_its_exits() {
    let mut f = Fixture::new(adapter(replaced()), both_exits()).await;
    assert_eq!(f.modify(json!({ "stop_loss": "95" })).await, 200);

    f.event(OrderEventType::OrderRejected, REPLACEMENT, dec!(0))
        .await;
    f.event(OrderEventType::OrderFilled, ORIGINAL, dec!(3))
        .await;

    assert_eq!(
        f.placed(),
        (vec![(dec!(90), dec!(3))], vec![(dec!(120), dec!(3))])
    );
    assert!(!f.exits().has_pending_for_primary(REPLACEMENT));
}

/// The original may still rest at the broker, so its exits go back to waiting on
/// it, whether the rejection arrives before or after the modify returns.
#[tokio::test]
async fn rejected_replacement_returns_the_exits_to_the_original() {
    for rejected_first in [true, false] {
        let mut f = Fixture::new(adapter(replaced()), both_exits()).await;
        if rejected_first {
            f.event(OrderEventType::OrderRejected, REPLACEMENT, dec!(0))
                .await;
        }
        assert_eq!(f.modify(json!({ "stop_loss": "95" })).await, 200);
        if !rejected_first {
            f.event(OrderEventType::OrderRejected, REPLACEMENT, dec!(0))
                .await;
        }

        assert_eq!(f.exits().waiting_exits(ORIGINAL).len(), 2);
        assert!(!f.exits().has_pending_for_primary(REPLACEMENT));
        f.event(OrderEventType::OrderFilled, ORIGINAL, dec!(3))
            .await;
        assert_eq!(
            f.placed(),
            (vec![(dec!(90), dec!(3))], vec![(dec!(120), dec!(3))])
        );
    }
}

/// The replacement being cancelled shows it took over; the original's own end is
/// final even if the replacement is then rejected.
#[tokio::test]
async fn exits_do_not_return_to_an_original_that_is_gone() {
    for ended in [vec![REPLACEMENT], vec![ORIGINAL, REPLACEMENT]] {
        let mut f = Fixture::new(adapter(replaced()), both_exits()).await;
        assert_eq!(f.modify(json!({ "limit_price": "101" })).await, 200);

        f.event(OrderEventType::OrderCancelled, ended[0], dec!(0))
            .await;
        for order_id in &ended[1..] {
            f.event(OrderEventType::OrderRejected, order_id, dec!(0))
                .await;
        }

        assert_eq!(f.exits().pending_count(), 0, "{ended:?}");
    }
}

/// The second modify must find the exits even if no rejection event was seen.
#[tokio::test]
async fn retrying_the_modify_after_a_rejected_replacement_keeps_the_exits() {
    for rejection_seen in [true, false] {
        let adapter =
            adapter(replaced()).with_modify_order_response(ORIGINAL, replaced_by("entry-3"));
        let mut f = Fixture::new(adapter, both_exits()).await;
        assert_eq!(f.modify(json!({ "limit_price": "101" })).await, 200);
        if rejection_seen {
            f.event(OrderEventType::OrderRejected, REPLACEMENT, dec!(0))
                .await;
        }

        assert_eq!(f.modify(json!({ "limit_price": "102" })).await, 200);
        f.event(OrderEventType::OrderFilled, "entry-3", dec!(3))
            .await;

        assert_eq!(
            f.placed(),
            (vec![(dec!(90), dec!(3))], vec![(dec!(120), dec!(3))])
        );
    }
}

#[tokio::test]
async fn failed_modify_leaves_the_exits_waiting_on_the_original() {
    let refused = Err(GatewayError::OrderNotModifiable {
        order_id: ORIGINAL.to_string(),
        reason: "refused".to_string(),
    });
    let mut f = Fixture::new(adapter(refused), both_exits()).await;

    assert_eq!(f.modify(json!({ "stop_loss": "95" })).await, 409);
    f.event(OrderEventType::OrderFilled, ORIGINAL, dec!(3))
        .await;

    assert_eq!(
        f.placed(),
        (vec![(dec!(90), dec!(3))], vec![(dec!(120), dec!(3))])
    );
}

/// Exits covering a filled quantity stay with the order that filled.
#[tokio::test]
async fn exits_of_a_partly_filled_entry_are_left_alone() {
    let mut f = Fixture::new(adapter(replaced()), both_exits()).await;
    f.event(OrderEventType::OrderPartiallyFilled, ORIGINAL, dec!(1))
        .await;
    let before = f.placed();

    assert_eq!(f.modify(json!({ "stop_loss": "95" })).await, 200);

    assert_eq!(f.placed(), before);
    assert_eq!(f.exits().get_placeholders_for_primary(ORIGINAL).len(), 2);
    assert!(!f.exits().has_pending_for_primary(REPLACEMENT));
}

/// The rest of the order fills under the new id, which no exit waits on.
#[tokio::test]
async fn modifying_a_partly_filled_entry_alerts_the_strategy_that_the_rest_has_no_exits() {
    for (submitted, modify, lost) in [
        (
            both_exits(),
            json!({ "limit_price": "101" }),
            vec!["StopLoss", "TakeProfit"],
        ),
        (
            json!({ "stop_loss": "90" }),
            json!({ "limit_price": "101" }),
            vec!["StopLoss"],
        ),
        (
            json!({ "stop_loss": "90" }),
            json!({ "take_profit": "120" }),
            vec!["StopLoss", "TakeProfit"],
        ),
    ] {
        let mut f = Fixture::new(adapter(replaced()), submitted).await;
        f.event(OrderEventType::OrderPartiallyFilled, ORIGINAL, dec!(1))
            .await;

        assert_eq!(f.modify(modify).await, 200);

        let Some(WsMessage::Error { code, details, .. }) = f.client.recv_message(TIMEOUT).await
        else {
            panic!("no alert for lost exits {lost:?}");
        };
        assert_eq!(code, WsErrorCode::PositionUnprotected);
        let details = details.expect("alert carries details");
        assert_eq!(details["order_id"], REPLACEMENT);
        assert_eq!(details["symbol"], "AAPL");
        let failed = details["failed_exits"].as_array().expect("failed exits");
        let legs: Vec<_> = failed.iter().map(|exit| &exit["type"]).collect();
        assert_eq!(legs, lost);
    }
}
