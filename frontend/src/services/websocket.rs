use futures::{SinkExt, StreamExt, Sink, Stream, FutureExt};
use gloo_net::websocket::{futures::WebSocket, Message, WebSocketError};
use wasm_bindgen_futures::spawn_local;
use yew::prelude::*;
use crate::types::ChannelEntry;
use std::rc::Rc;
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use gloo_timers::future::TimeoutFuture;
use uuid::Uuid;
use crate::stomp::{self, StompFrame};
use crate::subscription::{
    RetrySchedule, SubscriptionManager, SubscriptionOutcome, SubscriptionRequest,
};
use std::collections::HashSet;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ConnectionStatus {
    Connected,
    Disconnected,
    Reconnecting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionOutcome {
    Stable,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectionTiming {
    pub response_timeout_ms: u64,
    pub subscribe_response_timeout_ms: u64,
    pub flush_delay_ms: u64,
    pub stability_ms: u64,
}

impl Default for ConnectionTiming {
    fn default() -> Self {
        Self {
            response_timeout_ms: 10_000,
            subscribe_response_timeout_ms: 45_000,
            flush_delay_ms: 500,
            stability_ms: 10_000,
        }
    }
}

pub type ConnectionDelayFuture = Pin<Box<dyn Future<Output = ()>>>;

pub trait ConnectionDelay {
    fn delay(&self, milliseconds: u64) -> ConnectionDelayFuture;
    fn spawn(&self, future: ConnectionDelayFuture);
}

struct BrowserConnectionDelay;

impl ConnectionDelay for BrowserConnectionDelay {
    fn delay(&self, milliseconds: u64) -> ConnectionDelayFuture {
        let milliseconds = u32::try_from(milliseconds).unwrap_or(u32::MAX);
        Box::pin(async move {
            TimeoutFuture::new(milliseconds).await;
        })
    }

    fn spawn(&self, future: ConnectionDelayFuture) {
        spawn_local(future);
    }
}

pub fn reconnection_backoff_ms(attempt: u32) -> u32 {
    (2u32.pow(attempt.min(5)) * 1000).min(30_000)
}
const RECONNECT_JITTER_MS: u32 = 500;

pub fn reconnection_delay_ms(attempt: u32, stable: bool, jitter_ms: u32) -> u32 {
    let base = if stable {
        reconnection_backoff_ms(0)
    } else {
        reconnection_backoff_ms(attempt)
    };
    let jitter = if stable {
        jitter_ms % RECONNECT_JITTER_MS
    } else {
        0
    };
    base.saturating_add(jitter).min(30_000)
}

fn reconnect_jitter_ms() -> u32 {
    (Uuid::new_v4().as_u128() % u128::from(RECONNECT_JITTER_MS)) as u32
}


#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendError {
    pub frame: String,
    pub message: String,
}

pub trait StompClient {
    fn try_send(&self, frame: String) -> Result<(), SendError>;
}

pub fn close_send_channel(tx: &mut futures::channel::mpsc::Sender<String>) {
    tx.close_channel();
}

pub fn try_send_to_channel(
    tx: &mut futures::channel::mpsc::Sender<String>,
    frame: String,
) -> Result<(), SendError> {
    match tx.try_send(frame) {
        Ok(()) => Ok(()),
        Err(error) => {
            let message = if error.is_full() {
                "channel full"
            } else {
                "channel closed"
            };
            Err(SendError {
                frame: error.into_inner(),
                message: message.to_string(),
            })
        }
    }
}

pub struct WebSocketService {
    tx: RefCell<futures::channel::mpsc::Sender<String>>,
    stop_tx: futures::channel::mpsc::Sender<()>,
    subscription_manager: Rc<RefCell<SubscriptionManager>>,
    retry_active: Rc<Cell<bool>>,
}

impl StompClient for WebSocketService {
    fn try_send(&self, frame: String) -> Result<(), SendError> {
        let mut tx = self.tx.borrow_mut();
        try_send_to_channel(&mut tx, frame)
    }
}

type MsgCallback = Callback<(String, ChannelEntry)>;
type SysMsgCallback = Callback<(String, String)>;
type ConnectedCallback = Callback<(String, Uuid)>;
type StatusCallback = Callback<ConnectionStatus>;
type SubscriptionCallback = Callback<String>;
type SubscriptionFailureCallback = Callback<(String, String)>;

#[derive(Clone)]
struct SubscriptionHandler {
    manager: Rc<RefCell<SubscriptionManager>>,
    retry_tx: futures::channel::mpsc::Sender<RetrySchedule>,
    retry_active: Rc<Cell<bool>>,
    on_success: SubscriptionCallback,
    on_failure: SubscriptionFailureCallback,
    delay: Rc<dyn ConnectionDelay>,
}

pub fn split_outgoing_frames(frames: Vec<String>) -> (Vec<String>, Vec<String>) {
    frames
        .into_iter()
        .partition(|frame| frame.starts_with("SUBSCRIBE"))
}

impl WebSocketService {
    pub fn connect(
        on_message: MsgCallback,
        on_system_message: SysMsgCallback,
        on_connected: ConnectedCallback,
        on_status_change: StatusCallback,
        on_subscription: SubscriptionCallback,
        on_subscription_failure: SubscriptionFailureCallback,
    ) -> Self {
        let (tx, mut rx) = futures::channel::mpsc::channel::<String>(100);
        let (stop_tx, mut stop_rx) = futures::channel::mpsc::channel::<()>(1);
        let outgoing_buffer = Rc::new(RefCell::new(Vec::<String>::new()));
        let subscription_manager = Rc::new(RefCell::new(SubscriptionManager::default()));
        let retry_active = Rc::new(Cell::new(false));

        let outgoing_buffer_clone = outgoing_buffer.clone();
        let subscription_manager_clone = subscription_manager.clone();
        let retry_active_clone = retry_active.clone();
        spawn_local(async move {
            let window = web_sys::window().unwrap();
            let location = window.location();
            let protocol = if location.protocol().unwrap() == "https:" { "wss:" } else { "ws:" };
            let host = location.host().unwrap();
            let ws_url = format!("{}//{}/ws", protocol, host);
            
            let connection_delay = Rc::new(BrowserConnectionDelay);
            let mut attempts: u32 = 0;
            
            loop {
                // Check if we should stop before trying to connect
                match stop_rx.try_recv() {
                    Ok(_) => break,
                    Err(futures::channel::mpsc::TryRecvError::Closed) => break,
                    Err(futures::channel::mpsc::TryRecvError::Empty) => {}
                }


                retry_active_clone.set(false);
                reset_subscription_manager(&subscription_manager_clone);
                on_status_change.emit(ConnectionStatus::Reconnecting);
                let mut connection_result = ConnectionOutcome::Failed;
                let mut connection_stopped = false;

                if let Ok(ws) = WebSocket::open(&ws_url) {
                    let (write, read) = ws.split();
                    
                    futures::select! {
                        res = Self::connection_loop_with_timing(
                            write, read, &mut rx, outgoing_buffer_clone.clone(),
                            &on_message, &on_system_message, &on_connected, &on_status_change,
                            subscription_manager_clone.clone(), retry_active_clone.clone(), &on_subscription,
                            &on_subscription_failure, ConnectionTiming::default(), connection_delay.clone()
                        ).fuse() => {
                            connection_result = res;
                        },
                        _ = stop_rx.next() => {
                            connection_stopped = true;
                        }
                    }
                }
                
                retry_active_clone.set(false);
                reset_subscription_manager(&subscription_manager_clone);
                if connection_stopped { break; }

                let backoff_ms = if connection_result == ConnectionOutcome::Stable {
                    attempts = 0;
                    on_status_change.emit(ConnectionStatus::Disconnected);
                    reconnection_delay_ms(0, true, reconnect_jitter_ms())
                } else {
                    on_status_change.emit(ConnectionStatus::Disconnected);
                    attempts = attempts.saturating_add(1);
                    reconnection_delay_ms(attempts, false, 0)
                };

                web_sys::console::debug_1(&format!("WebSocket: Reconnection attempt {} failed. Retrying in {}ms...", attempts, backoff_ms).into());

                // Wait backoff or stop
                let mut timer = TimeoutFuture::new(backoff_ms).fuse();
                let mut stopped = false;
                loop {
                    futures::select! {
                        _ = timer => break,
                        _ = stop_rx.next() => {
                            stopped = true;
                            break;
                        }
                            out_msg = rx.next() => {
                                if let Some(text) = out_msg {
                                    if !text.starts_with("SUBSCRIBE") {
                                        outgoing_buffer_clone.borrow_mut().push(text);
                                    }
                                }
                            }
                    }
                }
                if stopped { break; }
            }
        });

        Self {
            tx: RefCell::new(tx),
            stop_tx,
            subscription_manager,
            retry_active,
        }
    }

    pub fn stop(&self) {
        self.retry_active.set(false);
        reset_subscription_manager(&self.subscription_manager);
        let mut tx = self.tx.borrow_mut();
        close_send_channel(&mut tx);
        drop(tx);
        let mut stop_tx = self.stop_tx.clone();
        stop_tx.close_channel();
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn connection_loop<W, R>(
        write: W,
        read: R,
        rx: &mut futures::channel::mpsc::Receiver<String>,
        outgoing_buffer: Rc<RefCell<Vec<String>>>,
        on_message: &MsgCallback,
        on_system_message: &SysMsgCallback,
        on_connected: &ConnectedCallback,
        on_status_change: &StatusCallback,
        subscription_manager: Rc<RefCell<SubscriptionManager>>,
        retry_active: Rc<Cell<bool>>,
        on_subscription: &SubscriptionCallback,
        on_subscription_failure: &SubscriptionFailureCallback,
    ) -> bool where
        W: Sink<Message, Error = WebSocketError> + Unpin,
        R: Stream<Item = Result<Message, WebSocketError>> + Unpin,
    {
        Self::connection_loop_with_timing(
            write,
            read,
            rx,
            outgoing_buffer,
            on_message,
            on_system_message,
            on_connected,
            on_status_change,
            subscription_manager,
            retry_active,
            on_subscription,
            on_subscription_failure,
            ConnectionTiming::default(),
            Rc::new(BrowserConnectionDelay),
        )
        .await
        == ConnectionOutcome::Stable
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn connection_loop_with_timing<W, R>(
        mut write: W,
        read: R,
        rx: &mut futures::channel::mpsc::Receiver<String>,
        outgoing_buffer: Rc<RefCell<Vec<String>>>,
        on_message: &MsgCallback,
        on_system_message: &SysMsgCallback,
        on_connected: &ConnectedCallback,
        on_status_change: &StatusCallback,
        subscription_manager: Rc<RefCell<SubscriptionManager>>,
        retry_active: Rc<Cell<bool>>,
        on_subscription: &SubscriptionCallback,
        on_subscription_failure: &SubscriptionFailureCallback,
        timing: ConnectionTiming,
        delay: Rc<dyn ConnectionDelay>,
    ) -> ConnectionOutcome where
        W: Sink<Message, Error = WebSocketError> + Unpin,
        R: Stream<Item = Result<Message, WebSocketError>> + Unpin,
    {
        let mut read = read.fuse();
        let (retry_tx, mut retry_rx) = futures::channel::mpsc::channel::<RetrySchedule>(100);
        let subscriptions = SubscriptionHandler {
            manager: subscription_manager,
            retry_tx,
            retry_active: retry_active.clone(),
            on_success: on_subscription.clone(),
            on_failure: on_subscription_failure.clone(),
            delay: delay.clone(),
        };
        if write.send(Message::Text(stomp::create_connect_frame())).await.is_err() {
            return ConnectionOutcome::Failed;
        }

        if let Some((username, user_id)) = Self::wait_for_stomp_connected(
            &mut read,
            on_message,
            on_system_message,
            on_connected,
            on_status_change,
            &subscriptions,
            delay.as_ref(),
            timing.response_timeout_ms,
        )
        .await
        {
            retry_active.set(true);
            on_status_change.emit(ConnectionStatus::Connected);
            on_connected.emit((username, user_id));
        } else {
            return ConnectionOutcome::Failed;
        }

        if Self::sync_subscriptions(
            &mut write,
            &mut read,
            rx,
            outgoing_buffer.clone(),
            on_message,
            on_system_message,
            on_connected,
            on_status_change,
            &subscriptions,
            delay.as_ref(),
            timing.subscribe_response_timeout_ms,
        )
        .await
        .is_err()
        {
            return ConnectionOutcome::Failed;
        }

        delay.delay(timing.flush_delay_ms).await;
        if Self::flush_outgoing_buffer(&mut write, outgoing_buffer.clone())
            .await
            .is_err()
        {
            return ConnectionOutcome::Failed;
        }

        let main_loop = Self::main_message_loop(
            write,
            read,
            rx,
            outgoing_buffer,
            on_message,
            on_system_message,
            on_connected,
            on_status_change,
            &subscriptions,
            &mut retry_rx,
        )
        .fuse();
        futures::pin_mut!(main_loop);
        let mut stability = delay.delay(timing.stability_ms).fuse();
        futures::select_biased! {
            _ = main_loop => ConnectionOutcome::Failed,
            _ = stability => {
                main_loop.await;
                ConnectionOutcome::Stable
            },
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn wait_for_stomp_connected<R>(
        read: &mut futures::stream::Fuse<R>,
        on_message: &MsgCallback,
        on_system_message: &SysMsgCallback,
        on_connected: &ConnectedCallback,
        on_status_change: &StatusCallback,
        subscriptions: &SubscriptionHandler,
        delay: &dyn ConnectionDelay,
        response_timeout_ms: u64,
    ) -> Option<(String, Uuid)> where
        R: Stream<Item = Result<Message, WebSocketError>> + Unpin,
    {
        let mut timeout = delay.delay(response_timeout_ms).fuse();
        while let Some(Ok(Message::Text(text))) =
            Self::next_with_timeout(read, &mut timeout).await
        {
            if let Some(frame) = stomp::parse_frame(&text) {
                if let StompFrame::Connected { username, user_id } = frame {
                    return Some((username, user_id));
                }
                handle_incoming_frame(
                    frame,
                    on_message,
                    on_system_message,
                    on_connected,
                    on_status_change,
                    subscriptions,
                );
            }
        }
        None
    }

    async fn next_with_timeout<R>(
        read: &mut futures::stream::Fuse<R>,
        mut timeout: &mut futures::future::Fuse<ConnectionDelayFuture>,
    ) -> Option<Result<Message, WebSocketError>> where
        R: Stream<Item = Result<Message, WebSocketError>> + Unpin,
    {
        let mut next = read.next().fuse();
        futures::select_biased! {
            _ = timeout => None,
            message = next => message,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn sync_subscriptions<W, R>(
        write: &mut W,
        read: &mut futures::stream::Fuse<R>,
        rx: &mut futures::channel::mpsc::Receiver<String>,
        outgoing_buffer: Rc<RefCell<Vec<String>>>,
        on_message: &MsgCallback,
        on_system_message: &SysMsgCallback,
        on_connected: &ConnectedCallback,
        on_status_change: &StatusCallback,
        subscriptions: &SubscriptionHandler,
        delay: &dyn ConnectionDelay,
        response_timeout_ms: u64,
    ) -> Result<(), ()> where
        W: Sink<Message, Error = WebSocketError> + Unpin,
        R: Stream<Item = Result<Message, WebSocketError>> + Unpin,
    {
        let mut pending = HashSet::new();
        let buffered = outgoing_buffer.borrow_mut().drain(..).collect::<Vec<_>>();
        let (mut queued_subscriptions, ordinary) = split_outgoing_frames(buffered);
        outgoing_buffer.borrow_mut().extend(ordinary);
        while let Ok(msg) = rx.try_recv() {
            if msg.starts_with("SUBSCRIBE") {
                queued_subscriptions.push(msg);
            } else {
                outgoing_buffer.borrow_mut().push(msg);
            }
        }
        for msg in queued_subscriptions {
            match Self::send_subscription(write, &subscriptions.manager, msg).await {
                Ok(receipt_id) => {
                    if let Some(rid) = receipt_id {
                        pending.insert(rid);
                    }
                }
                Err(()) => return Err(()),
            }
        }

        if pending.is_empty() {
            return Ok(());
        }
        let mut timeout = delay.delay(response_timeout_ms).fuse();
        while !pending.is_empty() {
            match Self::next_with_timeout(read, &mut timeout).await {
                Some(Ok(Message::Text(text))) => {
                    if let Some(frame) = stomp::parse_frame(&text) {
                        if let StompFrame::Receipt { receipt_id } = &frame {
                            pending.remove(receipt_id);
                        }
                        handle_incoming_frame(
                            frame,
                            on_message,
                            on_system_message,
                            on_connected,
                            on_status_change,
                            subscriptions,
                        );
                    }
                }
                _ => return Err(()),
            }
        }
        Ok(())
    }

    fn restore_outgoing_frames(buffer: &mut Vec<String>, frames: Vec<String>) {
        buffer.retain(|frame| !frame.starts_with("SUBSCRIBE"));
        let mut restored: Vec<String> = frames
            .into_iter()
            .filter(|frame| !frame.starts_with("SUBSCRIBE"))
            .collect();
        restored.append(buffer);
        *buffer = restored;
    }

    pub async fn flush_outgoing_buffer<W>(
        write: &mut W,
        outgoing_buffer: Rc<RefCell<Vec<String>>>
    ) -> Result<(), ()>
    where W: Sink<Message, Error = WebSocketError> + Unpin
    {
        let mut msgs: Vec<String> = {
            let mut buffer = outgoing_buffer.borrow_mut();
            buffer.drain(..).collect()
        };
        for index in 0..msgs.len() {
            if write.send(Message::Text(msgs[index].clone())).await.is_err() {
                let remaining = msgs.split_off(index);
                let mut buffer = outgoing_buffer.borrow_mut();
                Self::restore_outgoing_frames(&mut buffer, remaining);
                return Err(());
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::too_many_arguments)]
    async fn main_message_loop<W, R>(
        mut write: W,
        mut read: futures::stream::Fuse<R>,
        rx: &mut futures::channel::mpsc::Receiver<String>,
        outgoing_buffer: Rc<RefCell<Vec<String>>>,
        on_message: &MsgCallback,
        on_system_message: &SysMsgCallback,
        on_connected: &ConnectedCallback,
        on_status_change: &StatusCallback,
        subscriptions: &SubscriptionHandler,
        retry_rx: &mut futures::channel::mpsc::Receiver<RetrySchedule>,
    ) where 
        W: Sink<Message, Error = WebSocketError> + Unpin,
        R: Stream<Item = Result<Message, WebSocketError>> + Unpin,
    {
        loop {
            futures::select! {
                msg = read.next() => {
                    if let Some(Ok(Message::Text(text))) = msg {
                        handle_incoming_message(
                            text, on_message, on_system_message, on_connected, on_status_change, subscriptions
                        );
                    } else {
                        break;
                    }
                }
                out_msg = rx.next() => {
                    if let Some(text) = out_msg {
                        match Self::send_subscription(&mut write, &subscriptions.manager, text.clone()).await {
                            Ok(_) => {}
                            Err(()) => {
                                let mut buffer = outgoing_buffer.borrow_mut();
                                Self::restore_outgoing_frames(&mut buffer, vec![text]);
                                break;
                            }
                        }
                    }
                }
                retry_msg = retry_rx.next() => {
                    if let Some(schedule) = retry_msg {
                        if !subscriptions.retry_active.get() { continue; }
                        let original_frame = schedule.request.frame.clone();
                        match Self::send_subscription_retry(&mut write, &subscriptions.manager, schedule).await {
                            Ok(_) => {}
                            Err(()) => {
                                let mut buffer = outgoing_buffer.borrow_mut();
                                Self::restore_outgoing_frames(&mut buffer, vec![original_frame]);
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    pub async fn send_subscription<W>(
        write: &mut W,
        manager: &Rc<RefCell<SubscriptionManager>>,
        msg: String,
    ) -> Result<Option<String>, ()>
    where
        W: Sink<Message, Error = WebSocketError> + Unpin,
    {
        let prepared = prepare_subscription(msg);
        let receipt_id = prepared
            .request
            .as_ref()
            .map(|request| request.receipt_id.clone());
        if let Some(request) = prepared.request {
            let (next, accepted) = manager.borrow().start(request);
            *manager.borrow_mut() = next;
            if !accepted {
                return Ok(None);
            }
        }
        write.send(Message::Text(prepared.frame)).await.map_err(|_| ())?;
        Ok(receipt_id)
    }

    pub async fn send_subscription_retry<W>(
        write: &mut W,
        manager: &Rc<RefCell<SubscriptionManager>>,
        schedule: RetrySchedule,
    ) -> Result<bool, ()>
    where
        W: Sink<Message, Error = WebSocketError> + Unpin,
    {
        let (frame, receipt_id) = prepare_subscription_frame(schedule.request.frame.clone());
        let Some(receipt_id) = receipt_id else { return Ok(false); };
        let request = SubscriptionRequest {
            channel: schedule.request.channel.clone(),
            frame: schedule.request.frame.clone(),
            receipt_id,
        };
        let (next, accepted) = manager
            .borrow()
            .begin_retry(&schedule.request.channel, schedule.attempt, request);
        *manager.borrow_mut() = next;
        if !accepted {
            return Ok(false);
        }
        write.send(Message::Text(frame)).await.map_err(|_| ())?;
        Ok(true)
    }
}

pub fn prepare_subscription_frame(msg: String) -> (String, Option<String>) {
    if !msg.starts_with("SUBSCRIBE") { return (msg, None); }
    
    let last_seen_seq = msg.lines()
        .find(|l| l.starts_with("last_seen_seq:"))
        .map(|l| l.strip_prefix("last_seen_seq:").unwrap().trim().to_string());

    if let Some(dest_line) = msg.lines().find(|l| l.starts_with("destination:")) {
        if let Some(dest) = dest_line.strip_prefix("destination:/topic/") {
            let channel = dest.trim().trim_end_matches('\0');
            let receipt_id = Uuid::new_v4().to_string();
            
            let mut new_frame = format!("SUBSCRIBE\nid:0\ndestination:/topic/{}\nreceipt:{}\n", channel, receipt_id);
            if let Some(lss) = last_seen_seq {
                new_frame.push_str(&format!("last_seen_seq:{}\n", lss));
            }
            new_frame.push_str("\n\0");
            return (new_frame, Some(receipt_id));
        }
    }
    (msg, None)
}

struct PreparedSubscription {
    frame: String,
    request: Option<SubscriptionRequest>,
}

fn prepare_subscription(msg: String) -> PreparedSubscription {
    let (frame, receipt_id) = prepare_subscription_frame(msg.clone());
    let request = receipt_id.and_then(|receipt_id| {
        subscription_channel(&msg).map(|channel| SubscriptionRequest {
            channel,
            frame: msg.clone(),
            receipt_id,
        })
    });
    PreparedSubscription { frame, request }
}

fn subscription_channel(msg: &str) -> Option<String> {
    msg.lines()
        .find(|line| line.starts_with("destination:/topic/"))
        .and_then(|line| line.strip_prefix("destination:/topic/"))
        .map(|channel| channel.trim().trim_end_matches('\0').to_string())
}

fn reset_subscription_manager(manager: &Rc<RefCell<SubscriptionManager>>) {
    let cleared = manager.borrow().clear();
    *manager.borrow_mut() = cleared;
}

impl SubscriptionHandler {
    fn metadata(&self, channel: &str) {
        let (next, succeeded) = self.manager.borrow().metadata(channel);
        *self.manager.borrow_mut() = next;
        if let Some(channel) = succeeded {
            self.emit_success(channel);
        }
    }

    fn error(
        &self,
        destination: Option<&str>,
        receipt_id: Option<&str>,
        message: String,
        permanent: bool,
    ) {
        let (next, _) = self
            .manager
            .borrow()
            .error(destination, receipt_id, message, permanent);
        *self.manager.borrow_mut() = next;
    }

    fn receipt(&self, receipt_id: &str) {
        let (next, outcome) = self.manager.borrow().receipt(receipt_id);
        *self.manager.borrow_mut() = next;
        self.handle_outcome(outcome);
    }

    fn emit_success(&self, channel: String) {
        if channel != "system.channels" {
            self.on_success.emit(channel);
        }
    }

    fn handle_outcome(&self, outcome: SubscriptionOutcome) {
        match outcome {
            SubscriptionOutcome::Succeeded(channel) => self.emit_success(channel),
            SubscriptionOutcome::Retry(schedule) => self.schedule_retry(schedule),
            SubscriptionOutcome::Failed { channel, message } => {
                web_sys::console::error_1(
                    &format!("Subscription failed for {channel}: {message}").into(),
                );
                self.on_failure.emit((channel, message));
            }
            SubscriptionOutcome::Ignored => {}
        }
    }

    fn schedule_retry(&self, schedule: RetrySchedule) {
        if !self.retry_active.get() {
            return;
        }
        self.on_failure.emit((
            schedule.request.channel.clone(),
            schedule.message.clone(),
        ));
        let delay = self.delay.clone();
        let retry_delay = delay.clone();
        let mut retry_tx = self.retry_tx.clone();
        let retry_active = self.retry_active.clone();
        delay.spawn(Box::pin(async move {
            retry_delay.delay(u64::from(schedule.delay_ms)).await;
            if retry_active.get() {
                let _ = retry_tx.send(schedule).await;
            }
        }));
    }
}

fn handle_incoming_message(
    text: String,
    on_message: &MsgCallback,
    on_system_message: &SysMsgCallback,
    on_connected: &ConnectedCallback,
    on_status_change: &StatusCallback,
    subscriptions: &SubscriptionHandler,
) {
    if let Some(frame) = stomp::parse_frame(&text) {
        handle_incoming_frame(
            frame, on_message, on_system_message, on_connected, on_status_change, subscriptions
        );
    }
}

fn handle_incoming_frame(
    frame: StompFrame,
    on_message: &MsgCallback,
    on_system_message: &SysMsgCallback,
    on_connected: &ConnectedCallback,
    on_status_change: &StatusCallback,
    subscriptions: &SubscriptionHandler,
) {
    match frame {
        StompFrame::Connected { username, user_id } => {
            on_status_change.emit(ConnectionStatus::Connected);
            on_connected.emit((username, user_id));
        }
        StompFrame::Message { destination, body, seq } => {
            if let Some(channel_name) = destination.strip_prefix("/topic/") {
                if channel_name == "system.channels" {
                    on_system_message.emit((channel_name.to_string(), body));
                } else {
                    match serde_json::from_str::<ChannelEntry>(&body) {
                        Ok(mut entry) => {
                            if let ChannelEntry::Message(ref mut chat_msg) = entry {
                                if seq.is_some() { chat_msg.seq = seq; }
                            }
                            if matches!(&entry, ChannelEntry::Metadata { .. }) {
                                subscriptions.metadata(channel_name);
                            }
                            on_message.emit((channel_name.to_string(), entry));
                        }
                        Err(e) => {
                            web_sys::console::error_1(&format!("Failed to deserialize ChannelEntry: {}. Body: {}", e, body).into());
                        }
                    }
                }
            }
        }
        StompFrame::Receipt { receipt_id } => subscriptions.receipt(&receipt_id),
        StompFrame::Error {
            message,
            destination,
            receipt_id,
            permanent,
        } => {
            subscriptions.error(
                destination.as_deref(),
                receipt_id.as_deref(),
                message.clone(),
                permanent,
            );
            #[cfg(target_arch = "wasm32")]
            web_sys::console::error_1(&format!("STOMP Error: {}", message).into());
        }
    }
}

pub struct TestStompClient {
    pub sent_frames: Rc<RefCell<Vec<String>>>,
}

impl StompClient for TestStompClient {
    fn try_send(&self, frame: String) -> Result<(), SendError> {
        self.sent_frames.borrow_mut().push(frame);
        Ok(())
    }
}
