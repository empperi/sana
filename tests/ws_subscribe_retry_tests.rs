#[path = "db/common.rs"]
mod common;

use axum_extra::extract::cookie::Key;
use chrono::Utc;
use futures::{SinkExt, StreamExt};
use sana::config::Config;
use sana::messages::{ChannelEntry, ChatMessage, MessageType};
use sana::router::create_router;
use sana::state::{AppState, CombinedState};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMsg;
use uuid::Uuid;

#[tokio::test]
async fn test_subscribe_error_is_safe_and_can_be_retried() {
    let ctx = common::TestContext::new("sana_test_ws_subscribe_retry").await;
    let config = Config::load(None).unwrap();
    let nats_client = async_nats::connect(&config.nats_url).await.unwrap();
    let jetstream = async_nats::jetstream::new(nats_client.clone());
    let key = Key::generate();
    let state = AppState::new(nats_client, jetstream, ctx.pool.clone());
    let user = common::create_test_user(&ctx.pool, "retry_user").await;
    let channel_name = format!("retry-channel-{}", Uuid::new_v4());
    let channel = common::create_test_channel(&ctx.pool, &channel_name).await;
    common::join_test_channel(&ctx.pool, user.id, channel.id).await;
    state.load_channels_from_db().await.unwrap();
    let session_id = common::create_test_session(&ctx.pool, user.id).await;
    let cookie = common::make_session_cookie(&key, session_id);
    let app = create_router(CombinedState {
        app: state.clone(),
        cookie_key: key,
        config,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    sqlx::query("ALTER TABLE messages RENAME TO messages_unavailable")
        .execute(&ctx.pool)
        .await
        .unwrap();
    let mut request = format!("ws://{}/ws", addr).into_client_request().unwrap();
    request.headers_mut().insert("Cookie", cookie.parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    let subscribe = format!(
        "SUBSCRIBE\ndestination:/topic/{}\nreceipt:sub-1\n\n\0",
        channel_name
    );
    socket.send(WsMsg::Text(subscribe)).await.unwrap();

    let error = next_text(&mut socket).await;
    assert!(error.starts_with("ERROR"), "expected ERROR, got {}", error);
    assert!(error.contains("Subscription failed"), "unexpected client error: {}", error);
    assert!(
        error.contains(&format!("destination:/topic/{}", channel_name)),
        "ERROR must identify the failed destination: {}",
        error
    );
    assert!(!error.contains("Database error"), "database details leaked: {}", error);
    assert!(!error.contains("messages_unavailable"), "database details leaked: {}", error);
    let receipt = next_text(&mut socket).await;
    assert!(receipt.starts_with("RECEIPT"), "receipt was not preserved: {}", receipt);
    assert!(receipt.contains("receipt-id:sub-1"));

    sqlx::query("ALTER TABLE messages_unavailable RENAME TO messages")
        .execute(&ctx.pool)
        .await
        .unwrap();
    let retry = format!("SUBSCRIBE\ndestination:/topic/{}\n\n\0", channel_name);
    socket.send(WsMsg::Text(retry)).await.unwrap();
    let metadata = next_text(&mut socket).await;
    assert!(metadata.starts_with("MESSAGE"), "retry did not subscribe: {}", metadata);
    assert!(metadata.contains("metadata"), "retry did not send metadata: {}", metadata);

    let sequence = match state
        .jetstream
        .get_stream(sana::logic::stream::DEFAULT_STREAM_NAME)
        .await
    {
        Ok(mut stream) => stream
            .info()
            .await
            .unwrap()
            .state
            .last_sequence
            .saturating_add(1),
        Err(_) => 1,
    };
    let live_message = ChatMessage {
        id: Uuid::new_v4(),
        channel_id: channel.id,
        user_id: user.id,
        user: user.username,
        timestamp: Utc::now(),
        message: "after retry".to_string(),
        seq: Some(sequence),
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };
    let live_id = live_message.id;
    let payload = serde_json::to_string(&ChannelEntry::Message(live_message)).unwrap();
    state.channels.get(&channel_name).unwrap().send(sana::messages::BroadcastEntry {
        sequence,
        payload,
    }).unwrap();
    let live = next_text(&mut socket).await;
    assert!(live.starts_with("MESSAGE"), "live message was not forwarded: {}", live);
    assert!(live.contains(&live_id.to_string()), "wrong live message: {}", live);
}

async fn next_text(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> String {
    tokio::time::timeout(std::time::Duration::from_secs(3), socket.next())
        .await
        .expect("timed out waiting for WebSocket frame")
        .expect("WebSocket stream ended")
        .unwrap()
        .into_text()
        .unwrap()
}
