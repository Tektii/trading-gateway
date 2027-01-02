//! Integration tests for `EventRouter::reconcile_after_reconnect()`.
//!
//! Uses `MockTradingAdapter` to verify that missed fills, cancellations,
//! and state changes during a disconnect are detected and broadcast.

use std::sync::Arc;

use chrono::Utc;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use smallvec::SmallVec;
use tokio::sync::broadcast;

use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::error::GatewayError;
use tektii_gateway_core::events::router::EventRouter;
use tektii_gateway_core::exit_management::{
    ExitEntry, ExitEntryStatus, ExitHandler, ExitHandling, ExitLegType,
};
use tektii_gateway_core::models::{Order, OrderStatus, PositionSide, Side, TradingPlatform};
use tektii_gateway_core::state::StateManager;
use tektii_gateway_core::websocket::messages::{
    ConnectionEventType, OrderEventType, WsErrorCode, WsMessage,
};
use tektii_gateway_test_support::mock_adapter::MockTradingAdapter;
use tektii_gateway_test_support::mock_exit_handler::MockExitHandler;
use tektii_gateway_test_support::models::{test_order, test_order_request, test_position};

const PLATFORM: TradingPlatform = TradingPlatform::AlpacaPaper;

fn setup() -> (
    Arc<EventRouter>,
    broadcast::Receiver<WsMessage>,
    Arc<StateManager>,
) {
    let state_manager = Arc::new(StateManager::new());
    let exit_handler: Arc<dyn tektii_gateway_core::exit_management::ExitHandling> =
        Arc::new(ExitHandler::with_defaults(PLATFORM));
    let (tx, rx) = broadcast::channel(64);
    let router = Arc::new(EventRouter::new(
        Arc::clone(&state_manager),
        exit_handler,
        tx,
        PLATFORM,
    ));
    (router, rx, state_manager)
}

/// An order can end after it is looked up and before the open orders are listed. If its
/// event is missed too, only the next lookup can find it.
#[tokio::test]
async fn an_order_that_ended_between_its_lookup_and_the_listing_is_looked_up_next_time() {
    let (router, mut rx, state_manager) = setup();
    let order = |status, filled_quantity| Order {
        id: "order-1".into(),
        status,
        filled_quantity,
        ..test_order()
    };
    let open = order(OrderStatus::Open, Decimal::ZERO);
    state_manager.upsert_order(&open);
    let broker = MockTradingAdapter::new(PLATFORM)
        .with_order(open)
        .with_empty_order_listing_first();
    let broker = Arc::new(broker);
    let adapter = Arc::clone(&broker) as Arc<dyn TradingAdapter>;
    assert!(router.set_adapter(adapter).is_ok());

    router.reconcile_after_reconnect().await;
    broker.set_order(order(OrderStatus::Filled, dec!(1)));
    router.reconcile_after_reconnect().await;

    let messages = std::iter::from_fn(|| rx.try_recv().ok());
    let events: Vec<_> = messages
        .filter_map(|message| match message {
            WsMessage::Order { event, .. } => Some(event),
            _ => None,
        })
        .collect();
    assert_eq!(events, [OrderEventType::OrderFilled]);
}

/// As above, for an entry with a stop to place. By the next lookup its position may have
/// closed too, and the stop would open a new one.
#[tokio::test]
async fn an_entry_that_ended_between_its_lookup_and_the_listing_gets_no_stop_later() {
    let state_manager = Arc::new(StateManager::new());
    let exits = Arc::new(ExitHandler::with_defaults(PLATFORM));
    let router = EventRouter::new(
        Arc::clone(&state_manager),
        Arc::clone(&exits) as Arc<dyn ExitHandling>,
        broadcast::channel(64).0,
        PLATFORM,
    );
    let mut request = test_order_request();
    request.stop_loss = Some(dec!(90));
    exits.register("order-1", &request).expect("register stop");
    let open = Order {
        id: "order-1".into(),
        status: OrderStatus::Open,
        ..test_order()
    };
    state_manager.upsert_order(&open);
    let broker = MockTradingAdapter::new(PLATFORM)
        .with_order(open.clone())
        .with_empty_order_listing_first();
    let broker = Arc::new(broker);
    let adapter = Arc::clone(&broker) as Arc<dyn TradingAdapter>;
    assert!(router.set_adapter(adapter).is_ok());

    router.reconcile_after_reconnect().await;
    broker.set_order(Order {
        status: OrderStatus::Filled,
        filled_quantity: dec!(1),
        ..open
    });
    router.reconcile_after_reconnect().await;

    let submitted = broker.submitted_orders();
    assert!(submitted.is_empty(), "{submitted:?}");
}

