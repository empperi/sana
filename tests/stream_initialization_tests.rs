mod db;
mod stream_support;

use crate::db::common::TestContext;
use chrono::Utc;
use stream_support::{test_config, TestStream, TEST_STREAM_MAX_BYTES};
use sana::db::channels::{self, Channel};
use sana::db::users::{self, User};
use sana::logic::archiver;
use sana::logic::stream::{
    ensure_stream_with_subjects, next_sequence, validate_existing_stream, SequenceError,
};
use sana::messages::{ChannelEntry, ChatMessage, MessageType};
use sana::state::AppState;
use sqlx::PgPool;
use uuid::Uuid;

#[test]
fn test_next_sequence_starts_after_database_max() {
    assert_eq!(next_sequence(Some(175)), Ok(176));
    assert_eq!(next_sequence(None), Ok(1));
    assert!(next_sequence(Some(u64::MAX)).is_err());
}

#[test]
fn test_existing_stream_behind_database_is_rejected() {
    assert!(matches!(
        validate_existing_stream(Some(175), 174),
        Err(SequenceError::StreamBehindDatabase {
            database_max: 175,
            stream_last: 174
        })
    ));
    assert_eq!(validate_existing_stream(Some(175), 175), Ok(()));
    assert_eq!(validate_existing_stream(None, 0), Ok(()));
    let message = validate_existing_stream(Some(175), 174)
        .unwrap_err()
        .to_string();
    assert!(message.contains("refusing to update"));
    assert!(message.contains("Delete the stream and restart"));
    assert!(message.contains("database maximum + 1"));
    assert!(message.contains("loses messages not yet archived"));
}

#[tokio::test]
async fn test_existing_stream_retention_limits_preserve_first_sequence() {
    let ctx = TestContext::new("test_stream_retention_existing").await;
    let (_, jetstream) = nats_context().await;
    let stream_name = unique_stream_name();
    let subject_prefix = format!("test-{}", Uuid::new_v4());
    jetstream
        .create_stream(stream_config(&stream_name, 7, &subject_prefix))
        .await
        .unwrap();
    let test_stream = TestStream::new(&jetstream, stream_name.clone());
    let mut config = test_config();
    config.stream_max_age_hours = 1;
    config.stream_max_bytes = 1024;

    ensure_stream_with_subjects(
        &jetstream,
        &ctx.pool,
        &stream_name,
        vec![format!("{subject_prefix}.>")],
        &config,
    )
    .await
    .unwrap();

    let mut stream = jetstream.get_stream(&stream_name).await.unwrap();
    let info = stream.info().await.unwrap();
    assert_eq!(info.config.max_age, std::time::Duration::from_secs(3600));
    assert_eq!(info.config.max_bytes, 1024);
    assert_eq!(info.state.first_sequence, 7);
    test_stream.cleanup().await;
}

#[tokio::test]
async fn test_recreated_stream_has_retention_limits() {
    let ctx = TestContext::new("test_stream_retention_recreated").await;
    let (_, jetstream) = nats_context().await;
    let stream_name = unique_stream_name();
    let subject_prefix = format!("test-{}", Uuid::new_v4());
    let test_stream = TestStream::new(&jetstream, stream_name.clone());
    let mut config = test_config();
    config.stream_max_age_hours = 2;
    config.stream_max_bytes = 2048;

    ensure_stream_with_subjects(
        &jetstream,
        &ctx.pool,
        &stream_name,
        vec![format!("{subject_prefix}.>")],
        &config,
    )
    .await
    .unwrap();

    let mut stream = jetstream.get_stream(&stream_name).await.unwrap();
    let info = stream.info().await.unwrap();
    assert_eq!(info.config.max_age, std::time::Duration::from_secs(7200));
    assert_eq!(info.config.max_bytes, 2048);
    test_stream.cleanup().await;
}

#[tokio::test]
async fn test_stream_storage_quota_error_names_setting() {
    let ctx = TestContext::new("test_stream_retention_quota").await;
    let (_, jetstream) = nats_context().await;
    let stream_name = unique_stream_name();
    let subject_prefix = format!("test-{}", Uuid::new_v4());
    jetstream
        .create_stream(stream_config(&stream_name, 1, &subject_prefix))
        .await
        .unwrap();
    let mut config = test_config();
    config.stream_max_bytes = i64::MAX;

    let error = ensure_stream_with_subjects(
        &jetstream,
        &ctx.pool,
        &stream_name,
        vec![format!("{subject_prefix}.>")],
        &config,
    )
    .await
    .unwrap_err();
    let message = error.to_string();
    assert!(message.contains("STREAM_MAX_BYTES"), "{message}");
    assert!(message.contains("lower"), "{message}");
    assert!(message.contains("storage"), "{message}");
    jetstream.delete_stream(&stream_name).await.unwrap();
}

