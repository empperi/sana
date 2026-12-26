use crate::state::AppState;
use crate::stomp::StompCommand;
use bytes::Bytes;
use uuid::Uuid;
use crate::messages::{AttachmentMeta, BroadcastEntry, ChatMessage, ChannelEntry};
use futures::StreamExt;

#[derive(Clone, Debug)]
pub struct ReplayConfig {
    pub stream_name: String,
    pub subject_prefix: String,
    pub enabled: bool,
}

impl Default for ReplayConfig {
    fn default() -> Self {
        Self {
            stream_name: crate::logic::stream::DEFAULT_STREAM_NAME.to_string(),
            subject_prefix: "topic".to_string(),
            enabled: true,
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum WsAction {
    SendToClient(String),
    Subscribe(String, Option<u64>), // channel, last_seen_seq
    PublishToNats(String, String, Option<String>, String), // subject, body, message_id, channel_name
    PublishReadMarker(String, Uuid), // channel_name, message_id
    SendReceipt(String), // receipt-id
    Error(String, Option<String>), // message, receipt-id
    None,
}

#[derive(Debug)]
pub enum WsError {
    ChannelNotFound(String),
    DatabaseError(String),
    NatsError(String),
    SerializationError(String),
    InternalError(String),
}

impl std::fmt::Display for WsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WsError::ChannelNotFound(c) => write!(f, "Channel not found: {}", c),
            WsError::DatabaseError(e) => write!(f, "Database error: {}", e),
            WsError::NatsError(e) => write!(f, "NATS error: {}", e),
            WsError::SerializationError(e) => write!(f, "Serialization error: {}", e),
            WsError::InternalError(e) => write!(f, "Internal error: {}", e),
        }
    }
}

pub struct WsContext {
    pub user_id: Uuid,
    pub username: String,
}

pub fn decide(command: StompCommand, ctx: &WsContext) -> Vec<WsAction> {
    let mut actions = Vec::new();
    match command {
        StompCommand::Connect => {
            let response = format!("CONNECTED\nversion:1.2\nuser_id:{}\nusername:{}\n\n\0", ctx.user_id, ctx.username);
            actions.push(WsAction::SendToClient(response));
        },
        StompCommand::Subscribe { destination, headers, last_seen_seq, .. } => {
            if let Some(channel_name) = destination.strip_prefix("/topic/") {
                actions.push(WsAction::Subscribe(channel_name.to_string(), last_seen_seq));
                if let Some((_, receipt_id)) = headers.iter().find(|(k, _)| k == "receipt") {
                    actions.push(WsAction::SendReceipt(receipt_id.clone()));
                }
            }
        }
        StompCommand::Send { destination, body, headers } => {
            if let Some(channel_name) = destination.strip_prefix("/topic/") {
                let message_type = headers.iter().find(|(k, _)| k == "message-type").map(|(_, v)| v.as_str());

                if message_type == Some("read_marker") {
                    if let Ok(last_read_id) = Uuid::parse_str(&body) {
                        actions.push(WsAction::PublishReadMarker(channel_name.to_string(), last_read_id));
                    }
                } else {
                    let message_id = headers.iter()
                        .find(|(k, _)| k == "message_id")
                        .map(|(_, v)| v.clone());

                    actions.push(WsAction::PublishToNats(
                        format!("topic.{}", crate::nats_util::encode(channel_name)), 
                        body, 
                        message_id,
                        channel_name.to_string()
                    ));
                }
                
                if let Some((_, receipt_id)) = headers.iter().find(|(k, _)| k == "receipt") {
                    actions.push(WsAction::SendReceipt(receipt_id.clone()));
                }
            }
        }
        StompCommand::Unknown => {}
    }
    actions
}

pub async fn handle_subscribe(
    channel_name: String,
    last_seen_seq: Option<u64>,
    user_id: Uuid,
    state: &AppState,
    tx_internal: &tokio::sync::mpsc::Sender<String>,
) -> Result<(), WsError> {
    handle_subscribe_with_replay(
        channel_name,
        last_seen_seq,
        user_id,
        state,
        tx_internal,
        ReplayConfig::default(),
    )
    .await
}