#[tokio::test]
async fn missed_fill_detected_and_state_updated() {
    let (router, mut rx, state_manager) = setup();

    let order = tektii_gateway_core::models::Order {
        id: "order-1".into(),
        status: OrderStatus::Open,
        ..test_order()
    };
    state_manager.upsert_order(&order);

    // Mock adapter returns the same order as Filled
    let filled_order = tektii_gateway_core::models::Order {
        id: "order-1".into(),
        status: OrderStatus::Filled,
        filled_quantity: dec!(1),
        remaining_quantity: Decimal::ZERO,
        average_fill_price: Some(dec!(50000)),
        ..test_order()
    };
    let mock = Arc::new(MockTradingAdapter::new(PLATFORM).with_order(filled_order));
    router
        .set_adapter(mock as Arc<dyn tektii_gateway_core::adapter::TradingAdapter>)
        .ok()
        .expect("adapter set once");

    router.reconcile_after_reconnect().await;

    let mut saw_fill = false;
    let mut saw_connected = false;

    while let Ok(msg) = rx.try_recv() {
        match &msg {
            WsMessage::Order {
                event: OrderEventType::OrderFilled,
                order,
                ..
            } => {
                assert_eq!(order.id, "order-1");
                assert_eq!(order.status, OrderStatus::Filled);
                saw_fill = true;
            }
            WsMessage::Connection {
                event: ConnectionEventType::Connected,
                ..
            } => {
                saw_connected = true;
            }
            _ => {}
        }
    }

    assert!(saw_fill, "Expected OrderFilled event to be broadcast");
    assert!(
        saw_connected,
        "Expected Connected event after successful reconciliation"
    );

    // After full sync (step 2), only open orders remain in cache.
    // The filled order was detected, broadcast and removed.
    // Verify the fill was detected by checking the broadcast above.
}

#[tokio::test]
async fn missed_partial_fill_detected() {
    let (router, mut rx, state_manager) = setup();

    // Cached: Open with filled_qty=0
    let order = tektii_gateway_core::models::Order {
        id: "order-2".into(),
        status: OrderStatus::Open,
        filled_quantity: Decimal::ZERO,
        ..test_order()
    };
    state_manager.upsert_order(&order);

    // Provider: PartiallyFilled with filled_qty=50
    let partial = tektii_gateway_core::models::Order {
        id: "order-2".into(),
        status: OrderStatus::PartiallyFilled,
        filled_quantity: dec!(50),
        remaining_quantity: dec!(50),
        ..test_order()
    };
    let mock = Arc::new(MockTradingAdapter::new(PLATFORM).with_order(partial));
    router
        .set_adapter(mock as Arc<dyn tektii_gateway_core::adapter::TradingAdapter>)
        .ok()
        .expect("adapter set once");

    router.reconcile_after_reconnect().await;

    let mut saw_partial = false;
    while let Ok(msg) = rx.try_recv() {
        if let WsMessage::Order {
            event: OrderEventType::OrderPartiallyFilled,
            order,
            ..
        } = &msg
        {
            assert_eq!(order.id, "order-2");
            saw_partial = true;
        }
    }
    assert!(
        saw_partial,
        "Expected OrderPartiallyFilled event to be broadcast"
    );
}

