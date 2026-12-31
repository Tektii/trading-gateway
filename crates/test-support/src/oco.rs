//! What an adapter does with an OCO pair.

use std::sync::Arc;
use std::time::Duration;

use tektii_gateway_core::adapter::TradingAdapter;
use tektii_gateway_core::events::router::EventRouter;
use tektii_gateway_core::models::{Order, OrderRequest, OrderStatus};
use tektii_gateway_core::websocket::messages::{OrderEventType, WsErrorCode, WsMessage};

use crate::models::{test_order, test_order_request};

/// Submit the two orders of a pair, and fill the first while the broker has yet to answer
/// for the second. Then fill the second.
///
/// The broker must take more than 50 ms to answer the second submit. Returns how many
/// double-exit alerts were sent.
///
/// # Panics
///
/// If a submit fails or does not return the ID given.
pub async fn double_exits_after_a_fill_during_the_submit(
    adapter: Arc<dyn TradingAdapter>,
    router: Arc<EventRouter>,
    [first, second]: [&str; 2],
) -> usize {
    assert!(router.set_adapter(Arc::clone(&adapter)).is_ok());
    let mut messages = router.broadcaster().subscribe();
    let submit = async |id: &str| {
        let request = OrderRequest {
            oco_group_id: Some("pair".to_string()),
            ..test_order_request()
        };
        assert_eq!(adapter.submit_order(&request).await.unwrap().id, id);
    };
    let fill = async |id: &str| {
        let mut order = Order {
            id: id.to_string(),
            status: OrderStatus::Filled,
            ..test_order()
        };
        order.filled_quantity = order.quantity;
        router
            .handle_order_event(OrderEventType::OrderFilled, &order, None)
            .await;
    };

    submit(first).await;
    tokio::join!(submit(second), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        fill(first).await;
    });
    fill(second).await;

    let mut alerts = 0;
    while let Ok(message) = messages.try_recv() {
        if let WsMessage::Error { code, .. } = message {
            assert_eq!(code, WsErrorCode::OcoDoubleExit);
            alerts += 1;
        }
    }
    alerts
}