pub async fn handle_subscribe_with_replay(
    channel_name: String,
    last_seen_seq: Option<u64>,
    user_id: Uuid,
    state: &AppState,
    tx_internal: &tokio::sync::mpsc::Sender<String>,
    replay: ReplayConfig,
) -> Result<(), WsError> {
    tracing::info!("Subscribing to channel: {}", channel_name);
    let stream_last_before_subscribe =
        stream_last_sequence(&state.jetstream, &replay.stream_name).await;

    if channel_name == "system.channels" {
        let initial_cursor =
            initial_forwarding_cursor(None, last_seen_seq, stream_last_before_subscribe);
        handle_system_subscribe(state, tx_internal, replay, initial_cursor).await;
        return Ok(());
    }

    // Subscribe before database reads so live messages are buffered while history is loaded.
    let broadcast_tx = get_or_create_broadcast_channel(&channel_name, state);
    let live_rx = broadcast_tx.subscribe();

    let channel_id = state.channel_ids.get(&channel_name).map(|r| *r.value());
    let mut last_read_message_id = None;

    if let Some(cid) = channel_id {
        let mut db_tx = state.db_pool.begin().await.map_err(|e| {
            WsError::DatabaseError(format!("Failed to start last-read transaction: {}", e))
        })?;
        last_read_message_id = crate::db::messages::get_last_message_read(&mut db_tx, cid, user_id)
            .await
            .map_err(|e| {
                WsError::DatabaseError(format!("Failed to load last read message: {}", e))
            })?;
    }

    let mut db_history = Vec::new();
    let mut last_db_seq = 0;
    let mut history_cursor = None;

    if let Some(cid) = channel_id {
        let mut db_tx = state.db_pool.begin().await.map_err(|e| {
            WsError::DatabaseError(format!("Failed to start history transaction: {}", e))
        })?;
        let msgs = crate::db::messages::get_messages(&mut db_tx, cid, 100, None, true)
            .await
            .map_err(|e| {
                WsError::DatabaseError(format!("Failed to load message history: {}", e))
            })?;

        for msg in msgs {
            let seq = msg.seq;
            if let Some(s) = seq {
                last_db_seq = last_db_seq.max(s);
            }
            if should_send(seq, last_seen_seq) {
                if let Some(s) = seq {
                    history_cursor = Some(history_cursor.map_or(s, |current: u64| current.max(s)));
                }
                match msg.msg_type {
                    crate::messages::MessageType::Join => {
                        db_history.push(ChannelEntry::UserJoined {
                            id: msg.id,
                            user_id: msg.user_id,
                            username: msg.user.clone(),
                            timestamp: msg.timestamp,
                        });
                    }
                    crate::messages::MessageType::Chat => {
                        db_history.push(ChannelEntry::Message(msg));
                    }
                }
            }
        }
    }

    let metadata_entry = ChannelEntry::Metadata { last_read_message_id };
    send_entry(&channel_name, metadata_entry, tx_internal).await;

    let mut mem_history = Vec::new();
    for entry in state.message_store.get_entries(&channel_name) {
        let seq = entry_sequence(&entry);
        if seq.is_none_or(|s| s > last_db_seq) && should_send(seq, last_seen_seq) {
            if let Some(s) = seq {
                history_cursor = Some(history_cursor.map_or(s, |current: u64| current.max(s)));
            }
            mem_history.push(entry);
        }
    }

    let combined_history = merge_and_deduplicate(db_history, mem_history);
    send_in_batches(&channel_name, combined_history, tx_internal).await;

    let initial_cursor =
        initial_forwarding_cursor(history_cursor, last_seen_seq, stream_last_before_subscribe);
    spawn_forwarding_task(
        channel_name,
        live_rx,
        tx_internal.clone(),
        state.clone(),
        replay,
        initial_cursor,
    );
    Ok(())
}

