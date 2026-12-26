use frontend::services::websocket::{
    ConnectionDelay, ConnectionDelayFuture, ConnectionTiming, WebSocketService,
};
use frontend::stomp;
use frontend::subscription::{SubscriptionManager, SubscriptionOutcome};
use frontend::types::ChannelEntry;
use futures::{task::{Context, Poll}, Sink};
use gloo_net::websocket::{Message, WebSocketError};
use std::cell::{Cell, RefCell};
use std::pin::Pin;
use std::rc::Rc;
use yew::prelude::Callback;

#[tokio::test]
async fn test_real_connection_loop_retries_with_injected_delay() {
    tokio::task::LocalSet::new()
        .run_until(async {
    let (read_tx, read_rx) = futures::channel::mpsc::unbounded();
    read_tx.unbounded_send(Ok(connected_frame())).unwrap();
    let sent = Rc::new(RefCell::new(Vec::new()));
    let failures = Rc::new(RefCell::new(Vec::new()));
    let successes = Rc::new(RefCell::new(Vec::new()));
    let delays = Rc::new(RefCell::new(Vec::new()));
    let delay = TestDelay {
        delays: delays.clone(),
    };
    let sink = ScriptedSink {
        messages: sent.clone(),
        read_tx,
        subscribe_count: 0,
    };
    let buffer = Rc::new(RefCell::new(vec![
        stomp::create_subscribe_frame("general", None, None),
    ]));
    let (_out_tx, mut out_rx) = futures::channel::mpsc::channel(10);
    let on_message = Callback::from(|_: (String, ChannelEntry)| {});
    let on_system_message = Callback::from(|_: (String, String)| {});
    let on_connected = Callback::from(|_: (String, uuid::Uuid)| {});
    let on_status_change = Callback::from(|_: frontend::services::websocket::ConnectionStatus| {});
    let success_sink = successes.clone();
    let failure_sink = failures.clone();
    let on_subscription = Callback::from(move |channel: String| success_sink.borrow_mut().push(channel));
    let on_failure = Callback::from(move |failure: (String, String)| failure_sink.borrow_mut().push(failure));
    let timing = ConnectionTiming {
        response_timeout_ms: 10_000,
        subscribe_response_timeout_ms: 10_000,
        flush_delay_ms: 0,
        stability_ms: 10_000,
    };

    WebSocketService::connection_loop_with_timing(
        sink,
        read_rx,
        &mut out_rx,
        buffer,
        &on_message,
        &on_system_message,
        &on_connected,
        &on_status_change,
        Rc::new(RefCell::new(SubscriptionManager::default())),
        Rc::new(Cell::new(false)),
        &on_subscription,
        &on_failure,
        timing,
        Rc::new(delay),
    )
    .await;

    assert_eq!(
        sent.borrow()
            .iter()
            .filter(|frame| frame.starts_with("SUBSCRIBE"))
            .count(),
        2
    );
    assert_eq!(successes.borrow().as_slice(), ["general"]);
    assert_eq!(failures.borrow().as_slice(), [("general".to_string(), "failed".to_string())]);
    assert!(delays.borrow().contains(&1_000));
        })
        .await;
}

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

struct TestDelay {
    delays: Rc<RefCell<Vec<u64>>>,
}

impl ConnectionDelay for TestDelay {
    fn delay(&self, milliseconds: u64) -> ConnectionDelayFuture {
        self.delays.borrow_mut().push(milliseconds);
        if milliseconds == 0 {
            return Box::pin(futures::future::ready(()));
        }
        Box::pin(async move {
            let sleep_ms = if milliseconds >= 10_000 {
                100
            } else {
                milliseconds.min(20)
            };
            tokio::time::sleep(std::time::Duration::from_millis(sleep_ms)).await;
        })
    }

    fn spawn(&self, future: ConnectionDelayFuture) {
        drop(tokio::task::spawn_local(future));
    }
}

struct ScriptedSink {
    messages: Rc<RefCell<Vec<String>>>,
    read_tx: futures::channel::mpsc::UnboundedSender<Result<Message, WebSocketError>>,
    subscribe_count: usize,
}

impl Sink<Message> for ScriptedSink {
    type Error = WebSocketError;

    fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(mut self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
        if let Message::Text(text) = item {
            self.messages.borrow_mut().push(text.clone());
            if text.starts_with("SUBSCRIBE") {
                self.subscribe_count += 1;
                let receipt_id = frame_receipt_id(&text);
                if self.subscribe_count == 1 {
                    let error = format!(
                        "ERROR\nmessage:failed\ndestination:/topic/general\nreceipt-id:{receipt_id}\n\n\0"
                    );
                    let receipt = format!("RECEIPT\nreceipt-id:{receipt_id}\n\n\0");
                    self.read_tx.unbounded_send(Ok(Message::Text(error))).unwrap();
                    self.read_tx.unbounded_send(Ok(Message::Text(receipt))).unwrap();
                } else {
                    let metadata = serde_json::to_string(&ChannelEntry::Metadata {
                        last_read_message_id: None,
                    })
                    .unwrap();
                    let frame = format!("MESSAGE\ndestination:/topic/general\n\n{metadata}\0");
                    self.read_tx.unbounded_send(Ok(Message::Text(frame))).unwrap();
                    self.read_tx.close_channel();
                }
            }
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

fn connected_frame() -> Message {
    Message::Text(
        "CONNECTED\nusername:user\nuser_id:00000000-0000-0000-0000-000000000000\n\n\0"
            .to_string(),
    )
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