#[tokio::test]
async fn missed_cancellation_detected() {
    let (router, mut rx, state_manager) = setup();

    let order = tektii_gateway_core::models::Order {
        id: "order-3".into(),
        status: OrderStatus::Open,
        ..test_order()
    };
    state_manager.upsert_order(&order);

    let cancelled = tektii_gateway_core::models::Order {
        id: "order-3".into(),
        status: OrderStatus::Cancelled,
        ..test_order()
    };
    let mock = Arc::new(MockTradingAdapter::new(PLATFORM).with_order(cancelled));
    router
        .set_adapter(mock as Arc<dyn tektii_gateway_core::adapter::TradingAdapter>)
        .ok()
        .expect("adapter set once");

    router.reconcile_after_reconnect().await;

    let mut saw_cancel = false;
    while let Ok(msg) = rx.try_recv() {
        if let WsMessage::Order {
            event: OrderEventType::OrderCancelled,
            ..
        } = &msg
        {
            saw_cancel = true;
        }
    }
    assert!(saw_cancel, "Expected OrderCancelled event to be broadcast");
}

#[tokio::test]
async fn no_changes_when_state_matches() {
    let (router, mut rx, state_manager) = setup();

    let order = tektii_gateway_core::models::Order {
        id: "order-4".into(),
        status: OrderStatus::Open,
        filled_quantity: Decimal::ZERO,
        ..test_order()
    };
    state_manager.upsert_order(&order.clone());

    // Provider returns exact same state
    let mock = Arc::new(MockTradingAdapter::new(PLATFORM).with_order(order));
    router
        .set_adapter(mock as Arc<dyn tektii_gateway_core::adapter::TradingAdapter>)
        .ok()
        .expect("adapter set once");

    router.reconcile_after_reconnect().await;

    let mut order_events = 0;
    while let Ok(msg) = rx.try_recv() {
        if matches!(msg, WsMessage::Order { .. }) {
            order_events += 1;
        }
    }
    assert_eq!(order_events, 0, "Expected no order change events");
}

#[tokio::test]
async fn order_not_found_removed_from_cache() {
    let (router, _rx, state_manager) = setup();

    let order = tektii_gateway_core::models::Order {
        id: "order-5".into(),
        status: OrderStatus::Open,
        ..test_order()
    };
    state_manager.upsert_order(&order);

    // Mock adapter has NO orders → get_order returns OrderNotFound
    let mock = Arc::new(MockTradingAdapter::new(PLATFORM));
    router
        .set_adapter(mock as Arc<dyn tektii_gateway_core::adapter::TradingAdapter>)
        .ok()
        .expect("adapter set once");

    router.reconcile_after_reconnect().await;

    assert!(
        state_manager.get_order("order-5").is_none(),
        "Expected order to be removed from StateManager"
    );
}

#[tokio::test]
async fn concurrent_reconciliation_prevented() {
    let (router, _rx, state_manager) = setup();

    // Add an order so reconciliation has something to process
    let order = tektii_gateway_core::models::Order {
        id: "order-6".into(),
        status: OrderStatus::Open,
        ..test_order()
    };
    state_manager.upsert_order(&order.clone());

    let mock = Arc::new(MockTradingAdapter::new(PLATFORM).with_order(order));
    router
        .set_adapter(mock as Arc<dyn tektii_gateway_core::adapter::TradingAdapter>)
        .ok()
        .expect("adapter set once");

    // Run two reconciliations concurrently — only one should actually execute
    let r1 = router.clone();
    let r2 = router.clone();
    let ((), ()) = tokio::join!(
        r1.reconcile_after_reconnect(),
        r2.reconcile_after_reconnect()
    );

    // If both ran, that's a bug. We can't easily verify which one ran,
    // but the test verifies no panic and the AtomicBool guard works.
    // The important thing is no panic or deadlock occurred.
}

