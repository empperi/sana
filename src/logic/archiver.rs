use futures::StreamExt;
use async_nats::jetstream::AckKind;
use async_nats::jetstream::consumer::DeliverPolicy;
use crate::state::AppState;
use crate::messages::ChatMessage;
use uuid::Uuid;
use std::future::Future;
use std::time::Duration;

pub const RECONNECT_DELAY: Duration = Duration::from_secs(2);
pub const READ_MARKER_RETRY_DELAYS: [Duration; 4] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
];
pub const READ_MARKER_MAX_DELIVERIES: i64 = 5;

/// A message-processing failure and its acknowledgement classification.
#[derive(Debug, PartialEq, Eq)]
pub enum ArchiverError {
    Permanent(String),
    Transient(String),
    MessageNotFound,
}

impl std::fmt::Display for ArchiverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Permanent(message) | Self::Transient(message) => f.write_str(message),
        Self::MessageNotFound => f.write_str("message does not exist yet"),
        }
    }
}

/// The acknowledgement action for a processed message.
#[derive(Debug, PartialEq, Eq)]
pub enum AckDecision {
    Ack,
    Redeliver,
    Nak,
}

/// Returns whether a successful or permanently failed message should be acknowledged.
pub fn ack_decision(result: &Result<(), ArchiverError>) -> AckDecision {
    match result {
        Ok(()) | Err(ArchiverError::Permanent(_)) => AckDecision::Ack,
        Err(ArchiverError::MessageNotFound) => AckDecision::Nak,
        Err(ArchiverError::Transient(_)) => AckDecision::Redeliver,
    }
}