pub fn merge_and_deduplicate(db_history: Vec<ChannelEntry>, mem_history: Vec<ChannelEntry>) -> Vec<ChannelEntry> {
    let mut combined = db_history;
    let mut existing_ids: std::collections::HashSet<Uuid> = combined.iter().map(|e| match e {
        ChannelEntry::Message(m) => m.id,
        ChannelEntry::UserJoined { id, .. } => *id,
        _ => Uuid::nil(),
    }).collect();

    for entry in mem_history {
        let id = match &entry {
            ChannelEntry::Message(m) => m.id,
            ChannelEntry::UserJoined { id, .. } => *id,
            _ => Uuid::nil(),
        };
        if id != Uuid::nil() && !existing_ids.contains(&id) {
            existing_ids.insert(id);
            combined.push(entry);
        }
    }
    combined
}

pub async fn send_in_batches(channel_name: &str, history: Vec<ChannelEntry>, tx: &tokio::sync::mpsc::Sender<String>) {
    for chunk in history.chunks(20) {
        let batch_entry = ChannelEntry::Batch(chunk.to_vec());
        send_entry(channel_name, batch_entry, tx).await;
    }
}

async fn handle_system_subscribe(
    state: &AppState,
    tx_internal: &tokio::sync::mpsc::Sender<String>,
    replay: ReplayConfig,
    initial_cursor: u64,
) {
    let _ = send_initial_channels(state, tx_internal).await;
    let tx = get_or_create_broadcast_channel("system.channels", state);
    spawn_forwarding_task(
        "system.channels".to_string(),
        tx.subscribe(),
        tx_internal.clone(),
        state.clone(),
        replay,
        initial_cursor,
    );
}

fn should_send(seq: Option<u64>, last_seen: Option<u64>) -> bool {
    match (seq, last_seen) {
        (Some(s), Some(last)) => s > last,
        _ => true,
    }
}

pub fn initial_forwarding_cursor(
    history_max: Option<u64>,
    last_seen_seq: Option<u64>,
    stream_last: Option<u64>,
) -> u64 {
    history_max.or(last_seen_seq).or(stream_last).unwrap_or(0)
}

fn entry_sequence(entry: &ChannelEntry) -> Option<u64> {
    match entry {
        ChannelEntry::Message(message) => message.seq,
        _ => None,
    }
}

async fn stream_last_sequence(
    jetstream: &async_nats::jetstream::Context,
    stream_name: &str,
) -> Option<u64> {
    let mut stream = jetstream.get_stream(stream_name).await.ok()?;
    let info = stream.info().await.ok()?;
    Some(info.state.last_sequence)
}

async fn send_entry(channel_name: &str, entry: ChannelEntry, tx: &tokio::sync::mpsc::Sender<String>) {
    let Ok(json) = serde_json::to_string(&entry) else { return; };
    let stomp_msg = format_stomp_message(channel_name, &entry, &json);
    let _ = tx.send(stomp_msg).await;
}

fn format_stomp_message(channel_name: &str, entry: &ChannelEntry, json: &str) -> String {
    let seq = match entry {
        ChannelEntry::Message(m) => m.seq,
        _ => None,
    };
    let seq_header = seq.map(|s| format!("seq:{}\n", s)).unwrap_or_default();
    format!("MESSAGE\ndestination:/topic/{}\n{}\n{}\0", channel_name, seq_header, json)
}

pub fn format_stomp_error(message: &str, receipt_id: Option<&str>) -> String {
    let receipt_header = receipt_id.map(|r| format!("receipt-id:{}\n", r)).unwrap_or_default();
    format!("ERROR\n{}message:{}\n\n{}\0", receipt_header, message, message)
}

pub fn format_subscribe_error(message: &str, destination: &str, permanent: bool) -> String {
    let permanent_header = if permanent { "permanent:true\n" } else { "" };
    format!(
        "ERROR\ndestination:{}\n{}message:{}\n\n{}\0",
        destination, permanent_header, message, message
    )
}

