mod db;
mod stream_support;

use sana::logic::archiver;
use sana::state::AppState;
use stream_support::{test_config, TestStream, TEST_STREAM_MAX_BYTES};
use sana::messages::{ChannelEntry, ChatMessage, MessageType};
use sana::db::channels::{self, Channel};
use sana::db::users;
use uuid::Uuid;
use chrono::Utc;
use crate::db::common::TestContext;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

#[test]
fn test_choose_deliver_policy_and_trim_warning() {
    let trimmed = archiver::choose_deliver_policy(177, Some(175)).unwrap();
    assert_eq!(
        trimmed.policy,
        async_nats::jetstream::consumer::DeliverPolicy::All
    );
    assert!(trimmed.may_have_trimmed_unarchived_messages);

    let contiguous = archiver::choose_deliver_policy(176, Some(175)).unwrap();
    assert_eq!(
        contiguous.policy,
        async_nats::jetstream::consumer::DeliverPolicy::ByStartSequence {
            start_sequence: 176
        }
    );
    assert!(!contiguous.may_have_trimmed_unarchived_messages);

    let no_database_messages = archiver::choose_deliver_policy(2, None).unwrap();
    assert_eq!(
        no_database_messages.policy,
        async_nats::jetstream::consumer::DeliverPolicy::All
    );
    assert!(no_database_messages.may_have_trimmed_unarchived_messages);
    assert!(archiver::choose_deliver_policy(1, Some(u64::MAX)).is_err());
}

async fn setup_app_state(db_name: &str) -> AppState {
    let ctx = TestContext::new(db_name).await;
    let config = test_config();
    let nats_client = async_nats::connect(&config.nats_url).await.unwrap();
    let jetstream = async_nats::jetstream::new(nats_client.clone());

    AppState::new(nats_client, jetstream, ctx.pool)
}

fn init_test_logging() {
    let _ = tracing_subscriber::registry()
        .with(EnvFilter::from_default_env().add_directive("sana=debug".parse().unwrap()))
        .with(tracing_subscriber::fmt::layer().with_test_writer())
        .try_init();
}

#[tokio::test]
async fn test_archiver_message_persistence() {
    init_test_logging();
    let state = setup_app_state("test_archiver_persistence").await;
    let channel_name = format!("archiver-test-{}", Uuid::new_v4());
    let durable_name = format!("test-archiver-{}", Uuid::new_v4());
    
    // 1. Create channel and user in DB
    let channel = Channel {
        id: Uuid::new_v4(),
        name: channel_name.clone(),
        is_private: false,
        created_at: Utc::now(),
    };

    let mut tx = state.db_pool.begin().await.unwrap();
    channels::insert_channel(&mut tx, &channel).await.unwrap();
    let user = users::create_user(&mut tx, &format!("user-{}", Uuid::new_v4()), "pw").await.unwrap();
    tx.commit().await.unwrap();
    
    // 2. Start archiver
    let (stream_name, subject_prefix) = create_test_stream(&state).await;
    let test_stream = TestStream::new(&state.jetstream, stream_name.clone());
    start_test_archiver(&state, durable_name, stream_name.clone(), subject_prefix.clone()).await;
    
    tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
    
    // 3. Publish message to NATS
    let msg_id = Uuid::new_v4();
    let chat_msg = ChatMessage {
        id: msg_id,
        channel_id: channel.id,
        user_id: user.id,
        user: user.username.clone(),
        timestamp: Utc::now(),
        message: "persistent message".to_string(),
        seq: None,
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };
    let entry = ChannelEntry::Message(chat_msg);
    let payload = serde_json::to_string(&entry).unwrap();
    let subject = format!("{subject_prefix}.{}", sana::nats_util::encode(&channel_name));
    
    state.jetstream.publish(subject, payload.into()).await.unwrap().await.unwrap();
    
    // 4. Wait and verify in DB
    let mut found = false;
    for _ in 0..20 {
        tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
        let mut tx = state.db_pool.begin().await.unwrap();
        let msgs = sana::db::messages::get_messages(&mut tx, channel.id, 10, None, true).await.unwrap();
        if msgs.iter().any(|m| m.id == msg_id) {
            found = true;
            break;
        }
    }
    
    assert!(found, "Message was not archived to database");
    test_stream.cleanup().await;
}