/// Processes stream items until an error item is returned to the caller.
pub async fn process_stream<S, M, E, H, Fut>(
    messages: S,
    mut handler: H,
) -> Result<(), E>
where
    S: futures::Stream<Item = Result<M, E>> + Unpin,
    H: FnMut(M) -> Fut,
    Fut: Future<Output = ()>,
{
    let mut messages = messages;
    while let Some(item) = messages.next().await {
        match item {
            Ok(message) => handler(message).await,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Runs a handler and acknowledges the message only when the result permits it.
pub async fn run_with_ack<F, Fut, A, Afut>(
    handler: F,
    ack: A,
) -> Result<(), ArchiverError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), ArchiverError>>,
    A: FnOnce(AckDecision) -> Afut,
    Afut: Future<Output = ()>,
{
    let result = handler().await;
    let decision = ack_decision(&result);
    ack(decision).await;
    result
}

fn classify_sql(context: &str, error: sqlx::Error) -> ArchiverError {
    let sqlstate = error
        .as_database_error()
        .and_then(|database_error| database_error.code())
        .map(|code| code.to_string());
    let permanent = matches!(&error, sqlx::Error::RowNotFound)
        || sqlstate.as_deref().is_some_and(|code| {
            code.starts_with("22") || code.starts_with("23")
        });
    let message = match sqlstate {
        Some(code) => format!("{} (SQLSTATE {}): {}", context, code, error),
        None => format!("{}: {}", context, error),
    };
    if permanent {
        ArchiverError::Permanent(message)
    } else {
        ArchiverError::Transient(message)
    }
}

pub async fn process_payload(
    channel_name: &str,
    payload: &str,
    sequence: u64,
    state: &AppState,
) -> Result<(), ArchiverError> {
    if channel_name == "system.channels" {
        handle_system_channel_message(payload, state).await
    } else {
        handle_chat_entry_message(channel_name, payload, sequence, state).await
    }
}

/// Starts the PostgreSQL archiver background task.
/// This task subscribes to the NATS JetStream "SANA" stream using a durable consumer
/// and saves every incoming chat message to the database.
pub async fn start(state: AppState, config: &crate::config::Config) {
    start_with_durable(state, "postgres-archiver".to_string(), config).await;
}

pub async fn start_with_durable(
    state: AppState,
    durable_name: String,
    config: &crate::config::Config,
) {
    start_with_durable_and_stream(
        state,
        durable_name,
        crate::logic::stream::DEFAULT_STREAM_NAME.to_string(),
        "topic".to_string(),
        config,
    )
    .await;
}

/// The delivery policy and whether retention may have removed unarchived history.
#[derive(Debug, PartialEq, Eq)]
pub struct DeliverPolicyDecision {
    pub policy: DeliverPolicy,
    pub may_have_trimmed_unarchived_messages: bool,
}

/// Chooses the archiver delivery policy using checked database sequence arithmetic.
pub fn choose_deliver_policy(
    first_stream_seq: u64,
    last_db_seq: Option<u64>,
) -> anyhow::Result<DeliverPolicyDecision> {
    let next_db_seq = match last_db_seq {
        Some(db_seq) => db_seq
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("database sequence overflow"))?,
        None => 1,
    };
    let may_have_trimmed = first_stream_seq > next_db_seq;
    let policy = match last_db_seq {
        Some(_) if next_db_seq >= first_stream_seq => DeliverPolicy::ByStartSequence {
            start_sequence: next_db_seq,
        },
        _ => DeliverPolicy::All,
    };
    Ok(DeliverPolicyDecision {
        policy,
        may_have_trimmed_unarchived_messages: may_have_trimmed,
    })
}

async fn initialize_deliver_policy(
    state: &AppState,
    stream_name: &str,
    subject_prefix: &str,
    config: &crate::config::Config,
) -> anyhow::Result<async_nats::jetstream::consumer::DeliverPolicy> {
    crate::logic::stream::ensure_stream_with_subjects(
        &state.jetstream,
        &state.db_pool,
        stream_name,
        vec![format!("{subject_prefix}.>")],
        config,
    )
    .await?;

    let mut stream = state.jetstream.get_stream(stream_name).await?;
    let info = stream.info().await?;
    let first_stream_seq = info.state.first_sequence;
    let mut tx = state.db_pool.begin().await?;
    let last_db_seq = crate::db::messages::get_max_seq(&mut tx).await?;
    tx.commit().await?;

    let decision = choose_deliver_policy(first_stream_seq, last_db_seq)?;
    if decision.may_have_trimmed_unarchived_messages {
        tracing::warn!(
            "Archiver: stream first sequence {first_stream_seq} is past database max + 1; \
             unarchived messages may have been removed by retention limits; \
             sequence gaps can also be read markers"
        );
    }
    Ok(decision.policy)
}

pub async fn start_with_durable_and_stream(
    state: AppState,
    durable_name: String,
    stream_name: String,
    subject_prefix: String,
    config: &crate::config::Config,
) {
    let jetstream = state.jetstream.clone();
    let config = config.clone();

    tokio::spawn(async move {
        let deliver_policy = loop {
            match initialize_deliver_policy(&state, &stream_name, &subject_prefix, &config).await {
                Ok(policy) => break policy,
                Err(error) => {
                    tracing::error!(
                        "Archiver: Stream initialization failed: {error}. Retrying in {:?}",
                        RECONNECT_DELAY
                    );
                    tokio::time::sleep(RECONNECT_DELAY).await;
                }
            }
        };
        tracing::info!("Archiver: Starting with durable '{}' and deliver policy: {:?}", durable_name, deliver_policy);
        tracing::info!("Archiver: Background task started");
        loop {
            let stream = match jetstream.get_stream(&stream_name).await {
                Ok(stream) => stream,
                Err(e) => {
                    tracing::error!(
                        "Archiver: Failed to get stream '{}': {}. Attempting recovery",
                        stream_name,
                        e
                    );
                    if let Err(recovery_error) = crate::logic::stream::ensure_stream_with_subjects(
                        &jetstream,
                        &state.db_pool,
                        &stream_name,
                        vec![format!("{subject_prefix}.>")],
                        &config,
                    )
                    .await
                    {
                        tracing::error!("Archiver: Stream recovery failed: {recovery_error}");
                    }
                    tokio::time::sleep(RECONNECT_DELAY).await;
                    continue;
                }
            };

            let consumer = match stream.get_or_create_consumer(
                &durable_name,
                async_nats::jetstream::consumer::pull::Config {
                    durable_name: Some(durable_name.clone()),
                    deliver_policy,
                    ..Default::default()
                },
            )
            .await
            {
                Ok(consumer) => consumer,
                Err(e) => {
                    tracing::error!("Archiver: Failed to create/get consumer: {}. Retrying", e);
                    tokio::time::sleep(RECONNECT_DELAY).await;
                    continue;
                }
            };

            let messages = match consumer.messages().await {
                Ok(messages) => messages,
                Err(e) => {
                    tracing::error!(
                        "Archiver: Failed to get message stream from consumer: {}. Retrying",
                        e
                    );
                    tokio::time::sleep(RECONNECT_DELAY).await;
                    continue;
                }
            };

            match process_stream(messages, |message| {
                handle_message(message, &state, &subject_prefix)
            })
            .await
            {
                Ok(()) => tracing::warn!("Archiver: Message stream ended; reconnecting"),
                Err(e) => tracing::error!("Archiver: Message stream failed: {}. Reconnecting", e),
            }
            tokio::time::sleep(RECONNECT_DELAY).await;
        }
    });
}

async fn handle_message(
    message: async_nats::jetstream::message::Message,
    state: &AppState,
    subject_prefix: &str,
) {
    let subject = message.subject.to_string();
    tracing::debug!("Archiver: Received message on subject: {}", subject);
    let prefix = format!("{subject_prefix}.");
    let Some(encoded_channel_name) = subject.strip_prefix(&prefix) else {
        tracing::warn!("Archiver: Received message with invalid subject: {}", subject);
        let _ = message.ack().await;
        return; 
    };

    let channel_name = match crate::nats_util::decode(encoded_channel_name) {
        Some(name) => name,
        None if encoded_channel_name == "system.channels" => encoded_channel_name.to_string(),
        None => {
            tracing::warn!("Archiver: Failed to decode channel name from subject: {}", encoded_channel_name);
            let _ = message.ack().await;
            return;
        }
    };

    let payload = String::from_utf8_lossy(&message.payload).to_string();
    let info = match message.info() {
        Ok(info) => info,
        Err(e) => {
            tracing::error!("Archiver: Failed to get message info: {}", e);
            let _ = message.ack().await;
            return;
        }
    };
    let sequence = info.stream_sequence;
    let delivered = info.delivered;

    let _ = run_with_ack(
        || async {
            let result = process_payload(&channel_name, &payload, sequence, state).await;
            match &result {
                Ok(()) => {}
                Err(ArchiverError::Permanent(e)) => {
                    tracing::error!(
                        "Archiver: permanent failure sequence={} channel={}: {}. Ack requested.",
                        sequence,
                        channel_name,
                        e
                    );
                }
                Err(ArchiverError::Transient(e)) => {
                    tracing::error!(
                        "Archiver: transient failure sequence={} channel={}: {}. Leaving unacknowledged.",
                        sequence,
                        channel_name,
                        e
                    );
                }
                Err(ArchiverError::MessageNotFound) => {
                    tracing::debug!(
                        "Archiver: read marker message is not archived yet; scheduling redelivery"
                    );
                }
            }
            result
        },
        |decision| async move {
            match decision {
                AckDecision::Ack => {
                    let _ = message.ack().await;
                }
                AckDecision::Nak => {
                    if delivered >= READ_MARKER_MAX_DELIVERIES {
                        tracing::error!(
                            "Archiver: read marker message {} still missing after {} deliveries; acknowledging",
                            sequence,
                            delivered
                        );
                        let _ = message.ack().await;
                    } else {
                        let delay = usize::try_from(delivered.saturating_sub(1))
                            .ok()
                            .and_then(|index| READ_MARKER_RETRY_DELAYS.get(index))
                            .copied()
                            .or_else(|| READ_MARKER_RETRY_DELAYS.last().copied())
                            .unwrap_or_default();
                        let _ = message.ack_with(AckKind::Nak(Some(delay))).await;
                    }
                }
                AckDecision::Redeliver => {}
            }
        },
    )
    .await;
}

async fn handle_system_channel_message(payload: &str, state: &AppState) -> Result<(), ArchiverError> {
    let channel = serde_json::from_str::<crate::db::channels::Channel>(payload)
        .map_err(|e| ArchiverError::Permanent(format!("Failed to parse channel: {}", e)))?;

    let mut tx = state.db_pool.begin().await
        .map_err(|e| classify_sql("Failed to start transaction", e))?;

    crate::db::channels::insert_channel(&mut tx, &channel).await
        .map_err(|e| classify_sql("Failed to insert channel into DB", e))?;

    tx.commit().await
        .map_err(|e| classify_sql("Failed to commit channel transaction", e))?;

    tracing::debug!("Archiver: Successfully archived channel {}", channel.name);
    Ok(())
}

async fn handle_chat_entry_message(channel_name: &str, payload: &str, sequence: u64, state: &AppState) -> Result<(), ArchiverError> {
    let entry = serde_json::from_str::<crate::messages::ChannelEntry>(payload)
        .map_err(|e| ArchiverError::Permanent(format!("Failed to parse ChannelEntry: {}", e)))?;

    match entry {
        crate::messages::ChannelEntry::Message(chat_msg) => {
            archive_chat_message(sequence, chat_msg, state).await
        },
        crate::messages::ChannelEntry::UserJoined { id, user_id, username, timestamp } => {
            archive_join_event(channel_name, sequence, id, user_id, username, timestamp, state).await
        },
        crate::messages::ChannelEntry::ReadMarker { user_id, message_id } => {
            archive_read_marker(channel_name, user_id, message_id, state).await
        }
        _ => Ok(()),
    }
}

async fn archive_join_event(
    channel_name: &str,
    sequence: u64,
    id: Uuid,
    user_id: Uuid,
    username: String,
    timestamp: chrono::DateTime<chrono::Utc>,
    state: &AppState,
) -> Result<(), ArchiverError> {
    let mut tx = state.db_pool.begin().await
        .map_err(|e| classify_sql("Failed to start transaction", e))?;

    let channel_id = sqlx::query_scalar::<_, Uuid>("SELECT id FROM channels WHERE name = $1")
        .bind(channel_name)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| classify_sql("Failed to resolve channel ID", e))?;

    let chat_msg = ChatMessage {
        id,
        channel_id,
        user_id,
        user: username.clone(),
        timestamp,
        message: format!("{} joined", username),
        seq: Some(sequence),
        msg_type: crate::messages::MessageType::Join,
        attachments: Vec::new(),
    };

    let outcome = crate::db::messages::insert_message_with_fk_check(&mut tx, sequence, &chat_msg).await
        .map_err(|e| classify_sql("Failed to archive join event", e))?;
    if outcome == crate::db::messages::InsertMessageOutcome::Skipped {
        return Ok(());
    }

    tx.commit().await
        .map_err(|e| classify_sql("Failed to commit join event transaction", e))?;

    Ok(())
}

