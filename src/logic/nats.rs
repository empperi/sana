use futures::StreamExt;
use crate::state::AppState;

pub async fn start_nats_subscriber(state: AppState, config: &crate::config::Config) {
    start_nats_subscriber_with_stream(
        state,
        crate::logic::stream::DEFAULT_STREAM_NAME.to_string(),
        "topic".to_string(),
        config,
    )
    .await;
}

pub async fn start_nats_subscriber_with_stream(
    state: AppState,
    stream_name: String,
    subject_prefix: String,
    config: &crate::config::Config,
) {
    let config = config.clone();
    tokio::spawn(async move {
        loop {
            let jetstream = state.jetstream.clone();
            
            // 1. Get stream
            let stream = match jetstream.get_stream(&stream_name).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!(
                        "NATS Subscriber: Failed to get stream: {}. Attempting recovery",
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
                        tracing::error!("NATS Subscriber: Stream recovery failed: {recovery_error}");
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    continue;
                }
            };

            // 2. Create consumer
            let consumer = match stream.create_consumer(async_nats::jetstream::consumer::pull::OrderedConfig {
                deliver_policy: async_nats::jetstream::consumer::DeliverPolicy::New,
                ..Default::default()
            }).await {
                Ok(c) => c,
                Err(e) => {
                    tracing::error!("NATS Subscriber: Failed to create consumer: {}. Retrying in 2s...", e);
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    continue;
                }
            };

            // 3. Get messages
            let mut messages = match consumer.messages().await {
                Ok(m) => m,
                Err(e) => {
                    tracing::error!("NATS Subscriber: Failed to get messages: {}. Retrying in 2s...", e);
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    continue;
                }
            };

            tracing::info!("NATS Subscriber: Successfully started");

            // 4. Process messages
            while let Some(msg_result) = messages.next().await {
                match msg_result {
                    Ok(message) => handle_nats_message(message, &state, &subject_prefix).await,
                    Err(e) => {
                        tracing::error!("NATS Subscriber: Message error: {}. Re-subscribing...", e);
                        break; // Break from while, will retry outer loop
                    }
                }
            }
            
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    });
}

async fn handle_nats_message(
    message: async_nats::jetstream::message::Message,
    state: &AppState,
    subject_prefix: &str,
) {
    let subject = message.subject.to_string();
    let Some(encoded_channel_name) = subject
        .strip_prefix(subject_prefix)
        .and_then(|rest| rest.strip_prefix('.'))
    else {
        return;
    };

    let channel_name = match crate::nats_util::decode(encoded_channel_name) {
        Some(name) => name,
        None if encoded_channel_name == "system.channels" => encoded_channel_name.to_string(),
        None => return,
    };

    let payload = String::from_utf8_lossy(&message.payload).to_string();
    let info = match message.info() {
        Ok(info) => info,
        Err(e) => {
            tracing::error!("NATS Subscriber: Failed to get message info: {}", e);
            return;
        }
    };
    let sequence = info.stream_sequence;
    
    tracing::debug!("Received from NATS on {} (seq {}): {}", channel_name, sequence, payload);

    if channel_name == "system.channels" {
        handle_system_channels_message(payload, sequence, state).await;
    } else {
        handle_chat_message(channel_name, payload, sequence, state).await;
    }
}

async fn handle_system_channels_message(payload: String, sequence: u64, state: &AppState) {
    if let Ok(channel) = serde_json::from_str::<crate::db::channels::Channel>(&payload) {
        tracing::info!("NATS: Received new channel notification: {}", channel.name);

        state.channel_ids.insert(channel.name.clone(), channel.id);

        if let Some(tx) = state.channels.get("system.channels") {
            let _ = tx.send(crate::messages::BroadcastEntry { sequence, payload });
        }
    } else {
        tracing::warn!("NATS: Failed to parse channel from system.channels: {}", payload);
    }
}

async fn handle_chat_message(channel_name: String, payload: String, sequence: u64, state: &AppState) {
    if let Ok(mut entry) = serde_json::from_str::<crate::messages::ChannelEntry>(&payload) {
        if let crate::messages::ChannelEntry::Message(ref mut chat_msg) = entry {
            chat_msg.seq = Some(sequence);
        }

        if let crate::messages::ChannelEntry::ReadMarker { user_id, message_id } = &entry {
            tracing::debug!("NATS: Received ReadMarker for channel {}: user {} read message {}", channel_name, user_id, message_id);
        }

        state.message_store.add_entry(&channel_name, entry.clone());

        if let Ok(final_payload) = serde_json::to_string(&entry) {
            if let Some(tx) = state.channels.get(&channel_name) {
                let _ = tx.send(crate::messages::BroadcastEntry {
                    sequence,
                    payload: final_payload,
                });
            }
        }
    } else {
        tracing::warn!("Failed to parse entry from NATS: {}", payload);
    }
}