#[tokio::test]
async fn test_archiver_system_channel() {
    init_test_logging();
    let state = setup_app_state("test_archiver_system").await;
    let durable_name = format!("test-archiver-sys-{}", Uuid::new_v4());
    
    let (stream_name, subject_prefix) = create_test_stream(&state).await;
    let test_stream = TestStream::new(&state.jetstream, stream_name.clone());
    start_test_archiver(&state, durable_name, stream_name.clone(), subject_prefix.clone()).await;
    
    tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;

    let new_channel = Channel {
        id: Uuid::new_v4(),
        name: format!("nats-chan-{}", Uuid::new_v4()),
        is_private: false,
        created_at: Utc::now(),
    };
    let payload = serde_json::to_string(&new_channel).unwrap();
    
    state.jetstream.publish(format!("{subject_prefix}.system.channels"), payload.into()).await.unwrap().await.unwrap();
    
    let mut found = false;
    for _ in 0..20 {
        tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
        let mut tx = state.db_pool.begin().await.unwrap();
        if let Ok(Some(c)) = sana::db::channels::get_channel_by_name(&mut tx, &new_channel.name).await {
            if c.id == new_channel.id {
                found = true;
                break;
            }
        }
    }
    
    assert!(found, "System channel was not archived to database");
    test_stream.cleanup().await;
}

