mod db;
mod stream_support;

use crate::db::common::TestContext;
use chrono::Utc;
use sana::logic::nats;
use sana::logic::ws_logic::{
    handle_subscribe_with_replay, initial_forwarding_cursor, replay_channel, ReplayConfig,
    ReplayError,
};
use sana::db::channels::Channel;
use sana::messages::{BroadcastEntry, ChannelEntry, ChatMessage, MessageType};
use sana::state::AppState;
use stream_support::{test_config, TestStream, TEST_STREAM_MAX_BYTES};
use uuid::Uuid;

struct TestState {
    state: AppState,
    test_stream: TestStream,
    config: ReplayConfig,
    channel_name: String,
}

#[test]
fn test_initial_cursor_precedence() {
    assert_eq!(initial_forwarding_cursor(Some(7), Some(9), Some(10)), 7);
    assert_eq!(initial_forwarding_cursor(None, Some(9), Some(10)), 9);
    assert_eq!(initial_forwarding_cursor(None, None, Some(10)), 10);
    assert_eq!(initial_forwarding_cursor(None, None, None), 0);
}

#[tokio::test]
async fn test_replay_empty_and_newest_message_in_another_channel() {
    let test = setup("test_replay_empty_other", None).await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let mut cursor = 0;
    replay_channel(&test.state, &test.config, &test.channel_name, &mut cursor, &tx)
        .await
        .unwrap();
    assert!(drain_frames(&mut rx).is_empty());

    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    publish_chat(&test.state, &test.config, &test.channel_name, first).await;
    publish_chat(&test.state, &test.config, &test.channel_name, second).await;
    publish_chat(&test.state, &test.config, "other-channel", Uuid::new_v4()).await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    cursor = 0;
    replay_channel(&test.state, &test.config, &test.channel_name, &mut cursor, &tx)
        .await
        .unwrap();
    assert_eq!(frame_ids(&mut rx), vec![first, second]);
    test.test_stream.cleanup().await;
}

#[tokio::test]
async fn test_replay_trimmed_start() {
    let test = setup("test_replay_trimmed", Some(2)).await;
    let ids = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
    for id in ids {
        publish_chat(&test.state, &test.config, &test.channel_name, id).await;
    }
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let mut cursor = 0;
    replay_channel(&test.state, &test.config, &test.channel_name, &mut cursor, &tx)
        .await
        .unwrap();
    assert_eq!(frame_ids(&mut rx), vec![ids[1], ids[2]]);
    test.test_stream.cleanup().await;
}

#[tokio::test]
async fn test_replay_retry_after_failure() {
    let test = setup("test_replay_retry", None).await;
    test.state
        .jetstream
        .delete_stream(&test.config.stream_name)
        .await
        .unwrap();
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let mut cursor = 0;
    let result = replay_channel(&test.state, &test.config, &test.channel_name, &mut cursor, &tx).await;
    assert!(matches!(result, Err(ReplayError::JetStream(_))));

    recreate_stream(&test.state, &test.config).await;
    let ids = [Uuid::new_v4(), Uuid::new_v4()];
    for id in ids {
        publish_chat(&test.state, &test.config, &test.channel_name, id).await;
    }
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    replay_channel(&test.state, &test.config, &test.channel_name, &mut cursor, &tx)
        .await
        .unwrap();
    assert_eq!(frame_ids(&mut rx), ids);
    test.test_stream.cleanup().await;
}

#[tokio::test]
async fn test_replay_socket_close_is_reported() {
    let test = setup("test_replay_socket_close", None).await;
    publish_chat(&test.state, &test.config, &test.channel_name, Uuid::new_v4()).await;
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    drop(rx);
    let mut cursor = 0;
    let result = replay_channel(&test.state, &test.config, &test.channel_name, &mut cursor, &tx).await;
    assert!(matches!(result, Err(ReplayError::SocketClosed)));
    test.test_stream.cleanup().await;
}