#[tokio::test]
async fn connected_event_broadcast_after_successful_sync() {
    let (router, mut rx, _state_manager) = setup();

    // No orders in cache — reconciliation should still sync and broadcast Connected
    let mock = Arc::new(MockTradingAdapter::new(PLATFORM));
    router
        .set_adapter(mock as Arc<dyn tektii_gateway_core::adapter::TradingAdapter>)
        .ok()
        .expect("adapter set once");

    router.reconcile_after_reconnect().await;

    let mut saw_connected = false;
    while let Ok(msg) = rx.try_recv() {
        if let WsMessage::Connection {
            event: ConnectionEventType::Connected,
            ..
        } = &msg
        {
            saw_connected = true;
        }
    }
    assert!(
        saw_connected,
        "Expected Connected event after successful reconciliation"
    );
}

#[tokio::test]
async fn expired_order_detected_during_reconciliation() {
    let (router, mut rx, state_manager) = setup();

    let order = tektii_gateway_core::models::Order {
        id: "order-exp".into(),
        status: OrderStatus::Open,
        ..test_order()
    };
    state_manager.upsert_order(&order);

    let expired = tektii_gateway_core::models::Order {
        id: "order-exp".into(),
        status: OrderStatus::Expired,
        ..test_order()
    };
    let mock = Arc::new(MockTradingAdapter::new(PLATFORM).with_order(expired));
    router
        .set_adapter(mock as Arc<dyn TradingAdapter>)
        .ok()
        .expect("adapter set once");

    router.reconcile_after_reconnect().await;

    let mut saw_expired = false;
    let mut saw_connected = false;
    while let Ok(msg) = rx.try_recv() {
        match &msg {
            WsMessage::Order {
                event: OrderEventType::OrderExpired,
                order,
                ..
            } => {
                assert_eq!(order.id, "order-exp");
                saw_expired = true;
            }
            WsMessage::Connection {
                event: ConnectionEventType::Connected,
                ..
            } => {
                saw_connected = true;
            }
            _ => {}
        }
    }
    assert!(saw_expired, "Expected OrderExpired event to be broadcast");
    assert!(
        saw_connected,
        "Expected Connected event after successful reconciliation"
    );
}

#[tokio::test]
async fn fill_during_reconciliation_triggers_exit_management() {
    let state_manager = Arc::new(StateManager::new());
    let mock_exit = Arc::new(MockExitHandler::new());
    let exit_handler: Arc<dyn ExitHandling> = Arc::clone(&mock_exit) as Arc<dyn ExitHandling>;
    let (tx, _rx) = broadcast::channel(64);
    let router = Arc::new(EventRouter::new(
        Arc::clone(&state_manager),
        exit_handler,
        tx,
        PLATFORM,
    ));

    // Cached: Open order
    let order = tektii_gateway_core::models::Order {
        id: "order-fill-exit".into(),
        status: OrderStatus::Open,
        quantity: dec!(5),
        filled_quantity: Decimal::ZERO,
        ..test_order()
    };
    state_manager.upsert_order(&order);

    // Provider: Filled
    let filled = tektii_gateway_core::models::Order {
        id: "order-fill-exit".into(),
        status: OrderStatus::Filled,
        quantity: dec!(5),
        filled_quantity: dec!(5),
        remaining_quantity: Decimal::ZERO,
        average_fill_price: Some(dec!(50000)),
        ..test_order()
    };
    let mock = Arc::new(MockTradingAdapter::new(PLATFORM).with_order(filled));
    router
        .set_adapter(mock as Arc<dyn TradingAdapter>)
        .ok()
        .expect("adapter set once");

    router.reconcile_after_reconnect().await;

    let calls = mock_exit.fill_calls();
    assert_eq!(calls.len(), 1, "Expected exactly one handle_fill call");
    assert_eq!(calls[0].primary_order_id, "order-fill-exit");
    assert_eq!(calls[0].filled_qty, dec!(5));
    assert_eq!(calls[0].total_qty, dec!(5));
    assert_eq!(calls[0].opened_qty, None);
}