#[tokio::test]
async fn test_archiver_commits_message_when_attachment_is_already_claimed() {
    init_test_logging();
    let state = setup_app_state("test_archiver_rejected_attachment").await;
    let channel_name = format!("archiver-rejected-{}", Uuid::new_v4());
    let durable_name = format!("test-archiver-rejected-{}", Uuid::new_v4());
    let channel = Channel {
        id: Uuid::new_v4(),
        name: channel_name.clone(),
        is_private: false,
        created_at: Utc::now(),
    };

    let mut tx = state.db_pool.begin().await.unwrap();
    channels::insert_channel(&mut tx, &channel).await.unwrap();
    let user = users::create_user(&mut tx, &format!("user-{}", Uuid::new_v4()), "pw")
        .await
        .unwrap();
    let first_id = Uuid::new_v4();
    let second_id = Uuid::new_v4();
    let first_msg = archiver_chat_message(first_id, channel.id, user.id, &user.username, Vec::new());
    let attachment = sana::db::attachments::insert_attachment(
        &mut tx,
        "claimed.txt",
        "stored-claimed.txt",
        10,
        "text/plain",
        user.id,
    )
    .await
    .unwrap();
    sana::db::messages::insert_message(&mut tx, 0, &first_msg)
        .await
        .unwrap();
    let rejected = sana::db::attachments::link_attachments_to_message(
        &mut tx,
        &[attachment.id],
        first_id,
        user.id,
    )
    .await
    .unwrap();
    assert!(rejected.is_empty());
    tx.commit().await.unwrap();

    let (stream_name, subject_prefix) = create_test_stream(&state).await;
    let test_stream = TestStream::new(&state.jetstream, stream_name.clone());
    start_test_archiver(&state, durable_name, stream_name.clone(), subject_prefix.clone()).await;
    tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;

    let second_msg = archiver_chat_message(
        second_id,
        channel.id,
        user.id,
        &user.username,
        vec![attachment.clone()],
    );
    let payload = serde_json::to_string(&ChannelEntry::Message(second_msg)).unwrap();
    let subject = format!("{subject_prefix}.{}", sana::nats_util::encode(&channel_name));
    state.jetstream.publish(subject, payload.into()).await.unwrap().await.unwrap();

    let mut found = false;
    for _ in 0..20 {
        tokio::time::sleep(tokio::time::Duration::from_millis(250)).await;
        let mut tx = state.db_pool.begin().await.unwrap();
        let msgs = sana::db::messages::get_messages(&mut tx, channel.id, 10, None, true)
            .await
            .unwrap();
        if msgs.iter().any(|message| message.id == second_id) {
            found = true;
            break;
        }
    }
    assert!(found, "Message with a rejected attachment was not committed");

    let mut tx = state.db_pool.begin().await.unwrap();
    let first_linked = sana::db::attachments::get_attachment_by_id_and_uploader(
        &mut tx,
        attachment.id,
        user.id,
        first_id,
    )
    .await
    .unwrap();
    let second_linked = sana::db::attachments::get_attachment_by_id_and_uploader(
        &mut tx,
        attachment.id,
        user.id,
        second_id,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(first_linked.is_some());
    assert!(second_linked.is_none());
    test_stream.cleanup().await;
}

#[tokio::test]
async fn test_process_stream_returns_error_item() {
    let stream = futures::stream::iter(vec![Ok(1), Err("stream failed")]);
    let mut handled = Vec::new();

    let result = archiver::process_stream(stream, |message| {
        handled.push(message);
        async {}
    })
    .await;

    assert_eq!(result, Err("stream failed"));
    assert_eq!(handled, vec![1]);
}

#[tokio::test]
async fn test_transient_database_failures_are_not_acknowledged() {
    for stage in ["begin", "query", "commit"] {
        let acked = std::cell::Cell::new(false);
        let result = archiver::run_with_ack(
            || async {
                Err::<(), archiver::ArchiverError>(archiver::ArchiverError::Transient(format!(
                    "{} failed",
                    stage
                )))
            },
            |decision| {
                let acked = &acked;
                let is_ack = decision == archiver::AckDecision::Ack;
                async move {
                    if is_ack {
                        acked.set(true);
                    }
                }
            },
        )
        .await;

        assert!(matches!(result, Err(archiver::ArchiverError::Transient(_))));
        assert!(!acked.get(), "{} failure was acknowledged", stage);
    }
}

#[tokio::test]
async fn test_permanent_poison_message_is_acknowledged() {
    let acked = std::cell::Cell::new(false);
    let result = archiver::run_with_ack(
        || async {
            Err::<(), archiver::ArchiverError>(archiver::ArchiverError::Permanent(
                "invalid payload".to_string(),
            ))
        },
        |_| async {
            acked.set(true);
        },
    )
    .await;

    assert!(matches!(result, Err(archiver::ArchiverError::Permanent(_))));
    assert!(acked.get());
}

#[test]
fn test_archiver_reconnect_delay_is_two_seconds() {
    assert_eq!(archiver::RECONNECT_DELAY, std::time::Duration::from_secs(2));
}

#[tokio::test]
async fn test_process_payload_classifies_malformed_entries_as_permanent() {
    let state = setup_app_state("test_process_payload_malformed").await;

    for channel_name in ["chat", "system.channels"] {
        let result = archiver::process_payload(channel_name, "{not json", 1, &state).await;
        assert!(
            matches!(&result, Err(archiver::ArchiverError::Permanent(_))),
            "{} payload should be permanent: {:?}",
            channel_name,
            result
        );
        assert_eq!(archiver::ack_decision(&result), archiver::AckDecision::Ack);
    }
}

#[tokio::test]
async fn test_process_payload_closed_pool_is_transient() {
    let state = setup_app_state("test_process_payload_closed_pool").await;
    let message = archiver_chat_message(
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        "closed-pool",
        Vec::new(),
    );
    let payload = serde_json::to_string(&ChannelEntry::Message(message)).unwrap();
    state.db_pool.close().await;

    let result = archiver::process_payload("closed-pool", &payload, 1, &state).await;
    assert!(matches!(&result, Err(archiver::ArchiverError::Transient(_))));
    assert_eq!(archiver::ack_decision(&result), archiver::AckDecision::Redeliver);
}

#[tokio::test]
async fn test_process_payload_missing_table_is_transient() {
    let state = setup_app_state("test_process_payload_missing_table").await;
    let message = archiver_chat_message(
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        "missing-table",
        Vec::new(),
    );
    let payload = serde_json::to_string(&ChannelEntry::Message(message)).unwrap();
    sqlx::query("ALTER TABLE messages RENAME TO messages_unavailable")
        .execute(&state.db_pool)
        .await
        .unwrap();

    let result = archiver::process_payload("missing-table", &payload, 1, &state).await;
    sqlx::query("ALTER TABLE messages_unavailable RENAME TO messages")
        .execute(&state.db_pool)
        .await
        .unwrap();

    assert!(matches!(&result, Err(archiver::ArchiverError::Transient(_))));
    assert_eq!(archiver::ack_decision(&result), archiver::AckDecision::Redeliver);
}

#[tokio::test]
async fn test_process_payload_missing_join_channel_is_permanent() {
    let state = setup_app_state("test_process_payload_missing_join").await;
    let payload = serde_json::to_string(&ChannelEntry::UserJoined {
        id: Uuid::new_v4(),
        user_id: Uuid::new_v4(),
        username: "missing-channel-user".to_string(),
        timestamp: Utc::now(),
    })
    .unwrap();

    let result = archiver::process_payload("missing-channel", &payload, 1, &state).await;
    assert!(matches!(&result, Err(archiver::ArchiverError::Permanent(_))));
    assert_eq!(archiver::ack_decision(&result), archiver::AckDecision::Ack);
}

#[tokio::test]
async fn test_process_payload_nul_message_is_permanent() {
    let state = setup_app_state("test_process_payload_nul").await;
    let (channel, user) = seed_chat_fixture(&state, "nul-channel").await;
    let mut message = archiver_chat_message(
        Uuid::new_v4(),
        channel.id,
        user.id,
        &user.username,
        Vec::new(),
    );
    message.message = "bad \0 character".to_string();
    let payload = serde_json::to_string(&ChannelEntry::Message(message)).unwrap();

    let result = archiver::process_payload(&channel.name, &payload, 100, &state).await;
    assert!(matches!(&result, Err(archiver::ArchiverError::Permanent(_))));
    assert_eq!(archiver::ack_decision(&result), archiver::AckDecision::Ack);
}

#[tokio::test]
async fn test_process_payload_duplicate_sequence_is_permanent() {
    let state = setup_app_state("test_process_payload_duplicate_seq").await;
    let (channel, user) = seed_chat_fixture(&state, "duplicate-seq").await;
    let first = archiver_chat_message(
        Uuid::new_v4(),
        channel.id,
        user.id,
        &user.username,
        Vec::new(),
    );
    let mut tx = state.db_pool.begin().await.unwrap();
    sana::db::messages::insert_message(&mut tx, 200, &first)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let second = archiver_chat_message(
        Uuid::new_v4(),
        channel.id,
        user.id,
        &user.username,
        Vec::new(),
    );
    let payload = serde_json::to_string(&ChannelEntry::Message(second)).unwrap();

    let result = archiver::process_payload(&channel.name, &payload, 200, &state).await;
    assert!(matches!(&result, Err(archiver::ArchiverError::Permanent(_))));
    assert_eq!(archiver::ack_decision(&result), archiver::AckDecision::Ack);
}

#[tokio::test]
async fn test_process_payload_unknown_read_marker_is_retryable() {
    let state = setup_app_state("test_process_payload_unknown_marker").await;
    let (channel, user) = seed_chat_fixture(&state, "unknown-marker").await;
    let payload = read_marker_payload(user.id, Uuid::new_v4());

    let result = archiver::process_payload(&channel.name, &payload, 201, &state).await;
    assert!(matches!(&result, Err(archiver::ArchiverError::MessageNotFound)));
    assert_eq!(archiver::ack_decision(&result), archiver::AckDecision::Nak);
    assert_eq!(
        archiver::READ_MARKER_RETRY_DELAYS,
        [
            std::time::Duration::from_millis(250),
            std::time::Duration::from_millis(500),
            std::time::Duration::from_secs(1),
            std::time::Duration::from_secs(2),
        ]
    );
}

#[tokio::test]
async fn test_orphan_message_with_attachments_is_acked_without_further_queries() {
    let state = setup_app_state("test_process_payload_orphan").await;
    sqlx::query("DROP TABLE attachments CASCADE")
        .execute(&state.db_pool)
        .await
        .unwrap();
    let message = archiver_chat_message(
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        "orphan",
        vec![sana::messages::AttachmentMeta {
            id: Uuid::new_v4(),
            original_filename: "orphan.txt".to_string(),
            file_size: 10,
            mime_type: "text/plain".to_string(),
        }],
    );
    let payload = serde_json::to_string(&ChannelEntry::Message(message)).unwrap();

    let result = archiver::process_payload("orphan-channel", &payload, 202, &state).await;
    assert!(result.is_ok(), "orphan should be skipped without another query: {:?}", result);
    assert_eq!(archiver::ack_decision(&result), archiver::AckDecision::Ack);
}

#[tokio::test]
async fn test_read_marker_newer_then_older_does_not_move_backwards() {
    let state = setup_app_state("test_read_marker_newer_first").await;
    let (channel, user, older, newer) = seed_read_marker_fixture(&state, "newer-first").await;

    let newer_result = archiver::process_payload(
        &channel.name,
        &read_marker_payload(user.id, newer.id),
        302,
        &state,
    )
    .await;
    assert!(newer_result.is_ok());
    let older_result = archiver::process_payload(
        &channel.name,
        &read_marker_payload(user.id, older.id),
        303,
        &state,
    )
    .await;
    assert!(older_result.is_ok());

    assert_eq!(last_read_id(&state, channel.id, user.id).await, Some(newer.id));
}

#[tokio::test]
async fn test_read_marker_older_then_newer_moves_forward() {
    let state = setup_app_state("test_read_marker_older_first").await;
    let (channel, user, older, newer) = seed_read_marker_fixture(&state, "older-first").await;

    let older_result = archiver::process_payload(
        &channel.name,
        &read_marker_payload(user.id, older.id),
        304,
        &state,
    )
    .await;
    assert!(older_result.is_ok());
    let newer_result = archiver::process_payload(
        &channel.name,
        &read_marker_payload(user.id, newer.id),
        305,
        &state,
    )
    .await;
    assert!(newer_result.is_ok());

    assert_eq!(last_read_id(&state, channel.id, user.id).await, Some(newer.id));
}

#[tokio::test]
async fn test_bad_read_marker_is_acked_and_following_message_is_archived() {
    let state = setup_app_state("test_archiver_nats_ack").await;
    let channel_name = format!("nats-ack-{}", Uuid::new_v4());
    let (channel, user) = seed_chat_fixture(&state, &channel_name).await;
    let durable_name = format!("test-archiver-ack-{}", Uuid::new_v4());
    let (stream_name, subject_prefix) = create_test_stream(&state).await;
    let test_stream = TestStream::new(&state.jetstream, stream_name.clone());
    let subject = format!("{subject_prefix}.{}", sana::nats_util::encode(&channel_name));
    let stream = state.jetstream.get_stream(&stream_name).await.unwrap();
    stream
        .get_or_create_consumer(
            &durable_name,
            async_nats::jetstream::consumer::pull::Config {
                durable_name: Some(durable_name.clone()),
                deliver_policy: async_nats::jetstream::consumer::DeliverPolicy::New,
                filter_subject: subject.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    start_test_archiver(&state, durable_name.clone(), stream_name.clone(), subject_prefix.clone()).await;

    let bad_payload = read_marker_payload(user.id, Uuid::new_v4());
    let good_message = archiver_chat_message(
        Uuid::new_v4(),
        channel.id,
        user.id,
        &user.username,
        Vec::new(),
    );
    let good_id = good_message.id;
    let good_payload = serde_json::to_string(&ChannelEntry::Message(good_message)).unwrap();
    state
        .jetstream
        .publish(subject.clone(), bad_payload.into())
        .await
        .unwrap()
        .await
        .unwrap();
    state
        .jetstream
        .publish(subject, good_payload.into())
        .await
        .unwrap()
        .await
        .unwrap();

    let mut archived = false;
    let mut pending = 1;
    for _ in 0..50 {
        let mut tx = state.db_pool.begin().await.unwrap();
        let messages_in_db = sana::db::messages::get_messages(&mut tx, channel.id, 10, None, true)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        archived = messages_in_db.iter().any(|message| message.id == good_id);
        pending = stream.consumer_info(&durable_name).await.unwrap().num_ack_pending;
        if archived && pending == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(archived, "following valid message was not archived");
    assert_eq!(pending, 0, "bad and good messages should both be acknowledged");
    test_stream.cleanup().await;
}

#[tokio::test]
async fn test_read_marker_retries_across_two_archivers_on_one_durable_consumer() {
    let state = setup_app_state("test_read_marker_two_archivers").await;
    let channel_name = format!("nats-retry-{}", Uuid::new_v4());
    let (channel, user) = seed_chat_fixture(&state, &channel_name).await;
    let durable_name = format!("test-archiver-retry-{}", Uuid::new_v4());
    let (stream_name, subject_prefix) = create_test_stream(&state).await;
    let test_stream = TestStream::new(&state.jetstream, stream_name.clone());
    let subject = format!("{subject_prefix}.{}", sana::nats_util::encode(&channel_name));
    let stream = state.jetstream.get_stream(&stream_name).await.unwrap();
    stream
        .get_or_create_consumer(
            &durable_name,
            async_nats::jetstream::consumer::pull::Config {
                durable_name: Some(durable_name.clone()),
                deliver_policy: async_nats::jetstream::consumer::DeliverPolicy::New,
                filter_subject: subject.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    for _ in 0..2 {
        archiver::start_with_durable_and_stream(
            state.clone(),
            durable_name.clone(),
            stream_name.clone(),
            subject_prefix.clone(),
            &test_config(),
        )
        .await;
    }

    let marker_published_at = tokio::time::Instant::now();
    let target_id = Uuid::new_v4();
    let marker = read_marker_payload(user.id, target_id);
    state
        .jetstream
        .publish(subject, marker.into())
        .await
        .unwrap()
        .await
        .unwrap();

    let mut redelivered = false;
    for _ in 0..100 {
        let info = stream.consumer_info(&durable_name).await.unwrap();
        if info.num_redelivered > 0 {
            redelivered = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(redelivered, "unknown read marker was not retried");

    let archive_at = marker_published_at + std::time::Duration::from_secs(1);
    if tokio::time::Instant::now() < archive_at {
        tokio::time::sleep_until(archive_at).await;
    }
    let message = archiver_chat_message(target_id, channel.id, user.id, &user.username, Vec::new());
    sqlx::query(
        "INSERT INTO messages (id, channel_id, user_id, seq, content, created_at, msg_type) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(message.id)
    .bind(message.channel_id)
    .bind(message.user_id)
    .bind(900i64)
    .bind(&message.message)
    .bind(message.timestamp)
    .bind(&message.msg_type)
    .execute(&state.db_pool)
    .await
    .unwrap();

    let mut last_read = None;
    let mut pending = 1;
    for _ in 0..100 {
        last_read = last_read_id(&state, channel.id, user.id).await;
        pending = stream.consumer_info(&durable_name).await.unwrap().num_ack_pending;
        if last_read == Some(target_id) && pending == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(last_read, Some(target_id));
    assert_eq!(pending, 0);
    test_stream.cleanup().await;
}

#[tokio::test]
async fn test_unknown_read_marker_is_acked_after_five_deliveries() {
    let state = setup_app_state("test_read_marker_delivery_cap").await;
    let channel_name = format!("nats-cap-{}", Uuid::new_v4());
    let (channel, user) = seed_chat_fixture(&state, &channel_name).await;
    let durable_name = format!("test-archiver-cap-{}", Uuid::new_v4());
    let (stream_name, subject_prefix) = create_test_stream(&state).await;
    let test_stream = TestStream::new(&state.jetstream, stream_name.clone());
    let subject = format!("{subject_prefix}.{}", sana::nats_util::encode(&channel_name));
    let stream = state.jetstream.get_stream(&stream_name).await.unwrap();
    stream
        .get_or_create_consumer(
            &durable_name,
            async_nats::jetstream::consumer::pull::Config {
                durable_name: Some(durable_name.clone()),
                deliver_policy: async_nats::jetstream::consumer::DeliverPolicy::New,
                filter_subject: subject.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    start_test_archiver(
        &state,
        durable_name.clone(),
        stream_name.clone(),
        subject_prefix.clone(),
    )
    .await;
    let marker = read_marker_payload(user.id, Uuid::new_v4());
    state
        .jetstream
        .publish(subject, marker.into())
        .await
        .unwrap()
        .await
        .unwrap();

    let mut info = stream.consumer_info(&durable_name).await.unwrap();
    for _ in 0..200 {
        info = stream.consumer_info(&durable_name).await.unwrap();
        if info.num_ack_pending == 0 && info.delivered.consumer_sequence >= 5 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(info.num_ack_pending, 0, "marker was not acknowledged: {info:?}");
    assert!(
        info.delivered.consumer_sequence >= 5,
        "marker did not reach five deliveries: {info:?}"
    );
    assert_eq!(last_read_id(&state, channel.id, user.id).await, None);
    test_stream.cleanup().await;
}

async fn create_test_stream(state: &AppState) -> (String, String) {
    let stream_name = format!("test-stream-{}", Uuid::new_v4());
    let subject_prefix = format!("test-{}", Uuid::new_v4());
    state
        .jetstream
        .get_or_create_stream(async_nats::jetstream::stream::Config {
            name: stream_name.clone(),
            subjects: vec![format!("{subject_prefix}.>")],
            max_bytes: TEST_STREAM_MAX_BYTES,
            ..Default::default()
        })
        .await
        .unwrap();
    (stream_name, subject_prefix)
}

async fn start_test_archiver(
    state: &AppState,
    durable_name: String,
    stream_name: String,
    subject_prefix: String,
) {
    archiver::start_with_durable_and_stream(
        state.clone(),
        durable_name,
        stream_name,
        subject_prefix,
        &test_config(),
    )
    .await;
}

fn archiver_chat_message(
    id: Uuid,
    channel_id: Uuid,
    user_id: Uuid,
    username: &str,
    attachments: Vec<sana::messages::AttachmentMeta>,
) -> ChatMessage {
    ChatMessage {
        id,
        channel_id,
        user_id,
        user: username.to_string(),
        timestamp: Utc::now(),
        message: "archiver attachment test".to_string(),
        seq: None,
        msg_type: MessageType::Chat,
        attachments,
    }
}

async fn seed_chat_fixture(state: &AppState, channel_name: &str) -> (Channel, users::User) {
    let channel = Channel {
        id: Uuid::new_v4(),
        name: channel_name.to_string(),
        is_private: false,
        created_at: Utc::now(),
    };
    let mut tx = state.db_pool.begin().await.unwrap();
    channels::insert_channel(&mut tx, &channel).await.unwrap();
    let user = users::create_user(
        &mut tx,
        &format!("user-{}", Uuid::new_v4()),
        "pw",
    )
    .await
    .unwrap();
    channels::join_channel(&mut tx, user.id, channel.id)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    (channel, user)
}

fn read_marker_payload(user_id: Uuid, message_id: Uuid) -> String {
    serde_json::to_string(&ChannelEntry::ReadMarker {
        user_id,
        message_id,
    })
    .unwrap()
}

async fn seed_read_marker_fixture(
    state: &AppState,
    channel_name: &str,
) -> (Channel, users::User, ChatMessage, ChatMessage) {
    let (channel, user) = seed_chat_fixture(state, channel_name).await;
    let older = archiver_chat_message(
        Uuid::new_v4(),
        channel.id,
        user.id,
        &user.username,
        Vec::new(),
    );
    let newer = archiver_chat_message(
        Uuid::new_v4(),
        channel.id,
        user.id,
        &user.username,
        Vec::new(),
    );
    let mut tx = state.db_pool.begin().await.unwrap();
    sana::db::messages::insert_message(&mut tx, 300, &older)
        .await
        .unwrap();
    sana::db::messages::insert_message(&mut tx, 301, &newer)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    (channel, user, older, newer)
}

async fn last_read_id(state: &AppState, channel_id: Uuid, user_id: Uuid) -> Option<Uuid> {
    let mut tx = state.db_pool.begin().await.unwrap();
    let result = sana::db::messages::get_last_message_read(&mut tx, channel_id, user_id)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    result
}