async fn archive_chat_message(
    sequence: u64,
    chat_msg: ChatMessage,
    state: &AppState,
) -> Result<(), ArchiverError> {
    let mut tx = state.db_pool.begin().await
        .map_err(|e| classify_sql("Failed to start transaction", e))?;

    let outcome = crate::db::messages::insert_message_with_fk_check(&mut tx, sequence, &chat_msg).await
        .map_err(|e| classify_sql("Failed to insert message", e))?;
    if outcome == crate::db::messages::InsertMessageOutcome::Skipped {
        return Ok(());
    }

    // Link attachments if present
    if !chat_msg.attachments.is_empty() {
        let attachment_ids: Vec<Uuid> = chat_msg.attachments.iter().map(|a| a.id).collect();
        let rejected = crate::db::attachments::link_attachments_to_message(
            &mut tx,
            &attachment_ids,
            chat_msg.id,
            chat_msg.user_id,
        )
        .await
        .map_err(|e| classify_sql("Failed to link attachments", e))?;
        for attachment_id in rejected {
            tracing::warn!(
                "Archiver: Attachment {} was not linked to message {}; skipping it",
                attachment_id,
                chat_msg.id
            );
        }
    }

    tx.commit().await
        .map_err(|e| classify_sql("Failed to commit transaction", e))?;

    tracing::debug!(
        "Archiver: Successfully archived message {} on channel {}",
        sequence,
        chat_msg.channel_id
    );
    Ok(())
}

async fn archive_read_marker(
    channel_name: &str,
    user_id: Uuid,
    message_id: Uuid,
    state: &AppState,
) -> Result<(), ArchiverError> {
    let mut tx = state.db_pool.begin().await
        .map_err(|e| classify_sql("Failed to start transaction", e))?;

    crate::db::messages::update_last_message_read_by_name(&mut tx, channel_name, user_id, message_id)
        .await
        .map_err(|error| {
            if matches!(&error, sqlx::Error::RowNotFound) {
                ArchiverError::MessageNotFound
            } else {
                classify_sql("Failed to update read marker in DB", error)
            }
        })?;

    tx.commit().await
        .map_err(|e| classify_sql("Failed to commit read marker transaction", e))?;

    Ok(())
}