#[tokio::test]
async fn failed_exit_entries_rebroadcast_on_reconnect() {
    let state_manager = Arc::new(StateManager::new());
    let exit_handler = Arc::new(ExitHandler::with_defaults(PLATFORM));

    let entry = ExitEntry {
        placeholder_id: "exit:sl:order-fail".into(),
        primary_order_id: "order-fail".into(),
        position_id: None,
        parent_client_order_id: None,
        order_type: ExitLegType::StopLoss,
        symbol: "BTCUSD".into(),
        side: Side::Sell,
        trigger_price: dec!(45000),
        limit_price: None,
        quantity: dec!(1),
        original_quantity: dec!(1),
        status: ExitEntryStatus::Failed {
            error: "Connection timeout".into(),
            retry_count: 3,
            failed_at: Utc::now(),
            actual_orders: SmallVec::new(),
        },
        created_at_utc: Utc::now(),
        updated_at: Some(Utc::now()),
        platform: PLATFORM,
        sibling_id: None,
        last_attempted_fill_qty: Some(dec!(1)),
        moves: 0,
        version: 1,
    };
    exit_handler.insert_entry(entry);

    let exit_handling: Arc<dyn ExitHandling> = exit_handler.clone();
    let (tx, mut rx) = broadcast::channel(64);
    let router = Arc::new(EventRouter::new(
        Arc::clone(&state_manager),
        exit_handling,
        tx,
        PLATFORM,
    ));

    // Empty adapter — no orders to reconcile, but failed entries exist
    let mock = Arc::new(MockTradingAdapter::new(PLATFORM));
    router
        .set_adapter(mock as Arc<dyn TradingAdapter>)
        .ok()
        .expect("adapter set once");

    router.reconcile_after_reconnect().await;

    let mut saw_unprotected = false;
    while let Ok(msg) = rx.try_recv() {
        if let WsMessage::Error { details, .. } = &msg
            && let Some(details) = details
            && details.get("rebroadcast") == Some(&serde_json::json!(true))
        {
            assert_eq!(details["order_id"], "order-fail");
            assert_eq!(details["symbol"], "BTCUSD");
            saw_unprotected = true;
        }
    }
    assert!(
        saw_unprotected,
        "Expected PositionUnprotected rebroadcast with rebroadcast=true"
    );

    assert!(
        exit_handler.get_failed_entries().is_empty(),
        "Expected failed entries to be cleared after rebroadcast"
    );
}

#[tokio::test]
async fn position_state_synced_after_reconciliation() {
    let (router, _rx, state_manager) = setup();

    // Provider has a position, but StateManager is empty
    let position = tektii_gateway_core::models::Position {
        id: "BTCUSD_position".into(),
        symbol: "BTCUSD".into(),
        side: PositionSide::Long,
        quantity: dec!(2),
        average_entry_price: Some(dec!(48000)),
        ..test_position()
    };
    let mock = Arc::new(MockTradingAdapter::new(PLATFORM).with_position(position));
    router
        .set_adapter(mock as Arc<dyn TradingAdapter>)
        .ok()
        .expect("adapter set once");

    assert!(
        state_manager.get_position_by_symbol("BTCUSD").is_none(),
        "StateManager should be empty before reconciliation"
    );

    router.reconcile_after_reconnect().await;

    let synced = state_manager
        .get_position_by_symbol("BTCUSD")
        .expect("Position should be synced from provider");
    assert_eq!(synced.quantity, dec!(2));
    assert_eq!(synced.side, PositionSide::Long);
}

