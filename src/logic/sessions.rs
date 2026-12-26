use sqlx::PgPool;
use uuid::Uuid;
use chrono::{Utc, Duration};
use std::sync::Arc;
use tokio::sync::Mutex;

use crate::state::AppState;
use crate::db::sessions as db_sessions;

pub const SESSION_LIFETIME: Duration = Duration::days(30);

fn session_lock(state: &AppState, session_id: Uuid) -> Arc<Mutex<()>> {
    state
        .session_locks
        .entry(session_id)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .value()
        .clone()
}

pub async fn start_session(pool: &PgPool, user_id: Uuid) -> Result<Uuid, sqlx::Error> {
    let expires_at = Utc::now() + SESSION_LIFETIME;
    let mut tx = pool.begin().await?;
    let session = db_sessions::create_session(&mut tx, user_id, expires_at).await?;
    tx.commit().await?;
    Ok(session.id)
}

/// Logout is serialized with validation so validation cannot reinsert a logged-out session.
/// Cache entries are replica-local; another replica's logout can take up to 60 seconds to propagate.
pub async fn validate(
    state: &AppState,
    session_id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    let lock = session_lock(state, session_id);
    let _guard = lock.lock().await;
    let now = Utc::now();

    if let Some(entry) = state.session_cache.get(&session_id) {
        let cached = *entry;
        if cached.expires_at <= now {
            drop(entry);
            state.session_cache.remove(&session_id);
            return Ok(None);
        }
        if now - cached.cached_at < Duration::seconds(60) {
            return Ok(Some(cached.user_id));
        }
        // Keep a stale entry until the DB result; a DB error must not evict it.
        drop(entry);
    }

    let mut tx = state.db_pool.begin().await?;
    match db_sessions::get_valid_session(&mut tx, session_id).await {
        Ok(Some(session)) => {
            tx.commit().await?;
            state.session_cache.insert(
                session_id,
                crate::state::SessionCacheEntry {
                    user_id: session.user_id,
                    cached_at: Utc::now(),
                    expires_at: session.expires_at,
                },
            );
            Ok(Some(session.user_id))
        }
        Ok(None) => {
            tx.commit().await?;
            state.session_cache.remove(&session_id);
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

pub async fn end_session(state: &AppState, session_id: Uuid) -> Result<(), sqlx::Error> {
    let lock = session_lock(state, session_id);
    let _guard = lock.lock().await;
    state.session_cache.remove(&session_id);
    let mut tx = state.db_pool.begin().await?;
    db_sessions::delete_session(&mut tx, session_id).await?;
    tx.commit().await?;
    Ok(())
}
