use frontend::services::websocket::*;
use std::rc::Rc;
use std::cell::RefCell;
use futures::{sink::Sink, task::{Context, Poll}, Stream, SinkExt};
use gloo_net::websocket::{Message, WebSocketError};
use std::pin::Pin;
use std::collections::VecDeque;
use std::cell::Cell;
use frontend::subscription::SubscriptionManager;
use frontend::types::ChannelEntry;
use uuid::Uuid;
use yew::prelude::Callback;

#[test]
fn test_split_outgoing_frames_separates_subscriptions_from_raw_frames() {
    let subscribe = "SUBSCRIBE\ndestination:/topic/general\n\n\0".to_string();
    let send = "SEND\ndestination:/topic/general\n\nhello\0".to_string();
    let (subscriptions, outgoing) = split_outgoing_frames(vec![subscribe.clone(), send.clone()]);

    assert_eq!(subscriptions, vec![subscribe]);
    assert_eq!(outgoing, vec![send]);
}

struct MockSink {
    pub messages: Rc<RefCell<Vec<String>>>,
    pub fail_on: Option<usize>,
}

impl Sink<Message> for MockSink {
    type Error = WebSocketError;

    fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
        let message_count = self.messages.borrow().len() + 1;
        if self.fail_on == Some(message_count) {
            return Err(WebSocketError::ConnectionError);
        }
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

#[tokio::test]
async fn test_flush_outgoing_buffer() {
    let messages = Rc::new(RefCell::new(Vec::new()));
    let mut sink = MockSink {
        messages: messages.clone(),
        fail_on: None,
    };
    let buffer = Rc::new(RefCell::new(vec!["msg1".to_string(), "msg2".to_string()]));
    
    WebSocketService::flush_outgoing_buffer(&mut sink, buffer.clone()).await.unwrap();
    
    assert_eq!(messages.borrow().len(), 2);
    assert_eq!(messages.borrow()[0], "msg1");
    assert_eq!(messages.borrow()[1], "msg2");
    assert!(buffer.borrow().is_empty());
}

#[test]
fn test_prepare_subscription_frame_basic() {
    let input = "SUBSCRIBE\ndestination:/topic/general\n\0".to_string();
    let (output, receipt_id) = prepare_subscription_frame(input);
    
    assert!(receipt_id.is_some());
    assert!(output.contains("SUBSCRIBE"));
    assert!(output.contains("destination:/topic/general"));
    assert!(output.contains("receipt:"));
}

#[test]
fn test_prepare_subscription_frame_with_seq() {
    let input = "SUBSCRIBE\ndestination:/topic/general\nlast_seen_seq:123\n\0".to_string();
    let (output, _receipt_id) = prepare_subscription_frame(input);
    
    assert!(output.contains("last_seen_seq:123"));
}

#[tokio::test]
async fn test_missing_connected_response_times_out() {
    let outcome = run_connection_loop(
        MockRead::pending(),
        MockSink {
            messages: Rc::new(RefCell::new(Vec::new())),
            fail_on: None,
        },
        Rc::new(RefCell::new(Vec::new())),
        test_timing(10),
    )
    .await;

    assert_eq!(outcome, ConnectionOutcome::Failed);
}

#[tokio::test]
async fn test_missing_subscription_receipt_times_out() {
    let buffer = Rc::new(RefCell::new(vec![
        "SUBSCRIBE\ndestination:/topic/general\n\n\0".to_string(),
    ]));
    let outcome = run_connection_loop(
        MockRead::new(vec![connected_frame()], true),
        MockSink {
            messages: Rc::new(RefCell::new(Vec::new())),
            fail_on: None,
        },
        buffer,
        test_timing(10),
    )
    .await;

    assert_eq!(outcome, ConnectionOutcome::Failed);
}

#[tokio::test]
async fn test_flush_write_failure_is_not_a_stable_connection() {
    let buffer = Rc::new(RefCell::new(vec!["SEND\ndestination:/topic/general\n\nhello\0".to_string()]));
    let outcome = run_connection_loop(
        MockRead::new(vec![connected_frame()], true),
        MockSink {
            messages: Rc::new(RefCell::new(Vec::new())),
            fail_on: Some(2),
        },
        buffer,
        test_timing(10),
    )
    .await;

    assert_eq!(outcome, ConnectionOutcome::Failed);
}

#[tokio::test]
async fn test_immediate_close_before_stability_interval_fails() {
    let outcome = run_connection_loop(
        MockRead::new(vec![connected_frame()], false),
        MockSink {
            messages: Rc::new(RefCell::new(Vec::new())),
            fail_on: None,
        },
        Rc::new(RefCell::new(Vec::new())),
        test_timing(10),
    )
    .await;

    assert_eq!(outcome, ConnectionOutcome::Failed);
}

#[tokio::test]
async fn test_connection_stays_alive_after_stability_interval_until_stream_closes() {
    let (mut read_tx, read_rx) =
        futures::channel::mpsc::unbounded::<Result<Message, WebSocketError>>();
    read_tx.unbounded_send(Ok(connected_frame())).unwrap();
    let received = Rc::new(RefCell::new(Vec::new()));
    let finished = Rc::new(Cell::new(false));
    let loop_finished = finished.clone();
    let controller_finished = finished.clone();
    let received_for_loop = received.clone();

    let loop_future = async move {
        let outcome = run_closable_connection_loop(
            read_rx,
            MockSink {
                messages: Rc::new(RefCell::new(Vec::new())),
                fail_on: None,
            },
            Rc::new(RefCell::new(Vec::new())),
            test_timing(10),
            received_for_loop,
        )
        .await;
        loop_finished.set(true);
        outcome
    };
    let controller = async {
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        assert!(
            !controller_finished.get(),
            "connection returned before the stream closed"
        );
        read_tx.unbounded_send(Ok(metadata_frame())).unwrap();
        assert!(wait_for_message(&received).await);
        let _ = read_tx.close().await;
    };

    let (outcome, _) = futures::join!(loop_future, controller);
    assert_eq!(outcome, ConnectionOutcome::Stable);
    assert!(finished.get());
}

#[test]
fn test_reconnection_backoff_increases_and_caps() {
    assert_eq!(reconnection_backoff_ms(1), 2_000);
    assert_eq!(reconnection_backoff_ms(2), 4_000);
    assert_eq!(reconnection_backoff_ms(3), 8_000);
    assert_eq!(reconnection_backoff_ms(4), 16_000);
    assert_eq!(reconnection_backoff_ms(5), 30_000);
}

#[test]
fn test_reconnect_delay_has_stable_jitter_and_caps_at_thirty_seconds() {
    assert_eq!(reconnection_delay_ms(0, true, 250), 1_250);
    assert_eq!(reconnection_delay_ms(0, true, 999), 1_499);
    assert_eq!(reconnection_delay_ms(5, false, 0), 30_000);
    assert_eq!(reconnection_delay_ms(u32::MAX, false, 0), 30_000);
}

#[tokio::test]
async fn test_flush_outgoing_buffer_restores_failed_and_unsent_frames() {
    let messages = Rc::new(RefCell::new(Vec::new()));
    let buffer = Rc::new(RefCell::new(vec![
        "msg1".to_string(),
        "msg2".to_string(),
        "msg3".to_string(),
    ]));
    let mut sink = MockSink {
        messages: messages.clone(),
        fail_on: Some(2),
    };

    let result = WebSocketService::flush_outgoing_buffer(&mut sink, buffer.clone()).await;

    assert!(result.is_err());
    assert_eq!(messages.borrow().as_slice(), ["msg1"]);
    assert_eq!(buffer.borrow().as_slice(), ["msg2", "msg3"]);
}

#[tokio::test]
async fn test_failed_flush_appends_newer_frame_after_unsent_frames() {
    let messages = Rc::new(RefCell::new(Vec::new()));
    let buffer = Rc::new(RefCell::new(vec![
        "msg1".to_string(),
        "msg2".to_string(),
        "msg3".to_string(),
    ]));
    let mut sink = NewerFrameSink {
        messages: messages.clone(),
        buffer: buffer.clone(),
        fail_on: 2,
        newer_frame: "msg4".to_string(),
    };

    let result = WebSocketService::flush_outgoing_buffer(&mut sink, buffer.clone()).await;

    assert!(result.is_err());
    assert_eq!(messages.borrow().as_slice(), ["msg1"]);
    assert_eq!(buffer.borrow().as_slice(), ["msg2", "msg3", "msg4"]);
}

#[tokio::test]
async fn test_failed_flush_does_not_restore_subscribe_frames() {
    let messages = Rc::new(RefCell::new(Vec::new()));
    let buffer = Rc::new(RefCell::new(vec![
        "SUBSCRIBE\ndestination:/topic/general\n\n\0".to_string(),
        "msg2".to_string(),
    ]));
    let mut sink = MockSink {
        messages: messages.clone(),
        fail_on: Some(1),
    };

    let result = WebSocketService::flush_outgoing_buffer(&mut sink, buffer.clone()).await;

    assert!(result.is_err());
    assert_eq!(buffer.borrow().as_slice(), ["msg2"]);
}

#[test]
fn test_closed_send_channel_rejects_send_immediately() {
    let (mut tx, _rx) = futures::channel::mpsc::channel(1);
    close_send_channel(&mut tx);

    let error = try_send_to_channel(&mut tx, "after stop".to_string()).unwrap_err();

    assert_eq!(error.message, "channel closed");
    assert_eq!(error.frame, "after stop");
}

#[test]
fn test_try_send_to_channel_preserves_full_and_closed_frames() {
    let (tx, rx) = futures::channel::mpsc::channel(0);
    let mut tx = tx;
    tx.try_send("first".to_string()).unwrap();

    let full = try_send_to_channel(&mut tx, "second".to_string()).unwrap_err();
    assert_eq!(full.frame, "second");

    drop(rx);
    let closed = try_send_to_channel(&mut tx, "third".to_string()).unwrap_err();
    assert_eq!(closed.frame, "third");
}

#[tokio::test]
async fn test_connected_and_subscribe_timeouts_are_independent() {
    let delays = Rc::new(RefCell::new(Vec::new()));
    let buffer = Rc::new(RefCell::new(vec![
        "SUBSCRIBE\ndestination:/topic/general\n\n\0".to_string(),
    ]));
    let timing = ConnectionTiming {
        response_timeout_ms: 10_000,
        subscribe_response_timeout_ms: 45_000,
        flush_delay_ms: 0,
        stability_ms: 0,
    };

    let outcome = run_connection_loop_with_delay(
        MockRead::new(vec![connected_frame()], true),
        MockSink {
            messages: Rc::new(RefCell::new(Vec::new())),
            fail_on: None,
        },
        buffer,
        timing,
        Rc::new(RecordingDelay {
            delays: delays.clone(),
        }),
    )
    .await;

    assert_eq!(outcome, ConnectionOutcome::Failed);
    assert_eq!(delays.borrow().as_slice(), &[10_000, 45_000]);
}

struct NewerFrameSink {
    messages: Rc<RefCell<Vec<String>>>,
    buffer: Rc<RefCell<Vec<String>>>,
    fail_on: usize,
    newer_frame: String,
}

impl Sink<Message> for NewerFrameSink {
    type Error = WebSocketError;

    fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
        let message_count = self.messages.borrow().len() + 1;
        if self.fail_on == message_count {
            self.buffer.borrow_mut().push(self.newer_frame.clone());
            return Err(WebSocketError::ConnectionError);
        }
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

struct TestDelay;

impl ConnectionDelay for TestDelay {
    fn delay(&self, milliseconds: u64) -> ConnectionDelayFuture {
        if milliseconds == 0 {
            return Box::pin(futures::future::ready(()));
        }
        Box::pin(async move {
            tokio::time::sleep(std::time::Duration::from_millis(milliseconds)).await;
        })
    }

    fn spawn(&self, future: ConnectionDelayFuture) {
        drop(tokio::task::spawn_local(future));
    }
}

struct RecordingDelay {
    delays: Rc<RefCell<Vec<u64>>>,
}

impl ConnectionDelay for RecordingDelay {
    fn delay(&self, milliseconds: u64) -> ConnectionDelayFuture {
        self.delays.borrow_mut().push(milliseconds);
        if milliseconds == 0 {
            return Box::pin(futures::future::ready(()));
        }
        Box::pin(async move {
            tokio::task::yield_now().await;
        })
    }

    fn spawn(&self, future: ConnectionDelayFuture) {
        drop(tokio::task::spawn_local(future));
    }
}

struct MockRead {
    messages: VecDeque<Result<Message, WebSocketError>>,
    pending: bool,
}

impl MockRead {
    fn new(messages: Vec<Message>, pending: bool) -> Self {
        Self {
            messages: messages.into_iter().map(Ok).collect(),
            pending,
        }
    }