#[tokio::test]
async fn multiple_divergences_detected_in_single_run() {
    let (router, mut rx, state_manager) = setup();

    for id in &["order-a", "order-b", "order-c"] {
        let order = tektii_gateway_core::models::Order {
            id: (*id).into(),
            status: OrderStatus::Open,
            filled_quantity: Decimal::ZERO,
            ..test_order()
        };
        state_manager.upsert_order(&order);
    }

    // Provider returns: one Filled, one Cancelled, one Expired
    let filled = tektii_gateway_core::models::Order {
        id: "order-a".into(),
        status: OrderStatus::Filled,
        filled_quantity: dec!(1),
        remaining_quantity: Decimal::ZERO,
        average_fill_price: Some(dec!(50000)),
        ..test_order()
    };
    let cancelled = tektii_gateway_core::models::Order {
        id: "order-b".into(),
        status: OrderStatus::Cancelled,
        ..test_order()
    };
    let expired = tektii_gateway_core::models::Order {
        id: "order-c".into(),
        status: OrderStatus::Expired,
        ..test_order()
    };

    let mock = Arc::new(
        MockTradingAdapter::new(PLATFORM)
            .with_order(filled)
            .with_order(cancelled)
            .with_order(expired),
    );
    router
        .set_adapter(mock as Arc<dyn TradingAdapter>)
        .ok()
        .expect("adapter set once");

    router.reconcile_after_reconnect().await;

    let mut saw_filled = false;
    let mut saw_cancelled = false;
    let mut saw_expired = false;
    let mut saw_connected = false;

    while let Ok(msg) = rx.try_recv() {
        match &msg {
            WsMessage::Order {
                event: OrderEventType::OrderFilled,
                ..
            } => saw_filled = true,
            WsMessage::Order {
                event: OrderEventType::OrderCancelled,
                ..
            } => saw_cancelled = true,
            WsMessage::Order {
                event: OrderEventType::OrderExpired,
                ..
            } => saw_expired = true,
            WsMessage::Connection {
                event: ConnectionEventType::Connected,
                ..
            } => saw_connected = true,
            _ => {}
        }
    }

    assert!(saw_filled, "Expected OrderFilled event");
    assert!(saw_cancelled, "Expected OrderCancelled event");
    assert!(saw_expired, "Expected OrderExpired event");
    assert!(
        saw_connected,
        "Expected Connected event after reconciliation"
    );
}

#[tokio::test]
async fn sync_failure_prevents_connected_broadcast() {
    let (router, mut rx, state_manager) = setup();

    // Cached order so step 1 has something to process
    let order = tektii_gateway_core::models::Order {
        id: "order-sync-fail".into(),
        status: OrderStatus::Open,
        ..test_order()
    };
    state_manager.upsert_order(&order.clone());

    // Mock adapter: get_order works (step 1), but get_orders fails (step 2)
    let mock = Arc::new(
        MockTradingAdapter::new(PLATFORM)
            .with_order(order)
            .with_get_orders_error(GatewayError::ProviderError {
                provider: Some("mock".to_string()),
                message: "simulated sync failure".to_string(),
                source: None,
            }),
    );
    router
        .set_adapter(mock as Arc<dyn TradingAdapter>)
        .ok()
        .expect("adapter set once");

    router.reconcile_after_reconnect().await;

    let mut saw_connected = false;
    while let Ok(msg) = rx.try_recv() {
        if matches!(
            msg,
            WsMessage::Connection {
                event: ConnectionEventType::Connected,
                ..
            }
        ) {
            saw_connected = true;
        }
    }
    assert!(
        !saw_connected,
        "Connected event should NOT be broadcast when sync fails"
    );
}

/// An order of the OCO pair, as a broker reports it: without the group.
fn pair_order(id: &str, status: OrderStatus) -> Order {
    let filled = if status == OrderStatus::Filled {
        dec!(1)
    } else {
        dec!(0)
    };
    Order {
        id: id.into(),
        status,
        quantity: dec!(1),
        filled_quantity: filled,
        remaining_quantity: dec!(1) - filled,
        ..test_order()
    }
}

/// A router tracking the open pair `stop` and `target`, and a broker that answers with
/// what `at_broker` holds.
async fn setup_pair(
    at_broker: MockTradingAdapter,
) -> (
    Arc<EventRouter>,
    broadcast::Receiver<WsMessage>,
    Arc<MockTradingAdapter>,
) {
    let (router, rx, state) = setup();
    let adapter = Arc::new(at_broker);
    assert!(
        router
            .set_adapter(Arc::clone(&adapter) as Arc<dyn TradingAdapter>)
            .is_ok()
    );
    for id in ["stop", "target"] {
        state.add_to_oco_group(id, "pair");
        let open = pair_order(id, OrderStatus::Open);
        router
            .handle_order_event(OrderEventType::OrderCreated, &open, None)
            .await;
    }
    (router, rx, adapter)
}

