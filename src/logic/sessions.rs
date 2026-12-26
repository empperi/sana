use sqlx::PgPool;
use uuid::Uuid;
use chrono::{Utc, Duration};
use std::sync::atomic::Ordering;

use crate::state::AppState;
use crate::db::sessions as db_sessions;

pub const SESSION_LIFETIME: Duration = Duration::days(30);

pub async fn start_session(pool: &PgPool, user_id: Uuid) -> Result<Uuid, sqlx::Error> {
    let expires_at = Utc::now() + SESSION_LIFETIME;
    let mut tx = pool.begin().await?;
    let session = db_sessions::create_session(&mut tx, user_id, expires_at).await?;
    tx.commit().await?;
    Ok(session.id)
}

/// A logout counter detects validation queries that overlap a committed logout.
/// Cache entries are replica-local; another replica's logout can take up to 60 seconds to propagate.
pub async fn validate(
    state: &AppState,
    session_id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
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

    let logout_counter = state.logout_counter.load(Ordering::SeqCst);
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
            if state.logout_counter.load(Ordering::SeqCst) != logout_counter {
                state.session_cache.remove(&session_id);
                return Ok(None);
            }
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
    let mut tx = state.db_pool.begin().await?;
    db_sessions::delete_session(&mut tx, session_id).await?;
    tx.commit().await?;
    state.logout_counter.fetch_add(1, Ordering::SeqCst);
    state.session_cache.remove(&session_id);
    Ok(())
}
