use sana::db;
use sana::messages::{ChatMessage, MessageType};
use chrono::Utc;
use uuid::Uuid;
use sqlx::PgPool;
use crate::db::common::{TestContext, create_test_user, create_test_channel};

#[tokio::test]
async fn test_update_last_message_read() {
    let ctx = TestContext::new("sana_test_read_marker").await;
    let pool = &ctx.pool;

    let (user_id, channel_id, message_id) = setup_user_channel_and_message(pool).await;

    let mut tx = pool.begin().await.expect("Failed to start transaction");
    db::messages::update_last_message_read(&mut tx, channel_id, user_id, message_id).await.expect("Failed to update read marker");
    tx.commit().await.expect("Failed to commit transaction");

    let (last_read,): (Uuid,) = sqlx::query_as("SELECT last_message_read FROM user_channels WHERE user_id = $1 AND channel_id = $2")
        .bind(user_id)
        .bind(channel_id)
        .fetch_one(pool)
        .await
        .expect("Failed to fetch read marker");
    
    assert_eq!(last_read, message_id);
}

#[tokio::test]
async fn test_db_migrations_and_connection() {
    let ctx = TestContext::new("sana_test_db_migration").await;
    
    let is_connected = db::check_connection(&ctx.pool).await.expect("Failed to check connection");
    assert!(is_connected);

    let table_exists: (bool,) = sqlx::query_as(
        "SELECT EXISTS (SELECT FROM information_schema.tables WHERE table_name = 'messages')"
    )
    .fetch_one(&ctx.pool)
    .await
    .expect("Failed to query information_schema");
    
    assert!(table_exists.0, "The 'messages' table should exist after migrations");
}

#[tokio::test]
async fn test_message_insertion() {
    let ctx = TestContext::new("sana_test_msg_insertion").await;
    let pool = &ctx.pool;

    let user = create_test_user(pool, "msg_user").await;
    let channel = create_test_channel(pool, "msg_channel").await;

    let msg = ChatMessage {
        id: Uuid::new_v4(),
        channel_id: channel.id,
        user_id: user.id,
        user: user.username,
        timestamp: Utc::now(),
        message: "Hello world".to_string(),
        seq: Some(10),
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };

    let mut tx = pool.begin().await.expect("Failed to start transaction");
    db::messages::insert_message(&mut tx, 10, &msg).await.expect("Failed to insert message");
    tx.commit().await.expect("Failed to commit transaction");

    let count: (i64,) = sqlx::query_as("SELECT count(*) FROM messages")
        .fetch_one(pool)
        .await
        .expect("Failed to count messages");
    assert_eq!(count.0, 1);
}

#[tokio::test]
async fn test_message_insertion_idempotency() {
    let ctx = TestContext::new("sana_test_msg_idempotency").await;
    let pool = &ctx.pool;

    let user = create_test_user(pool, "idemp_user").await;
    let channel = create_test_channel(pool, "idemp_channel").await;

    let msg = ChatMessage {
        id: Uuid::new_v4(),
        channel_id: channel.id,
        user_id: user.id,
        user: user.username,
        timestamp: Utc::now(),
        message: "Hello world".to_string(),
        seq: Some(20),
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };

    // Insert twice
    let mut tx1 = pool.begin().await.expect("Failed to start tx1");
    db::messages::insert_message(&mut tx1, 20, &msg).await.expect("Failed insert 1");
    tx1.commit().await.expect("Failed commit 1");

    let mut tx2 = pool.begin().await.expect("Failed to start tx2");
    db::messages::insert_message(&mut tx2, 20, &msg).await.expect("Failed insert 2 (idempotency)");
    tx2.commit().await.expect("Failed commit 2");

    let count: (i64,) = sqlx::query_as("SELECT count(*) FROM messages")
        .fetch_one(pool)
        .await
        .expect("Failed to count messages");
    assert_eq!(count.0, 1, "Duplicate insertion should be ignored due to idempotency");
}