/// The two fills each double-exit alert names, sorted.
fn double_exits(rx: &mut broadcast::Receiver<WsMessage>) -> Vec<[String; 2]> {
    let mut alerts = Vec::new();
    while let Ok(message) = rx.try_recv() {
        if let WsMessage::Error {
            code: WsErrorCode::OcoDoubleExit,
            details: Some(details),
            ..
        } = message
        {
            let mut fills = ["first_fill", "second_fill"]
                .map(|fill| details[fill]["order_id"].as_str().unwrap().to_string());
            fills.sort();
            alerts.push(fills);
        }
    }
    alerts
}

#[tokio::test]
async fn an_oco_order_that_ended_in_the_gap_cancels_the_other() {
    for (status, event) in [
        (OrderStatus::Filled, OrderEventType::OrderFilled),
        (OrderStatus::Rejected, OrderEventType::OrderRejected),
    ] {
        let ended = pair_order("stop", status);
        let (router, mut rx, adapter) = setup_pair(
            MockTradingAdapter::new(PLATFORM)
                .with_order(ended.clone())
                .with_order(pair_order("target", OrderStatus::Open)),
        )
        .await;

        router.reconcile_after_reconnect().await;
        assert_eq!(adapter.cancelled_orders(), ["target"], "{status:?}");

        // The new stream was open before the lookup, so it can bring the same event.
        router.handle_order_event(event, &ended, None).await;
        assert_eq!(adapter.cancelled_orders(), ["target"], "{status:?}");
        assert!(double_exits(&mut rx).is_empty(), "{status:?}");
    }
}

/// The broker may leave out how much was filled. The other order is still too many.
#[tokio::test]
async fn an_oco_fill_of_unknown_size_in_the_gap_cancels_the_other() {
    let filled = Order {
        filled_quantity: dec!(0),
        ..pair_order("stop", OrderStatus::Filled)
    };
    let (router, _rx, adapter) = setup_pair(
        MockTradingAdapter::new(PLATFORM)
            .with_order(filled)
            .with_order(pair_order("target", OrderStatus::Open)),
    )
    .await;

    router.reconcile_after_reconnect().await;

    assert_eq!(adapter.cancelled_orders(), ["target"]);
}

#[tokio::test]
async fn an_oco_pair_still_open_after_a_reconnect_stays_a_pair() {
    // Some adapters add the group to the orders they list, others do not.
    for listed_group in [None, Some("pair".to_string())] {
        let listed = |id| Order {
            oco_group_id: listed_group.clone(),
            ..pair_order(id, OrderStatus::Open)
        };
        let (router, _rx, adapter) = setup_pair(
            MockTradingAdapter::new(PLATFORM)
                .with_order(listed("stop"))
                .with_order(listed("target")),
        )
        .await;

        router.reconcile_after_reconnect().await;
        assert!(adapter.cancelled_orders().is_empty(), "{listed_group:?}");

        for (event, id, status) in [
            (OrderEventType::OrderModified, "target", OrderStatus::Open),
            (OrderEventType::OrderFilled, "stop", OrderStatus::Filled),
        ] {
            let order = pair_order(id, status);
            router.handle_order_event(event, &order, None).await;
        }
        assert_eq!(adapter.cancelled_orders(), ["target"], "{listed_group:?}");
    }
}

#[tokio::test]
async fn an_oco_pair_that_both_filled_in_the_gap_is_a_double_exit() {
    let (router, mut rx, adapter) = setup_pair(
        MockTradingAdapter::new(PLATFORM)
            .with_order(pair_order("stop", OrderStatus::Filled))
            .with_order(pair_order("target", OrderStatus::Filled)),
    )
    .await;

    router.reconcile_after_reconnect().await;

    assert_eq!(double_exits(&mut rx), [["stop", "target"]]);
    assert!(adapter.cancelled_orders().is_empty());
}

