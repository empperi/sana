mod db;
mod stream_support;

use crate::db::common::TestContext;
use chrono::Utc;
use sana::logic::nats;
use sana::logic::ws_logic::{handle_subscribe_with_replay, ReplayConfig};
use sana::messages::{BroadcastEntry, ChannelEntry, ChatMessage, MessageType};
use sana::state::AppState;
use stream_support::{test_config, TestStream, TEST_STREAM_MAX_BYTES};
use uuid::Uuid;

const MISSED_COUNT: usize = 120;

#[tokio::test]
async fn test_lag_replay_delivers_every_id_in_order() {
    let missed_ids: Vec<Uuid> = (0..MISSED_COUNT).map(|_| Uuid::new_v4()).collect();
    let post_id = Uuid::new_v4();
    let (received, post_received) = run_lag_scenario(true, &missed_ids, post_id).await;
    assert_eq!(received, missed_ids);
    assert_eq!(post_received, vec![post_id]);
}

#[tokio::test]
async fn test_main_lag_test_fails_when_replay_is_disabled() {
    let missed_ids: Vec<Uuid> = (0..MISSED_COUNT).map(|_| Uuid::new_v4()).collect();
    let (received, _) = run_lag_scenario(false, &missed_ids, Uuid::new_v4()).await;
    assert!(
        received.len() < MISSED_COUNT,
        "replay-disabled run unexpectedly recovered every entry"
    );
}

async fn run_lag_scenario(
    replay_enabled: bool,
    missed_ids: &[Uuid],
    post_id: Uuid,
) -> (Vec<Uuid>, Vec<Uuid>) {
    let db_name = if replay_enabled {
        "test_ws_lag_replay_enabled"
    } else {
        "test_ws_lag_replay_disabled"
    };
    let ctx = TestContext::new(db_name).await;
    let config = test_config();
    let client = async_nats::connect(&config.nats_url).await.unwrap();
    let jetstream = async_nats::jetstream::new(client.clone());
    let stream_name = format!("test-stream-{}", Uuid::new_v4());
    let subject_prefix = format!("test-{}", Uuid::new_v4());
    jetstream
        .create_stream(async_nats::jetstream::stream::Config {
            name: stream_name.clone(),
            subjects: vec![format!("{subject_prefix}.>")],
            max_bytes: TEST_STREAM_MAX_BYTES,
            ..Default::default()
        })
        .await
        .unwrap();
    let test_stream = TestStream::new(&jetstream, stream_name.clone());
    let state = AppState::new(client, jetstream.clone(), ctx.pool);
    let channel_name = format!("lag-channel-{}", Uuid::new_v4());
    let (broadcast_tx, _) = tokio::sync::broadcast::channel::<BroadcastEntry>(2);
    state.channels.insert(channel_name.clone(), broadcast_tx);

    let (tx_internal, mut rx_internal) = tokio::sync::mpsc::channel(1);
    handle_subscribe_with_replay(
        channel_name.clone(),
        None,
        Uuid::new_v4(),
        &state,
        &tx_internal,
        ReplayConfig {
            stream_name: stream_name.clone(),
            subject_prefix: subject_prefix.clone(),
            enabled: replay_enabled,
        },
    )
    .await
    .unwrap();
    let _metadata = rx_internal.recv().await.unwrap();

    nats::start_nats_subscriber_with_stream(
        state.clone(),
        stream_name.clone(),
        subject_prefix.clone(),
        &test_config(),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    for id in missed_ids {
        publish_chat(&jetstream, &subject_prefix, &channel_name, *id).await;
    }
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let received = collect_ids(&mut rx_internal, missed_ids.len()).await;

    publish_chat(&jetstream, &subject_prefix, &channel_name, post_id).await;
    let post_received = collect_ids(&mut rx_internal, 1).await;
    test_stream.cleanup().await;
    (received, post_received)
}

async fn publish_chat(
    jetstream: &async_nats::jetstream::Context,
    subject_prefix: &str,
    channel_name: &str,
    id: Uuid,
) {
    let message = ChatMessage {
        id,
        channel_id: Uuid::new_v4(),
        user_id: Uuid::new_v4(),
        user: "lag-user".to_string(),
        timestamp: Utc::now(),
        message: "lag message".to_string(),
        seq: None,
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };
    let payload = serde_json::to_string(&ChannelEntry::Message(message)).unwrap();
    let subject = format!(
        "{}.{}",
        subject_prefix,
        sana::nats_util::encode(channel_name)
    );
    jetstream
        .publish(subject, payload.into())
        .await
        .unwrap()
        .await
        .unwrap();
}

async fn collect_ids(rx: &mut tokio::sync::mpsc::Receiver<String>, expected: usize) -> Vec<Uuid> {
    let mut ids = Vec::new();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(8), async {
        while ids.len() < expected {
            let Some(frame) = rx.recv().await else {
                break;
            };
            if let Some(id) = frame_id(&frame) {
                ids.push(id);
            }
        }
    })
    .await;
    ids
}

fn frame_id(frame: &str) -> Option<Uuid> {
    let json = frame.split("\n\n").nth(1)?.trim_end_matches('\0');
    let entry: ChannelEntry = serde_json::from_str(json).ok()?;
    entry.get_id()
}
