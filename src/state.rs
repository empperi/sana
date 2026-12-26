use dashmap::DashMap;
use tokio::sync::broadcast;
use std::sync::atomic::AtomicU64;
use async_nats::Client;
use sqlx::PgPool;
use axum_extra::extract::cookie::Key;
use axum::extract::FromRef;
use std::sync::Arc;
use crate::messages::{BroadcastEntry, MessageStore};

pub const BROADCAST_CAPACITY: usize = 1024;
use chrono::{DateTime, Utc};

use uuid::Uuid;

#[derive(Clone, Copy)]
pub struct SessionCacheEntry {
    pub user_id: Uuid,
    pub cached_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Clone)]
pub struct AppState {
    pub channels: Arc<DashMap<String, broadcast::Sender<BroadcastEntry>>>,
    pub channel_ids: Arc<DashMap<String, Uuid>>,
    pub nats_client: Client,
    pub jetstream: async_nats::jetstream::Context,
    pub message_store: Arc<MessageStore>,
    pub db_pool: PgPool,
    /// Replica-local cache; logout on another replica can take up to 60 seconds to propagate.
    pub session_cache: Arc<DashMap<Uuid, SessionCacheEntry>>,
    pub logout_counter: Arc<AtomicU64>,
}

impl AppState {
    pub fn new(nats_client: Client, jetstream: async_nats::jetstream::Context, db_pool: PgPool) -> Self {
        Self {
            channels: Arc::new(DashMap::new()),
            channel_ids: Arc::new(DashMap::new()),
            nats_client,
            jetstream,
            message_store: Arc::new(MessageStore::new()),
            db_pool,
            session_cache: Arc::new(DashMap::new()),
            logout_counter: Arc::new(AtomicU64::new(0)),
        }
    }


    pub async fn load_channels_from_db(&self) -> Result<(), sqlx::Error> {
        let channels = crate::db::channels::get_all_channels(&self.db_pool).await?;
        
        for c in channels {
            self.channel_ids.insert(c.name.clone(), c.id);
            self.channels.entry(c.name.clone()).or_insert_with(|| {
                let (tx, _rx) = broadcast::channel(BROADCAST_CAPACITY);
                tx
            });
        }

        // Also ensure system.channels exists in chans map
        self.channels.entry("system.channels".to_string()).or_insert_with(|| {
            let (tx, _rx) = broadcast::channel(BROADCAST_CAPACITY);
            tx
        });

        Ok(())
    }
}

#[derive(Clone)]
pub struct CombinedState {
    pub app: AppState,
    pub cookie_key: Key,
    pub config: crate::config::Config,
}

impl FromRef<CombinedState> for AppState {
    fn from_ref(state: &CombinedState) -> Self {
        state.app.clone()
    }
}

impl FromRef<CombinedState> for Key {
    fn from_ref(state: &CombinedState) -> Self {
        state.cookie_key.clone()
    }
}