#[tokio::test]
async fn test_replay_includes_read_markers_and_joins() {
    let test = setup("test_replay_entry_types", None).await;
    let chat_id = Uuid::new_v4();
    let marker_id = Uuid::new_v4();
    let join_id = Uuid::new_v4();
    let final_chat_id = Uuid::new_v4();
    publish_entry(&test.state, &test.config, &test.channel_name, chat(chat_id)).await;
    publish_entry(
        &test.state,
        &test.config,
        &test.channel_name,
        ChannelEntry::ReadMarker {
            user_id: Uuid::new_v4(),
            message_id: marker_id,
        },
    )
    .await;
    publish_entry(&test.state, &test.config, &test.channel_name, join(join_id)).await;
    publish_chat(&test.state, &test.config, &test.channel_name, final_chat_id).await;

    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let mut cursor = 0;
    replay_channel(&test.state, &test.config, &test.channel_name, &mut cursor, &tx)
        .await
        .unwrap();
    let frames = drain_frames(&mut rx);
    assert_eq!(frames.len(), 4);
    assert!(matches!(frame_entry(&frames[0]), ChannelEntry::Message(message) if message.id == chat_id && message.seq == Some(1)));
    assert!(matches!(frame_entry(&frames[1]), ChannelEntry::ReadMarker { message_id, .. } if message_id == marker_id));
    assert!(matches!(frame_entry(&frames[2]), ChannelEntry::UserJoined { id, .. } if id == join_id));
    assert!(matches!(frame_entry(&frames[3]), ChannelEntry::Message(message) if message.id == final_chat_id && message.seq == Some(4)));
    test.test_stream.cleanup().await;
}

#[tokio::test]
async fn test_lag_before_first_live_for_new_client() {
    let test = setup("test_lag_before_first_new", None).await;
    for _ in 0..2 {
        publish_chat(&test.state, &test.config, &test.channel_name, Uuid::new_v4()).await;
    }
    let (tx, mut rx) = subscribe(&test, None, true).await;
    start_subscriber(&test).await;
    let new_ids: Vec<Uuid> = (0..3).map(|_| Uuid::new_v4()).collect();
    for id in &new_ids {
        publish_chat(&test.state, &test.config, &test.channel_name, *id).await;
    }
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    assert_eq!(collect_ids(&mut rx, new_ids.len()).await, new_ids);
    drop(tx);
    test.test_stream.cleanup().await;
}

#[tokio::test]
async fn test_lag_before_first_live_with_last_seen_seq() {
    let test = setup("test_lag_before_first_seen", None).await;
    let old_ids = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
    for id in old_ids {
        publish_chat(&test.state, &test.config, &test.channel_name, id).await;
    }
    let (tx, mut rx) = subscribe(&test, Some(1), true).await;
    start_subscriber(&test).await;
    let new_ids: Vec<Uuid> = (0..10).map(|_| Uuid::new_v4()).collect();
    for id in &new_ids {
        publish_chat(&test.state, &test.config, &test.channel_name, *id).await;
    }
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let mut expected = vec![old_ids[1], old_ids[2]];
    expected.extend(new_ids);
    assert_eq!(collect_ids(&mut rx, expected.len()).await, expected);
    drop(tx);
    test.test_stream.cleanup().await;
}

#[tokio::test]
async fn test_lag_again_while_replay_is_running() {
    let test = setup("test_lag_again", None).await;
    let (tx, mut rx) = subscribe(&test, None, true).await;
    start_subscriber(&test).await;
    let first_ids: Vec<Uuid> = (0..60).map(|_| Uuid::new_v4()).collect();
    for id in &first_ids {
        publish_chat(&test.state, &test.config, &test.channel_name, *id).await;
    }
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let first_received = collect_ids(&mut rx, 10).await;
    assert_eq!(first_received, first_ids[..10]);

    let second_ids: Vec<Uuid> = (0..60).map(|_| Uuid::new_v4()).collect();
    for id in &second_ids {
        publish_chat(&test.state, &test.config, &test.channel_name, *id).await;
    }
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let mut received = first_received;
    received.extend(collect_ids(&mut rx, 110).await);
    let expected: Vec<Uuid> = first_ids.into_iter().chain(second_ids).collect();
    assert_eq!(received, expected);
    drop(tx);
    test.test_stream.cleanup().await;
}

#[tokio::test]
async fn test_system_channels_recover_after_lag() {
    let mut test = setup("test_system_channels_lag", None).await;
    test.channel_name = "system.channels".to_string();
    let (tx, mut rx) = subscribe(&test, None, true).await;
    start_subscriber(&test).await;
    let channels: Vec<Channel> = (0..10)
        .map(|_| Channel {
            id: Uuid::new_v4(),
            name: format!("system-test-{}", Uuid::new_v4()),
            is_private: false,
            created_at: Utc::now(),
        })
        .collect();
    for channel in &channels {
        publish_system(&test, channel.clone()).await;
    }
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let expected: Vec<String> = channels.into_iter().map(|channel| channel.name).collect();
    assert_eq!(collect_system_channels(&mut rx, expected.len()).await, expected);
    drop(tx);
    test.test_stream.cleanup().await;
}

#[tokio::test]
async fn test_socket_close_during_replay() {
    let test = setup("test_socket_close_replay", None).await;
    let (tx, rx) = subscribe(&test, None, true).await;
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    publish_chat(&test.state, &test.config, &test.channel_name, first).await;
    publish_chat(&test.state, &test.config, &test.channel_name, second).await;
    send_broadcast(&test, 1, first);
    send_broadcast(&test, 2, second);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_task_stopped(&tx, rx).await;
    drop(tx);
    test.test_stream.cleanup().await;
}

