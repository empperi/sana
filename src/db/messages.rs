use sqlx::{Postgres, Transaction, Row};
use crate::messages::ChatMessage;
use uuid::Uuid;
use chrono::{DateTime, Utc};
use std::collections::HashMap;

pub async fn insert_message(
    tx: &mut Transaction<'_, Postgres>,
    seq: u64,
    msg: &ChatMessage,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO messages (id, channel_id, user_id, seq, content, created_at, msg_type) 
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (id) DO NOTHING"
    )
    .bind(msg.id)
    .bind(msg.channel_id)
    .bind(msg.user_id)
    .bind(seq as i64)
    .bind(&msg.message)
    .bind(msg.timestamp)
    .bind(&msg.msg_type)
    .execute(&mut **tx)
    .await
    .map_err(|e| {
        tracing::error!("Failed to insert message into DB: id={}, channel_id={}, user_id={}, seq={}. Error: {}", 
            msg.id, msg.channel_id, msg.user_id, seq, e);
        e
    })?;

    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub enum InsertMessageOutcome {
    Inserted,
    Skipped,
}

pub async fn insert_message_with_fk_check(
    tx: &mut Transaction<'_, Postgres>,
    seq: u64,
    msg: &ChatMessage,
) -> Result<InsertMessageOutcome, sqlx::Error> {
    match insert_message(tx, seq, msg).await {
        Ok(_) => Ok(InsertMessageOutcome::Inserted),
        Err(e) if is_foreign_key_violation(&e) => {
            let sqlstate = e
                .as_database_error()
                .and_then(|database_error| database_error.code())
                .map(|code| code.to_string())
                .unwrap_or_else(|| "unknown".to_string());
            tracing::warn!(
                "Orphan message skipped seq={} channel={} SQLSTATE={}: {}",
                seq,
                msg.channel_id,
                sqlstate,
                e
            );
            Ok(InsertMessageOutcome::Skipped)
        }
        Err(e) => Err(e),
    }
}

fn is_foreign_key_violation(e: &sqlx::Error) -> bool {
    if let Some(db_err) = e.as_database_error() {
        return db_err.code().map(|c| c == "23503").unwrap_or(false);
    }
    false
}

pub async fn get_max_seq(tx: &mut Transaction<'_, Postgres>) -> Result<Option<u64>, sqlx::Error> {
    let row: Option<(Option<i64>,)> = sqlx::query_as(
        "SELECT MAX(seq) FROM messages"
    )
    .fetch_optional(&mut **tx)
    .await?;

    Ok(row.and_then(|(max_seq,)| max_seq.map(|s| s as u64)))
}

