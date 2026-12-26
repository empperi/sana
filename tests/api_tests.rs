use sana::router::create_router;
use sana::state::{AppState, CombinedState};
use sana::config::Config;
use sana::db;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use tower::ServiceExt;
use serde_json::Value;
use axum_extra::extract::cookie::Key;
use uuid::Uuid;
use chrono::{Utc, Duration};

#[path = "db/common.rs"]
mod common;
use common::TestContext;

#[tokio::test]
async fn test_get_channels_unauthorized() {
    let ctx = TestContext::new("sana_test_api_unauth").await;
    let config = Config::load(None).unwrap();
    let nats_client = async_nats::connect(&config.nats_url).await.unwrap();
    let jetstream = async_nats::jetstream::new(nats_client.clone());
    
    let app_state = AppState::new(nats_client, jetstream, ctx.pool.clone());
    let combined_state = CombinedState {
        app: app_state,
        cookie_key: Key::generate(),
        config,
    };
    let app = create_router(combined_state);

    let response: Response = app
        .oneshot(Request::builder().uri("/api/channels").body(axum::body::Body::empty()).unwrap())
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_get_channels_authorized() {
    let ctx = TestContext::new("sana_test_api_auth").await;
    let config = Config::load(None).unwrap();
    let nats_client = async_nats::connect(&config.nats_url).await.unwrap();
    let jetstream = async_nats::jetstream::new(nats_client.clone());
    
    let key = Key::generate();
    let app_state = AppState::new(nats_client, jetstream, ctx.pool.clone());
    let combined_state = CombinedState {
        app: app_state,
        cookie_key: key.clone(),
        config,
    };
    let app = create_router(combined_state);

    // 1. Create a user in DB
    let mut tx = ctx.pool.begin().await.unwrap();
    let user = db::users::create_user(&mut tx, "api_user", "pass").await.unwrap();
    tx.commit().await.unwrap();

    // 2. Create a session and signed cookie
    let session_id = common::create_test_session(&ctx.pool, user.id).await;
    let cookie_header = common::make_session_cookie(&key, session_id);

    let response: Response = app
        .oneshot(
            Request::builder()
                .uri("/api/channels")
                .header("Cookie", cookie_header)
                .body(axum::body::Body::empty())
                .unwrap()
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let channels: Value = serde_json::from_slice(&body).unwrap();
    assert!(channels.is_array());
}

#[tokio::test]
async fn test_search_unjoined_channels() {
    let ctx = TestContext::new("sana_test_api_search").await;
    let config = Config::load(None).unwrap();
    let nats_client = async_nats::connect(&config.nats_url).await.unwrap();
    let jetstream = async_nats::jetstream::new(nats_client.clone());
    
    let key = Key::generate();
    let app_state = AppState::new(nats_client, jetstream, ctx.pool.clone());
    let combined_state = CombinedState {
        app: app_state,
        cookie_key: key.clone(),
        config,
    };
    let app = create_router(combined_state);

    let mut tx = ctx.pool.begin().await.unwrap();
    let user = db::users::create_user(&mut tx, "search_user", "pass").await.unwrap();
    let _c1 = db::channels::Channel { id: Uuid::new_v4(), name: "find-me".to_string(), is_private: false, created_at: Utc::now() };
    db::channels::insert_channel(&mut tx, &_c1).await.unwrap();
    tx.commit().await.unwrap();

    let session_id = common::create_test_session(&ctx.pool, user.id).await;
    let cookie_header = common::make_session_cookie(&key, session_id);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/channels/unjoined?q=find")
                .header("Cookie", cookie_header)
                .body(axum::body::Body::empty())
                .unwrap()
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let channels: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(channels.as_array().unwrap().len(), 1);
    assert_eq!(channels[0]["name"], "find-me");
}

#[tokio::test]
async fn test_join_channel_api() {
    let ctx = TestContext::new("sana_test_api_join").await;
    let config = Config::load(None).unwrap();
    let nats_client = async_nats::connect(&config.nats_url).await.unwrap();
    let jetstream = async_nats::jetstream::new(nats_client.clone());
    
    let key = Key::generate();
    let app_state = AppState::new(nats_client, jetstream, ctx.pool.clone());
    let combined_state = CombinedState {
        app: app_state,
        cookie_key: key.clone(),
        config,
    };
    let app = create_router(combined_state);

    let mut tx = ctx.pool.begin().await.unwrap();
    let user = db::users::create_user(&mut tx, "join_user", "pass").await.unwrap();
    let c1 = db::channels::Channel { id: Uuid::new_v4(), name: "join-me".to_string(), is_private: false, created_at: Utc::now() };
    db::channels::insert_channel(&mut tx, &c1).await.unwrap();
    tx.commit().await.unwrap();

    let session_id = common::create_test_session(&ctx.pool, user.id).await;
    let cookie_header = common::make_session_cookie(&key, session_id);

    let join_payload = serde_json::json!({
        "channel_id": c1.id
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/channels/join")
                .header("Cookie", cookie_header)
                .header("Content-Type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&join_payload).unwrap()))
                .unwrap()
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    // Verify in DB
    let joined = db::channels::get_user_channels(&ctx.pool, user.id).await.unwrap();
    assert!(joined.iter().any(|c| c.id == c1.id));
}

#[tokio::test]
async fn test_create_channel_api() {
    let ctx = TestContext::new("sana_test_api_create").await;
    let config = Config::load(None).unwrap();
    let nats_client = async_nats::connect(&config.nats_url).await.unwrap();
    let jetstream = async_nats::jetstream::new(nats_client.clone());
    
    let key = Key::generate();
    let app_state = AppState::new(nats_client, jetstream, ctx.pool.clone());
    let combined_state = CombinedState {
        app: app_state,
        cookie_key: key.clone(),
        config,
    };
    let app = create_router(combined_state);

    let mut tx = ctx.pool.begin().await.unwrap();
    let user = db::users::create_user(&mut tx, "creator", "pass").await.unwrap();
    tx.commit().await.unwrap();

    let session_id = common::create_test_session(&ctx.pool, user.id).await;
    let cookie_header = common::make_session_cookie(&key, session_id);

    let create_payload = serde_json::json!({
        "name": "brand-new-channel"
    });

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/channels")
                .header("Cookie", cookie_header)
                .header("Content-Type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&create_payload).unwrap()))
                .unwrap()
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);

    // Verify channel exists AND user has joined
    let joined = db::channels::get_user_channels(&ctx.pool, user.id).await.unwrap();
    assert!(joined.iter().any(|c| c.name == "brand-new-channel"), "Creator should be automatically joined to the channel");
}

#[tokio::test]
async fn test_health_endpoint() {
    let ctx = TestContext::new("sana_test_api_health").await;
    let config = Config::load(None).unwrap();
    let nats_client = async_nats::connect(&config.nats_url).await.unwrap();
    let jetstream = async_nats::jetstream::new(nats_client.clone());

    let app_state = AppState::new(nats_client, jetstream, ctx.pool.clone());
    let combined_state = CombinedState {
        app: app_state,
        cookie_key: Key::generate(),
        config,
    };
    let app = create_router(combined_state);

    let response: Response = app
        .oneshot(Request::builder().uri("/health").body(axum::body::Body::empty()).unwrap())
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body, "OK");
}

#[tokio::test]
async fn test_logout_then_replay_returns_401() {
    let ctx = TestContext::new("sana_test_logout_replay").await;
    common::seed_general_channel(&ctx.pool).await;
    let config = Config::load(None).unwrap();
    let nats_client = async_nats::connect(&config.nats_url).await.unwrap();
    let jetstream = async_nats::jetstream::new(nats_client.clone());
    let key = Key::generate();

    let app_state = AppState::new(nats_client, jetstream, ctx.pool.clone());
    let combined_state = CombinedState {
        app: app_state,
        cookie_key: key.clone(),
        config,
    };
    let app = create_router(combined_state);

    // Register user
    let reg_payload = serde_json::json!({
        "username": "logout_replay_user",
        "password": "password123"
    });

    let resp = app.clone().oneshot(
        Request::builder()
            .method("POST")
            .uri("/api/auth/register")
            .header("Content-Type", "application/json")
            .body(axum::body::Body::from(serde_json::to_vec(&reg_payload).unwrap()))
            .unwrap()
    ).await.unwrap();

    let cookie_header = resp.headers().get("Set-Cookie").unwrap().to_str().unwrap().to_string();

    // Verify /api/auth/me works before logout
    let me_resp = app.clone().oneshot(
        Request::builder()
            .uri("/api/auth/me")
            .header("Cookie", &cookie_header)
            .body(axum::body::Body::empty())
            .unwrap()
    ).await.unwrap();
    assert_eq!(me_resp.status(), StatusCode::OK);

    // Call logout
    let logout_resp = app.clone().oneshot(
        Request::builder()
            .method("POST")
            .uri("/api/auth/logout")
            .header("Cookie", &cookie_header)
            .body(axum::body::Body::empty())
            .unwrap()
    ).await.unwrap();
    assert_eq!(logout_resp.status(), StatusCode::OK);

    // Replay old cookie to /api/auth/me — must yield 401
    let replay_resp = app.clone().oneshot(
        Request::builder()
            .uri("/api/auth/me")
            .header("Cookie", &cookie_header)
            .body(axum::body::Body::empty())
            .unwrap()
    ).await.unwrap();
    assert_eq!(replay_resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_expired_session_returns_401() {
    let ctx = TestContext::new("sana_test_expired_session_api").await;
    let config = Config::load(None).unwrap();
    let nats_client = async_nats::connect(&config.nats_url).await.unwrap();
    let jetstream = async_nats::jetstream::new(nats_client.clone());
    let key = Key::generate();

    let app_state = AppState::new(nats_client, jetstream, ctx.pool.clone());
    let combined_state = CombinedState {
        app: app_state,
        cookie_key: key.clone(),
        config,
    };
    let app = create_router(combined_state);

    // Create user and expired session row directly in DB
    let mut tx = ctx.pool.begin().await.unwrap();
    let user = db::users::create_user(&mut tx, "expired_api_user", "pass").await.unwrap();
    let expired_at = Utc::now() - Duration::hours(2);
    let session = db::sessions::create_session(&mut tx, user.id, expired_at).await.unwrap();
    tx.commit().await.unwrap();

    let cookie_header = common::make_session_cookie(&key, session.id);

    let me_resp = app.oneshot(
        Request::builder()
            .uri("/api/auth/me")
            .header("Cookie", cookie_header)
            .body(axum::body::Body::empty())
            .unwrap()
    ).await.unwrap();

    assert_eq!(me_resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_simultaneous_registration_same_username_has_one_conflict() {
    let ctx = TestContext::new("sana_test_simultaneous_registration").await;
    common::seed_general_channel(&ctx.pool).await;
    let config = Config::load(None).unwrap();
    let nats_client = async_nats::connect(&config.nats_url).await.unwrap();
    let jetstream = async_nats::jetstream::new(nats_client.clone());
    let app_state = AppState::new(nats_client, jetstream, ctx.pool.clone());
    let app = create_router(CombinedState {
        app: app_state,
        cookie_key: Key::generate(),
        config,
    });
    let payload = serde_json::json!({
        "username": "simultaneous_user",
        "password": "password123"
    });
    let make_request = || {
        Request::builder()
            .method("POST")
            .uri("/api/auth/register")
            .header("Content-Type", "application/json")
            .body(axum::body::Body::from(serde_json::to_vec(&payload).unwrap()))
            .unwrap()
    };

    let (first, second) = tokio::join!(
        app.clone().oneshot(make_request()),
        app.clone().oneshot(make_request())
    );
    let first = first.unwrap();
    let second = second.unwrap();
    let statuses = [first.status(), second.status()];
    assert!(statuses.contains(&StatusCode::OK), "statuses: {statuses:?}");
    assert!(statuses.contains(&StatusCode::CONFLICT), "statuses: {statuses:?}");
    assert_eq!(
        first.headers().contains_key("Set-Cookie"),
        first.status() == StatusCode::OK
    );
    assert_eq!(
        second.headers().contains_key("Set-Cookie"),
        second.status() == StatusCode::OK
    );

    let user_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE username = $1")
        .bind("simultaneous_user")
        .fetch_one(&ctx.pool)
        .await
        .unwrap();
    let session_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sessions s JOIN users u ON u.id = s.user_id WHERE u.username = $1",
    )
    .bind("simultaneous_user")
    .fetch_one(&ctx.pool)
    .await
    .unwrap();
    let membership_count: i64 = sqlx::query_scalar(concat!(
        "SELECT COUNT(*) FROM user_channels uc JOIN users u ON u.id = uc.user_id ",
        "WHERE u.username = $1 AND uc.channel_id = '00000000-0000-0000-0000-000000000001'"
    ))
    .bind("simultaneous_user")
    .fetch_one(&ctx.pool)
    .await
    .unwrap();
    assert_eq!(user_count, 1);
    assert_eq!(session_count, 1);
    assert_eq!(membership_count, 1);
}

#[tokio::test]
async fn test_registration_rolls_back_when_session_creation_fails() {
    let ctx = TestContext::new("sana_test_registration_atomic_rollback").await;
    common::seed_general_channel(&ctx.pool).await;
    sqlx::query("DROP TABLE sessions").execute(&ctx.pool).await.unwrap();
    let config = Config::load(None).unwrap();
    let nats_client = async_nats::connect(&config.nats_url).await.unwrap();
    let jetstream = async_nats::jetstream::new(nats_client.clone());
    let app_state = AppState::new(nats_client, jetstream, ctx.pool.clone());
    let app = create_router(CombinedState {
        app: app_state,
        cookie_key: Key::generate(),
        config,
    });
    let payload = serde_json::json!({
        "username": "atomic_rollback_user",
        "password": "password123"
    });
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/register")
                .header("Content-Type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

    let user_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE username = $1")
        .bind("atomic_rollback_user")
        .fetch_one(&ctx.pool)
        .await
        .unwrap();
    let membership_count: i64 = sqlx::query_scalar(concat!(
        "SELECT COUNT(*) FROM user_channels uc JOIN users u ON u.id = uc.user_id ",
        "WHERE u.username = $1"
    ))
    .bind("atomic_rollback_user")
    .fetch_one(&ctx.pool)
    .await
    .unwrap();
    assert_eq!(user_count, 0);
    assert_eq!(membership_count, 0);
}

#[tokio::test]
async fn test_registration_lookup_database_error_has_no_user_or_cookie() {
    let ctx = TestContext::new("sana_test_registration_lookup_error").await;
    let config = Config::load(None).unwrap();
    let nats_client = async_nats::connect(&config.nats_url).await.unwrap();
    let jetstream = async_nats::jetstream::new(nats_client.clone());
    let app_state = AppState::new(nats_client, jetstream, ctx.pool.clone());
    let app = create_router(CombinedState {
        app: app_state.clone(),
        cookie_key: Key::generate(),
        config,
    });
    sqlx::query("ALTER TABLE users RENAME TO users_unavailable")
        .execute(&ctx.pool)
        .await
        .unwrap();

    let payload = serde_json::json!({
        "username": "lookup_error_user",
        "password": "password123"
    });
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/register")
                .header("Content-Type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    sqlx::query("ALTER TABLE users_unavailable RENAME TO users")
        .execute(&ctx.pool)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!response.headers().contains_key("Set-Cookie"));

    let user_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE username = $1")
        .bind("lookup_error_user")
        .fetch_one(&ctx.pool)
        .await
        .unwrap();
    assert_eq!(user_count, 0);
}

#[tokio::test]
async fn test_me_database_error_returns_500() {
    let ctx = TestContext::new("sana_test_me_database_error").await;
    let config = Config::load(None).unwrap();
    let nats_client = async_nats::connect(&config.nats_url).await.unwrap();
    let jetstream = async_nats::jetstream::new(nats_client.clone());
    let key = Key::generate();
    let app_state = AppState::new(nats_client, jetstream, ctx.pool.clone());
    let app = create_router(CombinedState {
        app: app_state.clone(),
        cookie_key: key.clone(),
        config,
    });
    let mut tx = ctx.pool.begin().await.unwrap();
    let user = db::users::create_user(&mut tx, "me_db_error_user", "pass").await.unwrap();
    tx.commit().await.unwrap();
    let session_id = common::create_test_session(&ctx.pool, user.id).await;
    let cookie_header = common::make_session_cookie(&key, session_id);
    app_state.db_pool.close().await;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/auth/me")
                .header("Cookie", cookie_header)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn test_user_session_and_ws_handler_database_errors_return_500() {
    let ctx = TestContext::new("sana_test_extractor_database_errors").await;
    let config = Config::load(None).unwrap();
    let nats_client = async_nats::connect(&config.nats_url).await.unwrap();
    let jetstream = async_nats::jetstream::new(nats_client.clone());
    let key = Key::generate();
    let app_state = AppState::new(nats_client, jetstream, ctx.pool.clone());
    let app = create_router(CombinedState {
        app: app_state.clone(),
        cookie_key: key.clone(),
        config,
    });
    let mut tx = ctx.pool.begin().await.unwrap();
    let user = db::users::create_user(&mut tx, "extractor_db_error_user", "pass")
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let session_id = common::create_test_session(&ctx.pool, user.id).await;
    let cookie_header = common::make_session_cookie(&key, session_id);
    app_state.db_pool.close().await;

    let user_session_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/channels")
                .header("Cookie", &cookie_header)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(user_session_response.status(), StatusCode::INTERNAL_SERVER_ERROR);

    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let mut ws_request = format!("ws://{address}/ws").into_client_request().unwrap();
    ws_request
        .headers_mut()
        .insert("Cookie", cookie_header.parse().unwrap());
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio_tungstenite::connect_async(ws_request),
    )
    .await
    .expect("websocket handshake timed out")
    .unwrap_err();
    match error {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status().as_u16(), 500);
        }
        other => panic!("expected HTTP 500 from ws_handler, got {other}"),
    }
    server.abort();
}

#[tokio::test]
async fn test_login_cookie_attributes() {
    let ctx = TestContext::new("sana_test_login_cookie_attr").await;
    common::seed_general_channel(&ctx.pool).await;
    let config = Config::load(None).unwrap();
    let nats_client = async_nats::connect(&config.nats_url).await.unwrap();
    let jetstream = async_nats::jetstream::new(nats_client.clone());
    let key = Key::generate();

    let app_state = AppState::new(nats_client, jetstream, ctx.pool.clone());
    let combined_state = CombinedState {
        app: app_state,
        cookie_key: key,
        config,
    };
    let app = create_router(combined_state);

    // Register user first
    let reg_payload = serde_json::json!({
        "username": "cookie_attr_user",
        "password": "password123"
    });

    let _ = app.clone().oneshot(
        Request::builder()
            .method("POST")
            .uri("/api/auth/register")
            .header("Content-Type", "application/json")
            .body(axum::body::Body::from(serde_json::to_vec(&reg_payload).unwrap()))
            .unwrap()
    ).await.unwrap();

    // Perform login
    let login_payload = serde_json::json!({
        "username": "cookie_attr_user",
        "password": "password123"
    });

    let resp = app.oneshot(
        Request::builder()
            .method("POST")
            .uri("/api/auth/login")
            .header("Content-Type", "application/json")
            .body(axum::body::Body::from(serde_json::to_vec(&login_payload).unwrap()))
            .unwrap()
    ).await.unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let cookie_header = resp.headers().get("Set-Cookie").unwrap().to_str().unwrap();

    assert!(cookie_header.contains("HttpOnly"));
    assert!(cookie_header.contains("SameSite=Lax"));
    assert!(cookie_header.contains("Path=/"));
    assert!(!cookie_header.contains("Secure;"), "Secure attribute should not be set when COOKIE_SECURE is false");
}
