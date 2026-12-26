use frontend::services::websocket::WebSocketService;
use frontend::stomp;
use frontend::subscription::{SubscriptionManager, SubscriptionOutcome};
use futures::{task::{Context, Poll}, Sink};
use gloo_net::websocket::{Message, WebSocketError};
use std::cell::RefCell;
use std::pin::Pin;
use std::rc::Rc;

#[tokio::test]
async fn test_failed_subscribe_retries_on_same_socket() {
    let messages = Rc::new(RefCell::new(Vec::new()));
    let mut sink = MockSink { messages: messages.clone() };
    let manager = Rc::new(RefCell::new(SubscriptionManager::default()));
    let frame = stomp::create_subscribe_frame("general", None, None);

    let first_receipt = WebSocketService::send_subscription(&mut sink, &manager, frame)
        .await
        .unwrap()
        .expect("initial subscribe should have a receipt");
    assert_eq!(messages.borrow().len(), 1);

    apply_error(&manager, "/topic/general");
    let SubscriptionOutcome::Retry(schedule) = apply_receipt(&manager, &first_receipt) else {
        panic!("failed subscribe should schedule a retry");
    };
    assert!(WebSocketService::send_subscription_retry(&mut sink, &manager, schedule)
        .await
        .unwrap());

    let sent = messages.borrow();
    assert_eq!(sent.len(), 2);
    assert!(sent[1].contains("destination:/topic/general"));
    assert_ne!(frame_receipt_id(&sent[0]), frame_receipt_id(&sent[1]));
}

#[tokio::test]
async fn test_duplicate_in_flight_subscribe_is_not_written() {
    let messages = Rc::new(RefCell::new(Vec::new()));
    let mut sink = MockSink { messages: messages.clone() };
    let manager = Rc::new(RefCell::new(SubscriptionManager::default()));
    let frame = stomp::create_subscribe_frame("general", None, None);

    let first_receipt = WebSocketService::send_subscription(&mut sink, &manager, frame.clone())
        .await
        .unwrap()
        .expect("initial subscribe should have a receipt");
    let duplicate_receipt = WebSocketService::send_subscription(&mut sink, &manager, frame)
        .await
        .unwrap();

    assert!(duplicate_receipt.is_none());
    assert_eq!(messages.borrow().len(), 1);
    assert_eq!(
        apply_receipt(&manager, &first_receipt),
        SubscriptionOutcome::Succeeded("general".to_string())
    );
}

fn apply_error(manager: &Rc<RefCell<SubscriptionManager>>, destination: &str) {
    let (next, recorded) = manager
        .borrow()
        .error(Some(destination), None, "failed".to_string(), false);
    assert!(recorded);
    *manager.borrow_mut() = next;
}

fn apply_receipt(
    manager: &Rc<RefCell<SubscriptionManager>>,
    receipt_id: &str,
) -> SubscriptionOutcome {
    let (next, outcome) = manager.borrow().receipt(receipt_id);
    *manager.borrow_mut() = next;
    outcome
}

fn frame_receipt_id(frame: &str) -> String {
    frame
        .lines()
        .find(|line| line.starts_with("receipt:"))
        .expect("subscribe frame should have a receipt")
        .trim_start_matches("receipt:")
        .to_string()
}

struct MockSink {
    messages: Rc<RefCell<Vec<String>>>,
}

impl Sink<Message> for MockSink {
    type Error = WebSocketError;

    fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
        if let Message::Text(text) = item {
            self.messages.borrow_mut().push(text);
        }
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }
}
