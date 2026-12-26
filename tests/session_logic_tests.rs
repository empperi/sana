#[path = "db/common.rs"]
mod common;

use sana::logic::sessions;
use sana::db::users;
use sana::state::AppState;
use sana::config::Config;
use common::TestContext;
use chrono::{Utc, Duration};
use uuid::Uuid;

#[tokio::test]
async fn test_session_lifecycle() {
    let (ctx, state) = setup_app_state("sana_test_session_logic_lifecycle").await;
    let pool = ctx.pool.clone();

    let mut tx = pool.begin().await.unwrap();
    let user = users::create_user(&mut tx, "session_logic_user", "pass").await.unwrap();
    tx.commit().await.unwrap();

    // 1. Start session
    let session_id = sessions::start_session(&pool, user.id).await.unwrap();
    assert_ne!(session_id, Uuid::nil());

    // 2. Validate session
    let valid_user_id = sessions::validate(&state, session_id).await.unwrap();
    assert_eq!(valid_user_id, Some(user.id));

    // 3. Cache validation (should hit cache)
    let cached_user_id = sessions::validate(&state, session_id).await.unwrap();
    assert_eq!(cached_user_id, Some(user.id));

    // 4. End session (logout)
    sessions::end_session(&state, session_id).await.unwrap();

    // 5. Validation after logout fails
    let post_logout_user_id = sessions::validate(&state, session_id).await.unwrap();
    assert_eq!(post_logout_user_id, None);
}

#[tokio::test]
async fn test_validate_random_session_id() {
    let (_ctx, state) = setup_app_state("sana_test_session_logic_random").await;

    let random_id = Uuid::new_v4();
    let res = sessions::validate(&state, random_id).await.unwrap();
    assert_eq!(res, None);
}

#[tokio::test]
async fn test_session_lifetime_constant() {
    let ctx = TestContext::new("sana_test_session_lifetime").await;
    let pool = ctx.pool.clone();

    let mut tx = pool.begin().await.unwrap();
    let user = users::create_user(&mut tx, "lifetime_user", "pass").await.unwrap();
    tx.commit().await.unwrap();

    let before = Utc::now();
    let session_id = sessions::start_session(&pool, user.id).await.unwrap();
    let after = Utc::now();

    let mut tx_fetch = pool.begin().await.unwrap();
    let db_session = sana::db::sessions::get_valid_session(&mut tx_fetch, session_id).await.unwrap().unwrap();
    tx_fetch.commit().await.unwrap();

    let expected_min = before + Duration::days(30) - Duration::seconds(5);
    let expected_max = after + Duration::days(30) + Duration::seconds(5);
    assert!(db_session.expires_at >= expected_min && db_session.expires_at <= expected_max);
}

#[tokio::test]
async fn test_validate_lazy_delete_committed() {
    let (ctx, state) = setup_app_state("sana_test_session_lazy_delete_commit").await;
    let pool = ctx.pool.clone();

    let mut tx = pool.begin().await.unwrap();
    let user = users::create_user(&mut tx, "expired_user_lazy", "pass").await.unwrap();
    let expired_at = Utc::now() - Duration::hours(1);
    let session = sana::db::sessions::create_session(&mut tx, user.id, expired_at).await.unwrap();
    tx.commit().await.unwrap();

    // Validating an expired session should return None and commit lazy delete
    let val_res = sessions::validate(&state, session.id).await.unwrap();
    assert_eq!(val_res, None);

    // Verify row was deleted in DB (not rolled back)
    let mut tx_check = pool.begin().await.unwrap();
    let raw_row: Option<(Uuid,)> = sqlx::query_as("SELECT id FROM sessions WHERE id = $1")
        .bind(session.id)
        .fetch_optional(&mut *tx_check)
        .await
        .unwrap();
    tx_check.commit().await.unwrap();
    assert!(raw_row.is_none());
}

#[tokio::test]
async fn test_expired_cached_session_is_rejected_during_database_outage() {
    let (ctx, state) = setup_app_state("sana_test_expired_cache_outage").await;
    let mut tx = ctx.pool.begin().await.unwrap();
    let user = users::create_user(&mut tx, "expired_cache_user", "pass").await.unwrap();
    tx.commit().await.unwrap();
    let session_id = sessions::start_session(&ctx.pool, user.id).await.unwrap();
    state.session_cache.insert(
        session_id,
        sana::state::SessionCacheEntry {
            user_id: user.id,
            cached_at: Utc::now(),
            expires_at: Utc::now() - Duration::seconds(1),
        },
    );
    state.db_pool.close().await;

    assert!(matches!(
        sessions::validate(&state, session_id).await,
        Ok(None)
    ));
    assert!(!state.session_cache.contains_key(&session_id));
}