#[derive(Debug)]
pub enum ReplayError {
    SocketClosed,
    JetStream(String),
}

fn spawn_forwarding_task(
    channel_name: String,
    mut rx: tokio::sync::broadcast::Receiver<BroadcastEntry>,
    tx_internal: tokio::sync::mpsc::Sender<String>,
    state: AppState,
    replay: ReplayConfig,
    initial_cursor: u64,
) {
    tokio::spawn(async move {
        let mut cursor = initial_cursor;
        loop {
            let event = tokio::select! {
                _ = tx_internal.closed() => return,
                event = rx.recv() => event,
            };
            match event {
                Ok(entry) => {
                    if entry.sequence <= cursor {
                        continue;
                    }
                    let has_gap = cursor
                        .checked_add(1)
                        .is_none_or(|next| entry.sequence > next);
                    if has_gap {
                        if !replay.enabled
                            || !recover_forwarding(
                                &state,
                                &replay,
                                &channel_name,
                                &mut cursor,
                                &tx_internal,
                            )
                            .await
                        {
                            return;
                        }
                        if entry.sequence <= cursor {
                            continue;
                        }
                    }
                    let stomp_msg = format_broadcast_payload(
                        &channel_name,
                        entry.sequence,
                        &entry.payload,
                    );
                    if tx_internal.send(stomp_msg).await.is_err() {
                        return;
                    }
                    cursor = entry.sequence;
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    if !replay.enabled
                        || !recover_forwarding(
                            &state,
                            &replay,
                            &channel_name,
                            &mut cursor,
                            &tx_internal,
                        )
                        .await
                    {
                        return;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    });
}

async fn recover_forwarding(
    state: &AppState,
    replay: &ReplayConfig,
    channel_name: &str,
    cursor: &mut u64,
    tx_internal: &tokio::sync::mpsc::Sender<String>,
) -> bool {
    let mut backoff = std::time::Duration::from_millis(100);
    loop {
        match replay_channel(state, replay, channel_name, cursor, tx_internal).await {
            Ok(()) => return true,
            Err(ReplayError::SocketClosed) => return false,
            Err(ReplayError::JetStream(error)) => {
                tracing::warn!(
                    "Channel {} replay failed: {}. Retrying",
                    channel_name,
                    error
                );
                if channel_name == "system.channels"
                    && !send_initial_channels(state, tx_internal).await
                {
                    return false;
                }
                tokio::select! {
                    _ = tx_internal.closed() => return false,
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = std::cmp::min(
                    backoff * 2,
                    std::time::Duration::from_secs(2),
                );
            }
        }
    }
}

pub async fn replay_channel(
    state: &AppState,
    config: &ReplayConfig,
    channel_name: &str,
    cursor: &mut u64,
    tx_internal: &tokio::sync::mpsc::Sender<String>,
) -> Result<(), ReplayError> {
    let mut stream = state
        .jetstream
        .get_stream(&config.stream_name)
        .await
        .map_err(|error| ReplayError::JetStream(error.to_string()))?;
    let info = stream
        .info()
        .await
        .map_err(|error| ReplayError::JetStream(error.to_string()))?;
    let captured_last = info.state.last_sequence;
    let first_sequence = info.state.first_sequence;
    let Some(start) = (*cursor).checked_add(1) else {
        return Ok(());
    };
    if start > captured_last {
        return Ok(());
    }
    let start = if start < first_sequence {
        tracing::warn!(
            "Replay start for channel {} may have been trimmed; using first available sequence {}",
            channel_name,
            first_sequence
        );
        first_sequence
    } else {
        start
    };
    if start > captured_last {
        return Ok(());
    }

    let mut consumer = stream
        .create_consumer(async_nats::jetstream::consumer::pull::Config {
            deliver_policy: async_nats::jetstream::consumer::DeliverPolicy::ByStartSequence {
                start_sequence: start,
            },
            filter_subject: replay_subject(config, channel_name),
            ..Default::default()
        })
        .await
        .map_err(|error| ReplayError::JetStream(error.to_string()))?;
    let consumer_info = consumer
        .info()
        .await
        .map_err(|error| ReplayError::JetStream(error.to_string()))?;
    let mut remaining = consumer_info.num_pending;
    if remaining == 0 {
        return Ok(());
    }

    let mut messages = consumer
        .messages()
        .await
        .map_err(|error| ReplayError::JetStream(error.to_string()))?;
    while let Some(result) = messages.next().await {
        let message = result.map_err(|error| ReplayError::JetStream(error.to_string()))?;
        let sequence = message
            .info()
            .map_err(|error| ReplayError::JetStream(error.to_string()))?
            .stream_sequence;
        if sequence > *cursor {
            let payload = String::from_utf8_lossy(&message.payload);
            let payload = payload_with_sequence(channel_name, payload.as_ref(), sequence);
            let stomp_msg = format_broadcast_payload(channel_name, sequence, &payload);
            tx_internal
                .send(stomp_msg)
                .await
                .map_err(|_| ReplayError::SocketClosed)?;
            *cursor = sequence;
        }
        message
            .ack()
            .await
            .map_err(|error| ReplayError::JetStream(error.to_string()))?;
        remaining = remaining.saturating_sub(1);
        if sequence >= captured_last || remaining == 0 {
            break;
        }
    }
    Ok(())
}

fn replay_subject(config: &ReplayConfig, channel_name: &str) -> String {
    let encoded_channel = if channel_name == "system.channels" {
        "system.channels".to_string()
    } else {
        crate::nats_util::encode(channel_name)
    };
    format!("{}.{}", config.subject_prefix, encoded_channel)
}

fn payload_with_sequence(channel_name: &str, payload: &str, sequence: u64) -> String {
    if channel_name == "system.channels" {
        return payload.to_string();
    }
    let Ok(mut entry) = serde_json::from_str::<ChannelEntry>(payload) else {
        return payload.to_string();
    };
    if let ChannelEntry::Message(ref mut message) = entry {
        message.seq = Some(sequence);
    }
    serde_json::to_string(&entry).unwrap_or_else(|_| payload.to_string())
}

fn format_broadcast_payload(channel_name: &str, sequence: u64, payload: &str) -> String {
    format!(
        "MESSAGE\ndestination:/topic/{}\nseq:{}\n\n{}\0",
        channel_name, sequence, payload
    )
}

async fn send_initial_channels(
    state: &AppState,
    tx_internal: &tokio::sync::mpsc::Sender<String>,
) -> bool {
    let channels_list: Vec<String> = state.channels.iter().map(|r| r.key().clone()).collect();
    for name in channels_list {
        if name != "system.channels" {
            let stomp_msg = format!("MESSAGE\ndestination:/topic/system.channels\n\n{}\0", name);
            if tx_internal.send(stomp_msg).await.is_err() {
                return false;
            }
        }
    }
    true
}

fn get_or_create_broadcast_channel(
    channel_name: &str,
    state: &AppState,
) -> tokio::sync::broadcast::Sender<BroadcastEntry> {
    state.channels.entry(channel_name.to_string())
        .or_insert_with(|| {
            let (tx, _rx) = tokio::sync::broadcast::channel(crate::state::BROADCAST_CAPACITY);
            tx
        })
        .clone()
}

#[derive(serde::Deserialize)]
struct SendMessagePayload {
    message: String,
    attachment_ids: Option<Vec<Uuid>>,
}

/// Preserves missing/foreign IDs as `None` while surfacing database failures.
pub fn attachment_lookup_result(
    result: Result<Option<AttachmentMeta>, sqlx::Error>,
) -> Result<Option<AttachmentMeta>, WsError> {
    result.map_err(|error| WsError::DatabaseError(error.to_string()))
}

pub async fn process_and_publish_message(
    subject: String, 
    body: String, 
    message_id: Option<String>, 
    user_id: Uuid,
    username: &str, 
    channel_name: &str,
    state: &AppState
) -> Result<(), WsError> {
    let id = message_id.and_then(|sid| Uuid::parse_str(&sid).ok()).unwrap_or_else(Uuid::new_v4);
    
    let channel_id = resolve_channel_id(channel_name, state).await?;

    // Try to parse body as JSON if it contains attachment_ids
    let (message_text, attachments) = if let Ok(payload) = serde_json::from_str::<SendMessagePayload>(&body) {
        let mut metas = Vec::new();
        if let Some(ids) = payload.attachment_ids {
            if !ids.is_empty() {
                let mut tx = state.db_pool.begin().await
                    .map_err(|e| WsError::DatabaseError(e.to_string()))?;
                
                // Fetch metas for these IDs (read-only, ensuring uploader matches sender)
                for att_id in ids {
                    let lookup = crate::db::attachments::get_attachment_by_id_and_uploader(
                        &mut tx,
                        att_id,
                        user_id,
                        id,
                    )
                    .await;
                    if let Some(meta) = attachment_lookup_result(lookup)? {
                        metas.push(meta);
                    }
                }
            }
        }
        (payload.message, metas)
    } else {
        (body, Vec::new())
    };

    let chat_msg = build_chat_message(id, channel_id, user_id, username, message_text, attachments);
    let entry = ChannelEntry::Message(chat_msg);

    let json_body = serde_json::to_string(&entry)
        .map_err(|e| WsError::SerializationError(e.to_string()))?;

    publish_to_nats(subject, json_body, state).await
}

pub async fn resolve_channel_id(channel_name: &str, state: &AppState) -> Result<Uuid, WsError> {
    if let Some(id) = state.channel_ids.get(channel_name).map(|r| *r.value()) {
        return Ok(id);
    }

    // Try to look up in DB
    let mut tx = state.db_pool.begin().await
        .map_err(|e| WsError::DatabaseError(e.to_string()))?;

    match crate::db::channels::get_channel_by_name(&mut tx, channel_name).await {
        Ok(Some(c)) => {
            state.channel_ids.insert(channel_name.to_string(), c.id);
            Ok(c.id)
        },
        Ok(None) => {
            tracing::warn!("Attempted to resolve non-existent channel: {}", channel_name);
            Err(WsError::ChannelNotFound(channel_name.to_string()))
        },
        Err(e) => {
            tracing::error!("Failed to look up channel by name: {}", e);
            Err(WsError::DatabaseError(e.to_string()))
        }
    }
}

pub fn build_chat_message(
    id: Uuid, 
    channel_id: Uuid, 
    user_id: Uuid, 
    username: &str, 
    body: String,
    attachments: Vec<crate::messages::AttachmentMeta>
) -> ChatMessage {
    ChatMessage {
        id,
        channel_id,
        user_id,
        user: username.to_string(),
        timestamp: chrono::Utc::now(),
        message: body,
        seq: None,
        msg_type: crate::messages::MessageType::Chat,
        attachments,
    }
}

async fn publish_to_nats(subject: String, body: String, state: &AppState) -> Result<(), WsError> {
    let payload = Bytes::from(body);
    state.nats_client.publish(subject, payload).await
        .map_err(|e| WsError::NatsError(e.to_string()))
}

pub async fn publish_read_marker(channel_name: &str, user_id: Uuid, message_id: Uuid, state: &AppState) -> Result<(), WsError> {
    let entry = ChannelEntry::ReadMarker { user_id, message_id };
    tracing::debug!("Publishing ReadMarker to NATS for channel {}: user {} read message {}", channel_name, user_id, message_id);
    let json_body = serde_json::to_string(&entry)
        .map_err(|e| WsError::SerializationError(e.to_string()))?;
        
    let subject = format!("topic.{}", crate::nats_util::encode(channel_name));
    publish_to_nats(subject, json_body, state).await
}
