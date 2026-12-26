use std::time::Duration;
use anyhow::anyhow;
use async_nats::jetstream::{
    context::{CreateStreamError, CreateStreamErrorKind, GetStreamError, GetStreamErrorKind},
    stream::{Config as StreamConfig, Info},
    Context as JetStreamContext, ErrorCode,
};
use sqlx::PgPool;
use crate::config::Config as AppConfig;

pub const DEFAULT_STREAM_NAME: &str = "SANA";

#[derive(Debug, PartialEq, Eq)]
pub enum SequenceError {
    Overflow,
    StreamBehindDatabase {
        database_max: u64,
        stream_last: u64,
    },
}

impl std::fmt::Display for SequenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Overflow => f.write_str("database sequence overflow"),
            Self::StreamBehindDatabase {
                database_max,
                stream_last,
            } => write!(
                f,
                "stream last sequence {stream_last} is behind database maximum {database_max}; \
                 refusing to update the stream because unarchived messages may be lost"
            ),
        }
    }
}

impl std::error::Error for SequenceError {}

pub fn next_sequence(database_max: Option<u64>) -> Result<u64, SequenceError> {
    match database_max {
        Some(max) => max.checked_add(1).ok_or(SequenceError::Overflow),
        None => Ok(1),
    }
}

pub fn validate_existing_stream(
    database_max: Option<u64>,
    stream_last: u64,
) -> Result<(), SequenceError> {
    let database_max = database_max.unwrap_or(0);
    if stream_last < database_max {
        Err(SequenceError::StreamBehindDatabase {
            database_max,
            stream_last,
        })
    } else {
        Ok(())
    }
}

pub async fn ensure_stream(
    jetstream: &JetStreamContext,
    db_pool: &PgPool,
    stream_name: &str,
    config: &AppConfig,
) -> anyhow::Result<()> {
    ensure_stream_with_subjects(
        jetstream,
        db_pool,
        stream_name,
        vec!["topic.>".to_string()],
        config,
    )
    .await
}

pub async fn ensure_stream_with_subjects(
    jetstream: &JetStreamContext,
    db_pool: &PgPool,
    stream_name: &str,
    subjects: Vec<String>,
    config: &AppConfig,
) -> anyhow::Result<()> {
    let database_max = database_max_sequence(db_pool).await?;
    let first_sequence = next_sequence(database_max).map_err(|error| anyhow!(error))?;
    match jetstream.get_stream(stream_name).await {
        Ok(_) => update_existing_stream(jetstream, stream_name, database_max, config).await,
        Err(error) if is_missing_stream(&error) => {
            create_stream(
                jetstream,
                stream_name,
                first_sequence,
                database_max,
                subjects,
                config,
            )
            .await
        }
        Err(error) => Err(anyhow!(error)
            .context(format!("Failed to inspect JetStream stream {stream_name}"))),
    }
}

async fn database_max_sequence(db_pool: &PgPool) -> anyhow::Result<Option<u64>> {
    let mut tx = db_pool.begin().await?;
    let max_seq = crate::db::messages::get_max_seq(&mut tx).await?;
    tx.commit().await?;
    Ok(max_seq)
}

fn validate_existing(
    stream_name: &str,
    database_max: Option<u64>,
    info: &Info,
) -> anyhow::Result<()> {
    if let Err(error) = validate_existing_stream(database_max, info.state.last_sequence) {
        tracing::error!("Refusing JetStream stream {stream_name}: {error}");
        return Err(anyhow!(error));
    }
    Ok(())
}

async fn update_existing_stream(
    jetstream: &JetStreamContext,
    stream_name: &str,
    database_max: Option<u64>,
    config: &AppConfig,
) -> anyhow::Result<()> {
    let mut stream = jetstream.get_stream(stream_name).await?;
    let info = stream.info().await?;
    validate_existing(stream_name, database_max, info)?;
    let updated = with_retention_limits(info.config.clone(), config)?;
    jetstream
        .update_stream(&updated)
        .await
        .map_err(stream_update_error)?;
    Ok(())
}

fn with_retention_limits(
    mut stream_config: StreamConfig,
    config: &AppConfig,
) -> anyhow::Result<StreamConfig> {
    if config.stream_max_age_hours == 0 {
        return Err(anyhow!("STREAM_MAX_AGE_HOURS must be greater than zero"));
    }
    if config.stream_max_bytes <= 0 {
        return Err(anyhow!("STREAM_MAX_BYTES must be greater than zero"));
    }
    let seconds = config
        .stream_max_age_hours
        .checked_mul(3600)
        .ok_or_else(|| anyhow!("STREAM_MAX_AGE_HOURS overflows the JetStream duration"))?;
    stream_config.max_age = Duration::from_secs(seconds);
    stream_config.max_bytes = config.stream_max_bytes;
    Ok(stream_config)
}

fn stream_update_error(error: CreateStreamError) -> anyhow::Error {
    if is_insufficient_storage_error(&error) {
        anyhow!(
            "STREAM_MAX_BYTES exceeds NATS storage quota (error 10047: insufficient storage resources available); lower STREAM_MAX_BYTES or give NATS more storage: {error}"
        )
    } else {
        anyhow!(error).context("Failed to update JetStream stream retention limits")
    }
}

fn is_insufficient_storage_error(error: &CreateStreamError) -> bool {
    let kind = error.kind();
    matches!(
        &kind,
        CreateStreamErrorKind::JetStream(jetstream_error)
            if jetstream_error.error_code() == ErrorCode::STORAGE_RESOURCES_EXCEEDED
    )
}

async fn create_stream(
    jetstream: &JetStreamContext,
    stream_name: &str,
    first_sequence: u64,
    database_max: Option<u64>,
    subjects: Vec<String>,
    config: &AppConfig,
) -> anyhow::Result<()> {
    let base = StreamConfig {
        name: stream_name.to_string(),
        subjects,
        first_sequence: Some(first_sequence),
        ..Default::default()
    };
    let stream_config = with_retention_limits(base, config)?;
    match jetstream.create_stream(stream_config).await {
        Ok(_) => Ok(()),
        Err(error) if is_stream_exists_error(&error) => {
            update_existing_stream(jetstream, stream_name, database_max, config).await
        }
        Err(error) if is_insufficient_storage_error(&error) => Err(stream_update_error(error)),
        Err(error) => Err(anyhow!(error)
            .context(format!("Failed to create JetStream stream {stream_name}"))),
    }
}

fn is_missing_stream(error: &GetStreamError) -> bool {
    let kind = error.kind();
    matches!(
        &kind,
        GetStreamErrorKind::JetStream(jetstream_error) if jetstream_error.code() == 404
    )
}

fn is_stream_exists_error(error: &CreateStreamError) -> bool {
    let kind = error.kind();
    matches!(
        &kind,
        CreateStreamErrorKind::JetStream(jetstream_error)
            if jetstream_error.error_code() == ErrorCode::STREAM_NAME_EXIST
    )
}