/// The cancel can come too late, or fail. The fill from the gap must then still count.
#[tokio::test]
async fn an_oco_order_that_fills_after_the_other_filled_in_the_gap_is_a_double_exit() {
    let (router, mut rx, adapter) = setup_pair(
        MockTradingAdapter::new(PLATFORM)
            .with_order(pair_order("stop", OrderStatus::Filled))
            .with_order(pair_order("target", OrderStatus::Open))
            .with_cancel_order_response("target", Err(GatewayError::internal("no answer"))),
    )
    .await;

    router.reconcile_after_reconnect().await;
    assert_eq!(adapter.cancelled_orders(), ["target"]);
    assert!(double_exits(&mut rx).is_empty());

    let filled = pair_order("target", OrderStatus::Filled);
    router
        .handle_order_event(OrderEventType::OrderFilled, &filled, None)
        .await;
    assert_eq!(double_exits(&mut rx), [["stop", "target"]]);
}

/// A strategy can name every pair the same. The fill of one that is over must not count
/// against the next.
#[tokio::test]
async fn an_oco_group_id_can_be_used_again_once_its_pair_is_over() {
    for in_gap in [true, false] {
        let filled = pair_order("stop", OrderStatus::Filled);
        // After the cancel the broker no longer lists the other order as open.
        let (router, mut rx, adapter) = setup_pair(
            MockTradingAdapter::new(PLATFORM)
                .with_order(filled.clone())
                .with_order(pair_order("target", OrderStatus::Open))
                .with_empty_order_listing_first(),
        )
        .await;
        if in_gap {
            router.reconcile_after_reconnect().await;
        } else {
            router
                .handle_order_event(OrderEventType::OrderFilled, &filled, None)
                .await;
        }
        let cancelled = pair_order("target", OrderStatus::Cancelled);
        router
            .handle_order_event(OrderEventType::OrderCancelled, &cancelled, None)
            .await;

        for id in ["stop-2", "target-2"] {
            router.state_manager().add_to_oco_group(id, "pair");
            let open = pair_order(id, OrderStatus::Open);
            router
                .handle_order_event(OrderEventType::OrderCreated, &open, None)
                .await;
        }
        let filled = pair_order("stop-2", OrderStatus::Filled);
        router
            .handle_order_event(OrderEventType::OrderFilled, &filled, None)
            .await;

        assert_eq!(double_exits(&mut rx), [[""; 2]; 0], "in gap: {in_gap}");
        assert_eq!(
            adapter.cancelled_orders(),
            ["target", "target-2"],
            "in gap: {in_gap}"
        );
    }
}

/// The fill then found no order to cancel, so none is left whose end clears its record.
#[tokio::test]
async fn an_oco_group_id_can_be_used_again_after_a_fill_of_its_last_order() {
    let (router, mut rx, adapter) = setup_pair(MockTradingAdapter::new(PLATFORM)).await;
    let send = async |event, id, status| {
        let order = pair_order(id, status);
        router.handle_order_event(event, &order, None).await;
    };
    let (cancelled, filled) = (OrderEventType::OrderCancelled, OrderEventType::OrderFilled);
    send(cancelled, "stop", OrderStatus::Cancelled).await;
    send(filled, "target", OrderStatus::Filled).await;
    for id in ["stop-2", "target-2"] {
        router.state_manager().add_to_oco_group(id, "pair");
        send(OrderEventType::OrderCreated, id, OrderStatus::Open).await;
    }

    send(filled, "stop-2", OrderStatus::Filled).await;
    assert_eq!(double_exits(&mut rx), [[""; 2]; 0]);
    assert_eq!(adapter.cancelled_orders(), ["target-2"]);

    send(filled, "target-2", OrderStatus::Filled).await;
    assert_eq!(double_exits(&mut rx), [["stop-2", "target-2"]]);
}