#[tokio::test]
async fn test_update_last_message_read_is_monotonic() {
    let ctx = TestContext::new("sana_test_read_marker_monotonic").await;
    let (user_id, channel_id, older_id) = setup_user_channel_and_message(&ctx.pool).await;
    let newer_id = insert_message_with_seq(&ctx.pool, user_id, channel_id, "test_user", 2).await;

    for (first_id, second_id) in [(newer_id, older_id), (older_id, newer_id)] {
        sqlx::query("UPDATE user_channels SET last_message_read = NULL WHERE user_id = $1 AND channel_id = $2")
            .bind(user_id)
            .bind(channel_id)
            .execute(&ctx.pool)
            .await
            .unwrap();
        let mut tx = ctx.pool.begin().await.unwrap();
        db::messages::update_last_message_read(&mut tx, channel_id, user_id, first_id)
            .await
            .unwrap();
        db::messages::update_last_message_read(&mut tx, channel_id, user_id, second_id)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        assert_eq!(read_marker(&ctx.pool, channel_id, user_id).await, newer_id);
    }
}

#[tokio::test]
async fn test_update_last_message_read_by_name_is_monotonic() {
    let ctx = TestContext::new("sana_test_read_marker_by_name_monotonic").await;
    let (user_id, channel_id, older_id) = setup_user_channel_and_message(&ctx.pool).await;
    let newer_id = insert_message_with_seq(&ctx.pool, user_id, channel_id, "test_user", 2).await;

    for (first_id, second_id) in [(newer_id, older_id), (older_id, newer_id)] {
        sqlx::query("UPDATE user_channels SET last_message_read = NULL WHERE user_id = $1 AND channel_id = $2")
            .bind(user_id)
            .bind(channel_id)
            .execute(&ctx.pool)
            .await
            .unwrap();
        let mut tx = ctx.pool.begin().await.unwrap();
        db::messages::update_last_message_read_by_name(&mut tx, "test_channel", user_id, first_id)
            .await
            .unwrap();
        db::messages::update_last_message_read_by_name(&mut tx, "test_channel", user_id, second_id)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        assert_eq!(read_marker(&ctx.pool, channel_id, user_id).await, newer_id);
    }
}

#[tokio::test]
async fn test_read_marker_unknown_message_remains_an_error() {
    let ctx = TestContext::new("sana_test_read_marker_unknown").await;
    let (user_id, channel_id, _) = setup_user_channel_and_message(&ctx.pool).await;
    let unknown_id = Uuid::new_v4();

    let mut tx = ctx.pool.begin().await.unwrap();
    let by_id = db::messages::update_last_message_read(&mut tx, channel_id, user_id, unknown_id).await;
    assert!(by_id.is_err(), "unknown message ID must not become a no-op");
    tx.rollback().await.unwrap();

    let mut tx = ctx.pool.begin().await.unwrap();
    let by_name = db::messages::update_last_message_read_by_name(&mut tx, "test_channel", user_id, unknown_id).await;
    assert!(by_name.is_err(), "unknown message ID must not become a no-op");
    tx.rollback().await.unwrap();
}

async fn setup_user_channel_and_message(pool: &PgPool) -> (Uuid, Uuid, Uuid) {
    let user = create_test_user(pool, "test_user").await;
    let channel = create_test_channel(pool, "test_channel").await;
    
    let mut tx = pool.begin().await.unwrap();
    db::channels::join_channel(&mut tx, user.id, channel.id).await.unwrap();
    
    let msg = ChatMessage {
        id: Uuid::new_v4(),
        channel_id: channel.id,
        user_id: user.id,
        user: user.username.clone(),
        timestamp: Utc::now(),
        message: "Test message".to_string(),
        seq: Some(1),
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };
    db::messages::insert_message(&mut tx, 1, &msg).await.unwrap();
    tx.commit().await.unwrap();
    
    (user.id, channel.id, msg.id)
}

async fn insert_message_with_seq(
    pool: &PgPool,
    user_id: Uuid,
    channel_id: Uuid,
    username: &str,
    seq: u64,
) -> Uuid {
    let message = ChatMessage {
        id: Uuid::new_v4(),
        channel_id,
        user_id,
        user: username.to_string(),
        timestamp: Utc::now(),
        message: format!("message {}", seq),
        seq: Some(seq),
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };
    let id = message.id;
    let mut tx = pool.begin().await.unwrap();
    db::messages::insert_message(&mut tx, seq, &message).await.unwrap();
    tx.commit().await.unwrap();
    id
}

async fn read_marker(pool: &PgPool, channel_id: Uuid, user_id: Uuid) -> Uuid {
    let (last_read,): (Uuid,) = sqlx::query_as(
        "SELECT last_message_read FROM user_channels WHERE user_id = $1 AND channel_id = $2",
    )
    .bind(user_id)
    .bind(channel_id)
    .fetch_one(pool)
    .await
    .unwrap();
    last_read
}