pub async fn get_messages(
    tx: &mut Transaction<'_, Postgres>,
    channel_id: Uuid,
    limit: i64,
    before: Option<DateTime<Utc>>,
    order_asc: bool,
) -> Result<Vec<ChatMessage>, sqlx::Error> {
    let query_str = if order_asc {
        r#"
        WITH recent AS (
            SELECT 
                m.id, 
                m.channel_id, 
                m.user_id, 
                u.username as user, 
                m.content as message, 
                m.created_at as timestamp, 
                m.seq,
                m.msg_type
            FROM messages m
            JOIN users u ON m.user_id = u.id
            WHERE m.channel_id = $1 
              AND ($2::timestamptz IS NULL OR m.created_at < $2)
            ORDER BY m.created_at DESC
            LIMIT $3
        )
        SELECT * FROM recent ORDER BY timestamp ASC
        "#
    } else {
        r#"
        SELECT 
            m.id, 
            m.channel_id, 
            m.user_id, 
            u.username as user, 
            m.content as message, 
            m.created_at as timestamp, 
            m.seq,
            m.msg_type
        FROM messages m
        JOIN users u ON m.user_id = u.id
        WHERE m.channel_id = $1 
          AND ($2::timestamptz IS NULL OR m.created_at < $2)
        ORDER BY m.created_at DESC
        LIMIT $3
        "#
    };

    let rows = sqlx::query(query_str)
    .bind(channel_id)
    .bind(before)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;

    // In our domain logic, ChatMessage represents user chat. 
    // Join events are technically stored as regular messages ("<username> joined") 
    // but they shouldn't show the user's name as the sender, they should just show as a system message.
    // However, get_messages returns Vec<ChatMessage>, not Vec<ChannelEntry>.
    // To cleanly separate them on the frontend, the history loading API would ideally return ChannelEntry.
    // Let's keep returning ChatMessage but we can differentiate them by content if needed.
    
    let mut messages: Vec<ChatMessage> = rows.into_iter().map(|row| ChatMessage {
        id: row.get("id"),
        channel_id: row.get("channel_id"),
        user_id: row.get("user_id"),
        user: row.get("user"),
        timestamp: row.get("timestamp"),
        message: row.get("message"),
        seq: Some(row.get::<i64, _>("seq") as u64),
        msg_type: row.get("msg_type"),
        attachments: Vec::new(),
    }).collect();

    if !messages.is_empty() {
        let message_ids: Vec<Uuid> = messages.iter().map(|m| m.id).collect();
        let attachments = crate::db::attachments::get_attachments_for_messages(tx, &message_ids).await?;
        
        if !attachments.is_empty() {
            let mut attachment_map: HashMap<Uuid, Vec<crate::messages::AttachmentMeta>> = HashMap::new();
            for (msg_id, meta) in attachments {
                attachment_map.entry(msg_id).or_default().push(meta);
            }
            
            for msg in &mut messages {
                if let Some(metas) = attachment_map.remove(&msg.id) {
                    msg.attachments = metas;
                }
            }
        }
    }

    Ok(messages)
}

pub async fn update_last_message_read(
    tx: &mut Transaction<'_, Postgres>,
    channel_id: Uuid,
    user_id: Uuid,
    message_id: Uuid,
) -> Result<(), sqlx::Error> {
    let exists: (bool,) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM messages WHERE id = $1 AND channel_id = $2)",
    )
    .bind(message_id)
    .bind(channel_id)
    .fetch_one(&mut **tx)
    .await?;
    if !exists.0 {
        return Err(sqlx::Error::RowNotFound);
    }

    sqlx::query(
        "UPDATE user_channels AS uc
         SET last_message_read = $1
         WHERE uc.channel_id = $2 AND uc.user_id = $3
           AND (
               uc.last_message_read IS NULL
               OR (
                   SELECT current_message.seq
                   FROM messages AS current_message
                   WHERE current_message.id = uc.last_message_read
                     AND current_message.channel_id = uc.channel_id
               ) < (
                   SELECT incoming_message.seq
                   FROM messages AS incoming_message
                   WHERE incoming_message.id = $1
                     AND incoming_message.channel_id = uc.channel_id
               )
           )",
    )
    .bind(message_id)
    .bind(channel_id)
    .bind(user_id)
    .execute(&mut **tx)
    .await?;

    Ok(())
}

pub async fn update_last_message_read_by_name(
    tx: &mut Transaction<'_, Postgres>,
    channel_name: &str,
    user_id: Uuid,
    message_id: Uuid,
) -> Result<(), sqlx::Error> {
    let channel_id = sqlx::query_scalar::<_, Uuid>("SELECT id FROM channels WHERE name = $1")
        .bind(channel_name)
        .fetch_optional(&mut **tx)
        .await?;
    let Some(channel_id) = channel_id else {
        return Ok(());
    };
    update_last_message_read(tx, channel_id, user_id, message_id).await
}

pub async fn get_last_message_read(
    tx: &mut Transaction<'_, Postgres>,
    channel_id: Uuid,
    user_id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    let row: Option<(Option<Uuid>,)> = sqlx::query_as(
        "SELECT last_message_read FROM user_channels WHERE channel_id = $1 AND user_id = $2"
    )
    .bind(channel_id)
    .bind(user_id)
    .fetch_optional(&mut **tx)
    .await?;

    Ok(row.and_then(|(r,)| r))
}