#[tokio::test]
async fn test_socket_close_during_replay_backoff() {
    let test = setup("test_socket_close_backoff", None).await;
    let (tx, rx) = subscribe(&test, None, true).await;
    test.state
        .jetstream
        .delete_stream(&test.config.stream_name)
        .await
        .unwrap();
    send_broadcast(&test, 1, Uuid::new_v4());
    send_broadcast(&test, 2, Uuid::new_v4());
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_task_stopped(&tx, rx).await;
    drop(tx);
    recreate_stream(&test.state, &test.config).await;
    test.test_stream.cleanup().await;
}

#[tokio::test]
async fn test_real_lag_replays_read_markers_and_joins() {
    let test = setup("test_real_lag_entry_types", None).await;
    let (tx, mut rx) = subscribe(&test, None, true).await;
    start_subscriber(&test).await;
    let mut expected = Vec::new();
    for _ in 0..105 {
        let id = Uuid::new_v4();
        publish_chat(&test.state, &test.config, &test.channel_name, id).await;
        expected.push(format!("chat:{id}"));
    }
    let marker_id = Uuid::new_v4();
    publish_entry(
        &test.state,
        &test.config,
        &test.channel_name,
        ChannelEntry::ReadMarker {
            user_id: Uuid::new_v4(),
            message_id: marker_id,
        },
    )
    .await;
    expected.push(format!("marker:{marker_id}"));
    let join_id = Uuid::new_v4();
    publish_entry(&test.state, &test.config, &test.channel_name, join(join_id)).await;
    expected.push(format!("join:{join_id}"));
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;

    let entries = collect_entries(&mut rx, expected.len()).await;
    let actual: Vec<String> = entries.iter().map(entry_kind).collect();
    assert_eq!(actual, expected);
    drop(tx);
    test.test_stream.cleanup().await;
}

#[tokio::test]
async fn test_forwarding_retries_replay_after_failure() {
    let test = setup("test_forwarding_replay_retry", None).await;
    let (tx, mut rx) = subscribe(&test, None, true).await;
    test.state
        .jetstream
        .delete_stream(&test.config.stream_name)
        .await
        .unwrap();
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let third = Uuid::new_v4();
    send_broadcast(&test, 1, first);
    send_broadcast(&test, 3, third);
    assert_eq!(collect_ids(&mut rx, 1).await, vec![first]);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    recreate_stream(&test.state, &test.config).await;
    for id in [first, second, third] {
        publish_chat(&test.state, &test.config, &test.channel_name, id).await;
    }
    assert_eq!(collect_ids(&mut rx, 2).await, vec![second, third]);
    drop(tx);
    test.test_stream.cleanup().await;
}

async fn setup(db_name: &str, max_messages: Option<i64>) -> TestState {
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
            max_messages: max_messages.unwrap_or(0),
            ..Default::default()
        })
        .await
        .unwrap();
    let test_stream = TestStream::new(&jetstream, stream_name.clone());
    let state = AppState::new(client, jetstream, ctx.pool);
    TestState {
        state,
        test_stream,
        config: ReplayConfig {
            stream_name,
            subject_prefix,
            enabled: true,
        },
        channel_name: format!("replay-channel-{}", Uuid::new_v4()),
    }
}

async fn subscribe(
    test: &TestState,
    last_seen_seq: Option<u64>,
    enabled: bool,
) -> (tokio::sync::mpsc::Sender<String>, tokio::sync::mpsc::Receiver<String>) {
    let (broadcast_tx, _) = tokio::sync::broadcast::channel::<BroadcastEntry>(2);
    test.state.channels.insert(test.channel_name.clone(), broadcast_tx);
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    handle_subscribe_with_replay(
        test.channel_name.clone(),
        last_seen_seq,
        Uuid::new_v4(),
        &test.state,
        &tx,
        ReplayConfig {
            stream_name: test.config.stream_name.clone(),
            subject_prefix: test.config.subject_prefix.clone(),
            enabled,
        },
    )
    .await
    .unwrap();
    while rx.try_recv().is_ok() {}
    (tx, rx)
}