#[tokio::test]
async fn test_existing_stream_behind_database_is_refused() {
    let ctx = TestContext::new("test_stream_refuses_behind").await;
    let (_, jetstream) = nats_context().await;
    let stream_name = unique_stream_name();
    let subject_prefix = format!("test-{}", Uuid::new_v4());
    seed_database_sequence(&ctx.pool, 175).await;
    jetstream
        .create_stream(stream_config(&stream_name, 1, &subject_prefix))
        .await
        .unwrap();
    let test_stream = TestStream::new(&jetstream, stream_name.clone());

    let error = ensure_stream_with_subjects(
        &jetstream,
        &ctx.pool,
        &stream_name,
        vec![format!("{subject_prefix}.>")],
        &test_config(),
    )
    .await
    .unwrap_err();

    assert!(error.to_string().contains("behind database maximum"));
    assert!(error.to_string().contains("refusing to update"));
    assert!(error.to_string().contains("Delete the stream and restart"));
    assert!(error.to_string().contains("database maximum + 1"));
    assert!(error.to_string().contains("loses messages not yet archived"));
    test_stream.cleanup().await;
}

#[tokio::test]
async fn test_archiver_retries_initialization_after_stream_behind_database() {
    let ctx = TestContext::new("test_stream_initialization_retry").await;
    let (nats_client, jetstream) = nats_context().await;
    let stream_name = unique_stream_name();
    let subject_prefix = format!("test-{}", Uuid::new_v4());
    let (channel, user) = seed_database_sequence(&ctx.pool, 175).await;

    jetstream
        .create_stream(stream_config(&stream_name, 1, &subject_prefix))
        .await
        .unwrap();
    let test_stream = TestStream::new(&jetstream, stream_name.clone());
    let state = AppState::new(nats_client, jetstream.clone(), ctx.pool.clone());
    archiver::start_with_durable_and_stream(
        state,
        format!("test-archiver-{}", Uuid::new_v4()),
        stream_name.clone(),
        subject_prefix.clone(),
        &test_config(),
    )
    .await;

    // Let the first initialization attempt fail and enter its retry delay.
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    // Removing the invalid stream lets a retry initialize it from the database sequence.
    jetstream.delete_stream(&stream_name).await.unwrap();
    wait_for_stream(&jetstream, &stream_name).await;
    publish_messages(
        &jetstream,
        &subject_prefix,
        &channel.name,
        channel.id,
        &user,
        1,
    )
    .await;

    let sequences = wait_for_new_sequences(&ctx.pool, channel.id, 175, 1).await;
    assert_eq!(sequences, vec![176]);
    test_stream.cleanup().await;
}

#[tokio::test]
async fn test_new_stream_archives_all_200_messages_after_sequence_175() {
    let ctx = TestContext::new("test_stream_sequence_recovery").await;
    let (nats_client, jetstream) = nats_context().await;
    let stream_name = unique_stream_name();
    let subject_prefix = format!("test-{}", Uuid::new_v4());
    let (channel, user) = seed_database_sequence(&ctx.pool, 175).await;
    let test_stream = TestStream::new(&jetstream, stream_name.clone());

    ensure_stream_with_subjects(
        &jetstream,
        &ctx.pool,
        &stream_name,
        vec![format!("{subject_prefix}.>")],
        &test_config(),
    )
    .await
    .unwrap();
    let mut stream = jetstream.get_stream(&stream_name).await.unwrap();
    assert_eq!(stream.info().await.unwrap().state.first_sequence, 176);

    let state = AppState::new(nats_client, jetstream.clone(), ctx.pool.clone());
    archiver::start_with_durable_and_stream(
        state,
        format!("test-archiver-{}", Uuid::new_v4()),
        stream_name.clone(),
        subject_prefix.clone(),
        &test_config(),
    )
    .await;
    publish_messages(
        &jetstream,
        &subject_prefix,
        &channel.name,
        channel.id,
        &user,
        200,
    )
    .await;

    let sequences = wait_for_new_sequences(&ctx.pool, channel.id, 175, 200).await;
    assert_eq!(sequences, (176..=375).collect::<Vec<i64>>());
    test_stream.cleanup().await;
}

