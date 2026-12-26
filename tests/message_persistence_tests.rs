use sana::router::create_router;
use sana::state::{AppState, CombinedState};
use stream_support::{test_config, TestStream, TEST_STREAM_MAX_BYTES};
use sana::db;
use sana::logic::archiver;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use tower::ServiceExt;
use serde_json::Value;
use axum_extra::extract::cookie::Key;
use uuid::Uuid;
use futures::StreamExt;

mod stream_support;

#[path = "db/common.rs"]
mod common;
use common::{TestContext, create_test_user, create_test_channel, join_test_channel};

async fn setup_app(ctx: &TestContext, key: Key) -> (axum::Router, AppState, String, String) {
    let config = test_config();
    let nats_client = async_nats::connect(&config.nats_url).await.unwrap();
    let jetstream = async_nats::jetstream::new(nats_client.clone());
    let stream_name = format!("test-stream-{}", Uuid::new_v4());
    let subject_prefix = format!("test-{}", Uuid::new_v4());
    let _ = jetstream.get_or_create_stream(async_nats::jetstream::stream::Config {
        name: stream_name.clone(),
        subjects: vec![format!("{subject_prefix}.>")],
        max_bytes: TEST_STREAM_MAX_BYTES,
        ..Default::default()
    }).await.unwrap();

    let app_state = AppState::new(nats_client, jetstream, ctx.pool.clone());
    app_state.load_channels_from_db().await.unwrap();

    let combined_state = CombinedState {
        app: app_state.clone(),
        cookie_key: key,
        config,
    };

    let durable_name = format!("test-archiver-{}", Uuid::new_v4());
    archiver::start_with_durable_and_stream(
        app_state.clone(),
        durable_name,
        stream_name.clone(),
        subject_prefix.clone(),
        &test_config(),
    )
    .await;

    (create_router(combined_state), app_state, stream_name, subject_prefix)
}

async fn auth_header(pool: &sqlx::PgPool, user_id: Uuid, key: Key) -> String {
    let session_id = common::create_test_session(pool, user_id).await;
    common::make_session_cookie(&key, session_id)
}

#[tokio::test]
async fn test_message_persistence_to_db() {
    let ctx = TestContext::new("persistence_test").await;
    let key = Key::generate();
    let (app, state, stream_name, subject_prefix) = setup_app(&ctx, key.clone()).await;
    let test_stream = TestStream::new(&state.jetstream, stream_name.clone());

    let user = create_test_user(&ctx.pool, "p_user").await;
    let channel = create_test_channel(&ctx.pool, "p_chan").await;
    join_test_channel(&ctx.pool, user.id, channel.id).await;
    let cookie = auth_header(&ctx.pool, user.id, key).await;

    // 1. Publish a message to NATS via the logic function
    let subject = format!("{subject_prefix}.{}", sana::nats_util::encode(&channel.name));
    let _ = sana::logic::ws_logic::process_and_publish_message(
        subject,
        "Persistent Message".to_string(),
        None, // random message ID
        user.id,
        &user.username,
        &channel.name,
        &state
    ).await;

    // 2. Wait for archiver to process (it's async background task)
    // We'll poll the DB for a bit - increased for CI stability
    let mut persisted = false;
    for _ in 0..50 {
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        let mut tx = ctx.pool.begin().await.unwrap();
        let msgs = db::messages::get_messages(&mut tx, channel.id, 10, None, false).await.unwrap();
        if msgs.iter().any(|m| m.message == "Persistent Message") {
            persisted = true;
            break;
        }
    }
    
    assert!(persisted, "Message should be persisted to database by archiver");

    // 3. Query via REST API
    let response: Response = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/channels/{}/messages?limit=10", channel.id))
                .header("Cookie", cookie)
                .body(axum::body::Body::empty())
                .unwrap()
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let messages: Value = serde_json::from_slice(&body).unwrap();
    
    assert!(messages.as_array().unwrap().iter().any(|m| m["message"] == "Persistent Message"),
            "REST API should return the persistent message");
    test_stream.cleanup().await;
}

#[tokio::test]
async fn test_attachment_lookup_database_error_aborts_persistence() {
    let ctx = TestContext::new("persistence_lookup_error").await;
    let user = create_test_user(&ctx.pool, "p_error_user").await;
    let channel = create_test_channel(&ctx.pool, "p_error_chan").await;
    join_test_channel(&ctx.pool, user.id, channel.id).await;
    let (_app, state, stream_name, subject_prefix) = setup_app(&ctx, Key::generate()).await;
    let test_stream = TestStream::new(&state.jetstream, stream_name.clone());
    state.load_channels_from_db().await.unwrap();

    sqlx::query("DROP TABLE attachments")
        .execute(&ctx.pool)
        .await
        .unwrap();
    let body = serde_json::json!({
        "message": "must not persist",
        "attachment_ids": [Uuid::new_v4()],
    })
    .to_string();
    let subject = format!("{subject_prefix}.{}", sana::nats_util::encode(&channel.name));
    let mut sub = state.nats_client.subscribe(subject.clone()).await.unwrap();
    let result = sana::logic::ws_logic::process_and_publish_message(
        subject,
        body,
        None,
        user.id,
        &user.username,
        &channel.name,
        &state,
    )
    .await;

    assert!(matches!(
        result,
        Err(sana::logic::ws_logic::WsError::DatabaseError(_))
    ));
    let message_count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM messages WHERE channel_id = $1")
        .bind(channel.id)
        .fetch_one(&ctx.pool)
        .await
        .unwrap();
    assert_eq!(message_count, 0);
    let published = tokio::time::timeout(tokio::time::Duration::from_millis(250), sub.next()).await;
    assert!(published.is_err(), "Database lookup failure must not publish to NATS");
    test_stream.cleanup().await;
}