async fn start_subscriber(test: &TestState) {
    let config = test_config();
    nats::start_nats_subscriber_with_stream(
        test.state.clone(),
        test.config.stream_name.clone(),
        test.config.subject_prefix.clone(),
        &config,
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
}

async fn collect_ids(
    rx: &mut tokio::sync::mpsc::Receiver<String>,
    expected: usize,
) -> Vec<Uuid> {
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

async fn collect_system_channels(
    rx: &mut tokio::sync::mpsc::Receiver<String>,
    expected: usize,
) -> Vec<String> {
    let mut names = Vec::new();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(8), async {
        while names.len() < expected {
            let Some(frame) = rx.recv().await else {
                break;
            };
            let Some(json) = frame.split("\n\n").nth(1) else {
                continue;
            };
            if let Ok(channel) = serde_json::from_str::<Channel>(json.trim_end_matches('\0')) {
                names.push(channel.name);
            }
        }
    })
    .await;
    names
}

fn send_broadcast(test: &TestState, sequence: u64, id: Uuid) {
    let payload = serde_json::to_string(&chat(id)).unwrap();
    test.state
        .channels
        .get(&test.channel_name)
        .unwrap()
        .send(BroadcastEntry { sequence, payload })
        .unwrap();
}

async fn assert_task_stopped(tx: &tokio::sync::mpsc::Sender<String>, rx: tokio::sync::mpsc::Receiver<String>) {
    drop(rx);
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while tx.strong_count() > 1 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("forwarding task did not stop after socket closure");
}

async fn publish_system(test: &TestState, channel: Channel) {
    let payload = serde_json::to_string(&channel).unwrap();
    let subject = format!("{}.system.channels", test.config.subject_prefix);
    test.state
        .jetstream
        .publish(subject, payload.into())
        .await
        .unwrap()
        .await
        .unwrap();
}

async fn recreate_stream(state: &AppState, config: &ReplayConfig) {
    state
        .jetstream
        .create_stream(async_nats::jetstream::stream::Config {
            name: config.stream_name.clone(),
            subjects: vec![format!("{}.>", config.subject_prefix)],
            max_bytes: TEST_STREAM_MAX_BYTES,
            ..Default::default()
        })
        .await
        .unwrap();
}

async fn publish_chat(
    state: &AppState,
    config: &ReplayConfig,
    channel_name: &str,
    id: Uuid,
) {
    publish_entry(state, config, channel_name, chat(id)).await;
}

async fn publish_entry(
    state: &AppState,
    config: &ReplayConfig,
    channel_name: &str,
    entry: ChannelEntry,
) {
    let payload = serde_json::to_string(&entry).unwrap();
    let encoded = if channel_name == "system.channels" {
        "system.channels".to_string()
    } else {
        sana::nats_util::encode(channel_name)
    };
    let subject = format!("{}.{}", config.subject_prefix, encoded);
    state
        .jetstream
        .publish(subject, payload.into())
        .await
        .unwrap()
        .await
        .unwrap();
}

fn chat(id: Uuid) -> ChannelEntry {
    ChannelEntry::Message(ChatMessage {
        id,
        channel_id: Uuid::new_v4(),
        user_id: Uuid::new_v4(),
        user: "replay-user".to_string(),
        timestamp: Utc::now(),
        message: "replay message".to_string(),
        seq: None,
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    })
}

fn join(id: Uuid) -> ChannelEntry {
    ChannelEntry::UserJoined {
        id,
        user_id: Uuid::new_v4(),
        username: "join-user".to_string(),
        timestamp: Utc::now(),
    }
}

fn drain_frames(rx: &mut tokio::sync::mpsc::Receiver<String>) -> Vec<String> {
    let mut frames = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        frames.push(frame);
    }
    frames
}

fn frame_ids(rx: &mut tokio::sync::mpsc::Receiver<String>) -> Vec<Uuid> {
    drain_frames(rx).iter().map(|frame| frame_id(frame).unwrap()).collect()
}

fn frame_entry(frame: &str) -> ChannelEntry {
    let json = frame.split("\n\n").nth(1).unwrap().trim_end_matches('\0');
    serde_json::from_str(json).unwrap()
}

fn frame_id(frame: &str) -> Option<Uuid> {
    frame_entry(frame).get_id()
}

async fn collect_entries(
    rx: &mut tokio::sync::mpsc::Receiver<String>,
    expected: usize,
) -> Vec<ChannelEntry> {
    let mut entries = Vec::new();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(8), async {
        while entries.len() < expected {
            let Some(frame) = rx.recv().await else {
                break;
            };
            entries.push(frame_entry(&frame));
        }
    })
    .await;
    entries
}

fn entry_kind(entry: &ChannelEntry) -> String {
    match entry {
        ChannelEntry::Message(message) => format!("chat:{}", message.id),
        ChannelEntry::ReadMarker { message_id, .. } => format!("marker:{message_id}"),
        ChannelEntry::UserJoined { id, .. } => format!("join:{id}"),
        _ => "other".to_string(),
    }
}