#[tokio::test]
async fn test_archiver_recovers_when_stream_disappears() {
    let ctx = TestContext::new("test_stream_runtime_recovery").await;
    let (nats_client, jetstream) = nats_context().await;
    let stream_name = unique_stream_name();
    let subject_prefix = format!("test-{}", Uuid::new_v4());
    let (channel, user) = seed_database_sequence(&ctx.pool, 1).await;
    let test_stream = TestStream::new(&jetstream, stream_name.clone());
    let state = AppState::new(nats_client, jetstream.clone(), ctx.pool.clone());
    archiver::start_with_durable_and_stream(
        state,
        format!("test-archiver-{}", Uuid::new_v4()),
        stream_name.clone(),
        subject_prefix.clone(),
        &test_config(),
    )
    .await;

    wait_for_stream(&jetstream, &stream_name).await;
    publish_messages(
        &jetstream,
        &subject_prefix,
        &channel.name,
        channel.id,
        &user,
        1,
    )
    .await;
    wait_for_new_sequences(&ctx.pool, channel.id, 1, 1).await;

    jetstream.delete_stream(&stream_name).await.unwrap();
    wait_for_stream(&jetstream, &stream_name).await;
    publish_messages(
        &jetstream,
        &subject_prefix,
        &channel.name,
        channel.id,
        &user,
        1,
    )
    .await;

    let sequences = wait_for_new_sequences(&ctx.pool, channel.id, 2, 1).await;
    assert_eq!(sequences, vec![3]);
    test_stream.cleanup().await;
}

async fn wait_for_stream(jetstream: &async_nats::jetstream::Context, stream_name: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if jetstream.get_stream(stream_name).await.is_ok() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("Timed out waiting for stream recovery");
}

async fn nats_context() -> (async_nats::Client, async_nats::jetstream::Context) {
    let config = test_config();
    let client = async_nats::connect(&config.nats_url).await.unwrap();
    let jetstream = async_nats::jetstream::new(client.clone());
    (client, jetstream)
}

fn unique_stream_name() -> String {
    format!("test-stream-{}", Uuid::new_v4())
}

fn stream_config(
    name: &str,
    first_sequence: u64,
    subject_prefix: &str,
) -> async_nats::jetstream::stream::Config {
    async_nats::jetstream::stream::Config {
        name: name.to_string(),
        subjects: vec![format!("{subject_prefix}.>")],
        first_sequence: Some(first_sequence),
        max_bytes: TEST_STREAM_MAX_BYTES,
        ..Default::default()
    }
}

async fn seed_database_sequence(pool: &PgPool, count: u64) -> (Channel, User) {
    let channel = Channel {
        id: Uuid::new_v4(),
        name: format!("stream-test-{}", Uuid::new_v4()),
        is_private: false,
        created_at: Utc::now(),
    };
    let mut tx = pool.begin().await.unwrap();
    channels::insert_channel(&mut tx, &channel).await.unwrap();
    let user = users::create_user(&mut tx, &format!("user-{}", Uuid::new_v4()), "pw")
        .await
        .unwrap();
    for seq in 1..=count {
        let message = test_message(channel.id, user.id, &user.username);
        sana::db::messages::insert_message(&mut tx, seq, &message)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    (channel, user)
}

fn test_message(channel_id: Uuid, user_id: Uuid, username: &str) -> ChatMessage {
    ChatMessage {
        id: Uuid::new_v4(),
        channel_id,
        user_id,
        user: username.to_string(),
        timestamp: Utc::now(),
        message: "message".to_string(),
        seq: None,
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    }
}

async fn publish_messages(
    jetstream: &async_nats::jetstream::Context,
    subject_prefix: &str,
    channel_name: &str,
    channel_id: Uuid,
    user: &User,
    count: u64,
) {
    let subject = format!("{subject_prefix}.{}", sana::nats_util::encode(channel_name));
    for _ in 0..count {
        let message = test_message(channel_id, user.id, &user.username);
        let payload = serde_json::to_string(&ChannelEntry::Message(message)).unwrap();
        jetstream
            .publish(subject.clone(), payload.into())
            .await
            .unwrap()
            .await
            .unwrap();
    }
}

async fn wait_for_new_sequences(
    pool: &PgPool,
    channel_id: Uuid,
    previous_max: u64,
    expected: u64,
) -> Vec<i64> {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let sequences: Vec<i64> = sqlx::query_scalar(
                "SELECT seq FROM messages WHERE channel_id = $1 AND seq > $2 ORDER BY seq",
            )
            .bind(channel_id)
            .bind(previous_max as i64)
            .fetch_all(pool)
            .await
            .unwrap();
            if sequences.len() >= expected as usize {
                return sequences;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("Timed out waiting for archived messages")
}