    fn pending() -> Self {
        Self {
            messages: VecDeque::new(),
            pending: true,
        }
    }
}

impl Stream for MockRead {
    type Item = Result<Message, WebSocketError>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        if let Some(message) = self.messages.pop_front() {
            Poll::Ready(Some(message))
        } else if self.pending {
            Poll::Pending
        } else {
            Poll::Ready(None)
        }
    }
}

fn connected_frame() -> Message {
    Message::Text(
        "CONNECTED\nusername:user\nuser_id:00000000-0000-0000-0000-000000000000\n\n\0"
            .to_string(),
    )
}

fn test_timing(stability_ms: u64) -> ConnectionTiming {
    ConnectionTiming {
        response_timeout_ms: 1,
        subscribe_response_timeout_ms: 1,
        flush_delay_ms: 0,
        stability_ms,
    }
}

async fn run_connection_loop(
    read: MockRead,
    sink: MockSink,
    buffer: Rc<RefCell<Vec<String>>>,
    timing: ConnectionTiming,
) -> ConnectionOutcome {
    run_connection_loop_with_delay(read, sink, buffer, timing, Rc::new(TestDelay)).await
}

async fn run_connection_loop_with_delay(
    read: MockRead,
    sink: MockSink,
    buffer: Rc<RefCell<Vec<String>>>,
    timing: ConnectionTiming,
    delay: Rc<dyn ConnectionDelay>,
) -> ConnectionOutcome {
    let (_tx, mut rx) = futures::channel::mpsc::channel(10);
    let on_message = Callback::from(|_: (String, ChannelEntry)| {});
    let on_system_message = Callback::from(|_: (String, String)| {});
    let on_connected = Callback::from(|_: (String, Uuid)| {});
    let on_status_change = Callback::from(|_: ConnectionStatus| {});
    let on_subscription = Callback::from(|_: String| {});
    let on_subscription_failure = Callback::from(|_: (String, String)| {});

    WebSocketService::connection_loop_with_timing(
        sink,
        read,
        &mut rx,
        buffer,
        &on_message,
        &on_system_message,
        &on_connected,
        &on_status_change,
        Rc::new(RefCell::new(SubscriptionManager::default())),
        Rc::new(Cell::new(false)),
        &on_subscription,
        &on_subscription_failure,
        timing,
        delay,
    )
    .await
}
async fn run_closable_connection_loop(
    read: futures::channel::mpsc::UnboundedReceiver<Result<Message, WebSocketError>>,
    sink: MockSink,
    buffer: Rc<RefCell<Vec<String>>>,
    timing: ConnectionTiming,
    received: Rc<RefCell<Vec<ChannelEntry>>>,
) -> ConnectionOutcome {
    let (_tx, mut rx) = futures::channel::mpsc::channel(10);
    let on_message = Callback::from(move |(_, entry): (String, ChannelEntry)| {
        received.borrow_mut().push(entry);
    });
    let on_system_message = Callback::from(|_: (String, String)| {});
    let on_connected = Callback::from(|_: (String, Uuid)| {});
    let on_status_change = Callback::from(|_: ConnectionStatus| {});
    let on_subscription = Callback::from(|_: String| {});
    let on_subscription_failure = Callback::from(|_: (String, String)| {});

    WebSocketService::connection_loop_with_timing(
        sink,
        read,
        &mut rx,
        buffer,
        &on_message,
        &on_system_message,
        &on_connected,
        &on_status_change,
        Rc::new(RefCell::new(SubscriptionManager::default())),
        Rc::new(Cell::new(false)),
        &on_subscription,
        &on_subscription_failure,
        timing,
        Rc::new(TestDelay),
    )
    .await
}

fn metadata_frame() -> Message {
    let body = "{\"type\":\"metadata\",\"data\":{\"last_read_message_id\":null}}";
    Message::Text(format!("MESSAGE\ndestination:/topic/general\n\n{body}\0"))
}

async fn wait_for_message(received: &Rc<RefCell<Vec<ChannelEntry>>>) -> bool {
    for _ in 0..20 {
        if !received.borrow().is_empty() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    false
}