#[tokio::test]
async fn test_database_error_preserves_stale_cache_entry() {
    let (ctx, state) = setup_app_state("sana_test_cache_db_error").await;
    let mut tx = ctx.pool.begin().await.unwrap();
    let user = users::create_user(&mut tx, "cache_db_error_user", "pass").await.unwrap();
    tx.commit().await.unwrap();
    let session_id = sessions::start_session(&ctx.pool, user.id).await.unwrap();
    state.session_cache.insert(
        session_id,
        sana::state::SessionCacheEntry {
            user_id: user.id,
            cached_at: Utc::now() - Duration::seconds(61),
            expires_at: Utc::now() + Duration::days(1),
        },
    );
    state.db_pool.close().await;

    assert!(sessions::validate(&state, session_id).await.is_err());
    assert!(state.session_cache.contains_key(&session_id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_concurrent_validation_cannot_resurrect_logged_out_session() {
    let (ctx, state) = setup_app_state("sana_test_validation_logout_stress").await;
    let mut tx = ctx.pool.begin().await.unwrap();
    let user = users::create_user(&mut tx, "validation_logout_stress_user", "pass")
        .await
        .unwrap();
    tx.commit().await.unwrap();

    for round in 0..1500 {
        let session_id = sessions::start_session(&ctx.pool, user.id).await.unwrap();
        let mut validations = Vec::new();
        for _ in 0..4 {
            let validation_state = state.clone();
            validations.push(tokio::spawn(async move {
                sessions::validate(&validation_state, session_id).await
            }));
        }
        tokio::task::yield_now().await;
        let logout_state = state.clone();
        let logout = tokio::spawn(async move {
            sessions::end_session(&logout_state, session_id).await
        });

        for validation in validations {
            let _ = validation.await.unwrap().unwrap();
        }
        logout.await.unwrap().unwrap();
        assert!(
            !state.session_cache.contains_key(&session_id),
            "logged-out session was cached again in round {round}"
        );
        assert_eq!(
            sessions::validate(&state, session_id).await.unwrap(),
            None,
            "logged-out session validated in round {round}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_other_user_logout_does_not_invalidate_validation() {
    let (ctx, state) = setup_app_state("sana_test_other_user_logout").await;
    let mut tx = ctx.pool.begin().await.unwrap();
    let user_a = users::create_user(&mut tx, "validation_user_a", "pass").await.unwrap();
    let user_b = users::create_user(&mut tx, "validation_user_b", "pass").await.unwrap();
    tx.commit().await.unwrap();

    for round in 0..1500 {
        let session_a = sessions::start_session(&ctx.pool, user_a.id).await.unwrap();
        let session_b = sessions::start_session(&ctx.pool, user_b.id).await.unwrap();
        let mut validations = Vec::new();
        for _ in 0..4 {
            let validation_state = state.clone();
            validations.push(tokio::spawn(async move {
                sessions::validate(&validation_state, session_a).await
            }));
        }
        let logout_state = state.clone();
        let logout = tokio::spawn(async move {
            sessions::end_session(&logout_state, session_b).await
        });

        for validation in validations {
            assert_eq!(
                validation.await.unwrap().unwrap(),
                Some(user_a.id),
                "user A validation failed in round {round}"
            );
        }
        logout.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn test_concurrent_validations_do_not_queue_during_database_outage() {
    let (ctx, state) = setup_app_state("sana_test_validation_outage_concurrency").await;
    let mut tx = ctx.pool.begin().await.unwrap();
    let user = users::create_user(&mut tx, "validation_outage_user", "pass")
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let session_id = sessions::start_session(&ctx.pool, user.id).await.unwrap();
    state.session_cache.insert(
        session_id,
        sana::state::SessionCacheEntry {
            user_id: user.id,
            cached_at: Utc::now() - Duration::seconds(61),
            expires_at: Utc::now() + Duration::days(1),
        },
    );
    state.db_pool.close().await;

    let calls = (0..32).map(|_| {
        let state = state.clone();
        async move { sessions::validate(&state, session_id).await }
    });
    let results = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        futures::future::join_all(calls),
    )
    .await
    .expect("concurrent validations queued behind a session lock");
    assert!(results.iter().all(|result| result.is_err()));
    assert!(state.session_cache.contains_key(&session_id));
}

#[tokio::test]
async fn test_end_session_database_error_preserves_cache() {
    let (ctx, state) = setup_app_state("sana_test_end_session_db_error").await;
    let mut tx = ctx.pool.begin().await.unwrap();
    let user = users::create_user(&mut tx, "end_session_db_error_user", "pass")
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let session_id = sessions::start_session(&ctx.pool, user.id).await.unwrap();
    state.session_cache.insert(
        session_id,
        sana::state::SessionCacheEntry {
            user_id: user.id,
            cached_at: Utc::now(),
            expires_at: Utc::now() + Duration::days(1),
        },
    );
    state.db_pool.close().await;

    assert!(sessions::end_session(&state, session_id).await.is_err());
    assert!(state.session_cache.contains_key(&session_id));
}

#[tokio::test]
async fn test_fresh_cached_session_validates_during_database_outage() {
    let (ctx, state) = setup_app_state("sana_test_fresh_cache_outage").await;
    let mut tx = ctx.pool.begin().await.unwrap();
    let user = users::create_user(&mut tx, "fresh_cache_outage_user", "pass")
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let session_id = sessions::start_session(&ctx.pool, user.id).await.unwrap();
    assert_eq!(
        sessions::validate(&state, session_id).await.unwrap(),
        Some(user.id)
    );
    state.db_pool.close().await;

    assert_eq!(
        sessions::validate(&state, session_id).await.unwrap(),
        Some(user.id)
    );
}

async fn setup_app_state(db_name: &str) -> (TestContext, AppState) {
    let ctx = TestContext::new(db_name).await;
    let config = Config::new().unwrap();
    let nats_client = async_nats::connect(&config.nats_url).await.unwrap();
    let jetstream = async_nats::jetstream::new(nats_client.clone());
    let state = AppState::new(nats_client, jetstream, ctx.pool.clone());
    (ctx, state)
}
