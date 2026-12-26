use axum::{
    extract::{ws::{Message, WebSocket, WebSocketUpgrade}, State},
    response::IntoResponse,
    http::StatusCode,
};
use axum_extra::extract::SignedCookieJar;
use futures::sink::SinkExt;
use futures::stream::StreamExt;
use crate::state::AppState;
use crate::stomp;
use crate::logic::ws_logic::{self, WsAction, WsContext};
use crate::logic::sessions;
use crate::logic::authz;
use crate::db::users;
use uuid::Uuid;

pub async fn ws_handler(
    ws: WebSocketUpgrade,
    jar: SignedCookieJar,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, StatusCode> {
    let cookie = match jar.get("session_id") {
        Some(c) => c,
        None => {
            tracing::warn!("WebSocket: Session cookie missing or invalid signature");
            return Err(StatusCode::UNAUTHORIZED);
        }
    };
    let session_id_str = cookie.value();
    let session_id = match Uuid::parse_str(session_id_str) {
        Ok(id) => id,
        Err(_) => {
            tracing::warn!("WebSocket: Invalid session_id in cookie: {}", session_id_str);
            return Err(StatusCode::UNAUTHORIZED);
        }
    };

    let user_id = match sessions::validate(&state, session_id).await {
        Ok(Some(id)) => id,
        Ok(None) => {
            tracing::warn!("WebSocket: Invalid or expired session_id: {}", session_id);
            return Err(StatusCode::UNAUTHORIZED);
        }
        Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
    };

    let mut tx = state.db_pool.begin().await.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let user = match users::get_user_by_id(&mut tx, user_id).await.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)? {
        Some(u) => u,
        None => {
            tracing::warn!("WebSocket: User not found for user_id: {}", user_id);
            return Err(StatusCode::UNAUTHORIZED);
        }
    };

    Ok(ws.on_upgrade(move |socket| handle_socket(socket, state, user.id, user.username)))
}

async fn ensure_channel_verified(
    state: &AppState,
    user_id: Uuid,
    channel_name: &str,
    verified_channels: &mut std::collections::HashSet<String>,
    tx_internal: &tokio::sync::mpsc::Sender<String>,
    subscribe_destination: Option<&str>,
) -> bool {
    if verified_channels.contains(channel_name) {
        return true;
    }
    match authz::ensure_channel_member_by_name(state, user_id, channel_name).await {
        Ok(()) => {
            verified_channels.insert(channel_name.to_string());
            true
        }
        Err(e) => {
            tracing::warn!(
                "WebSocket: channel verification failed for user {} channel {}: {}",
                user_id,
                channel_name,
                e
            );
            let error_msg = if let Some(destination) = subscribe_destination {
                let client_message = match &e {
                    crate::logic::authz::AuthzError::DbError(_) => "Subscription failed".to_string(),
                    _ => e.to_string(),
                };
                let permanent = matches!(
                    &e,
                    crate::logic::authz::AuthzError::NotAMember
                        | crate::logic::authz::AuthzError::ChannelNotFound
                );
                ws_logic::format_subscribe_error(&client_message, destination, permanent)
            } else {
                ws_logic::format_stomp_error(&e.to_string(), None)
            };
            let _ = tx_internal.send(error_msg).await;
            false
        }
    }
}

async fn handle_socket(socket: WebSocket, state: AppState, user_id: Uuid, username: String) {
    let (mut sender, mut receiver) = socket.split();
    let (tx_internal, mut rx_internal) = tokio::sync::mpsc::channel::<String>(100);

    let ctx = WsContext {
        user_id,
        username: username.clone(),
    };

    let send_task = tokio::spawn(async move {
        while let Some(msg) = rx_internal.recv().await {
             if sender.send(Message::Text(msg)).await.is_err() {
                 break;
             }
        }
    });

    let mut active_subscriptions = std::collections::HashSet::new();
    let mut verified_channels = std::collections::HashSet::new();

    while let Some(msg) = receiver.next().await {
        if let Ok(msg) = msg {
            match msg {
                Message::Text(text) => {
                    let command = stomp::parse(&text);
                    let actions = ws_logic::decide(command, &ctx);

                    for action in actions {
                        match action {
                            WsAction::SendToClient(response) => {
                                let _ = tx_internal.send(response).await;
                            }
                            WsAction::Subscribe(channel_name, last_seen_seq) => {
                                let destination = format!("/topic/{}", channel_name);
                                if !ensure_channel_verified(
                                    &state,
                                    user_id,
                                    &channel_name,
                                    &mut verified_channels,
                                    &tx_internal,
                                    Some(&destination),
                                )
                                .await
                                {
                                    continue;
                                }

                                if active_subscriptions.contains(&channel_name) {
                                    tracing::debug!("Already subscribed to channel: {}", channel_name);
                                } else {
                                    match ws_logic::handle_subscribe(
                                        channel_name.clone(),
                                        last_seen_seq,
                                        user_id,
                                        &state,
                                        &tx_internal,
                                    )
                                    .await
                                    {
                                        Ok(()) => {
                                            active_subscriptions.insert(channel_name);
                                        }
                                        Err(e) => {
                                            tracing::error!(
                                                "WebSocket: subscription failed for channel {}: {}",
                                                channel_name,
                                                e
                                            );
                                            let permanent = matches!(
                                                &e,
                                                crate::logic::ws_logic::WsError::ChannelNotFound(_)
                                            );
                                            let error_msg = ws_logic::format_subscribe_error(
                                                "Subscription failed",
                                                &destination,
                                                permanent,
                                            );
                                            let _ = tx_internal.send(error_msg).await;
                                        }
                                    }
                                }
                            }
                            WsAction::PublishToNats(subject, body, message_id, channel_name) => {
                                if !ensure_channel_verified(
                                    &state,
                                    user_id,
                                    &channel_name,
                                    &mut verified_channels,
                                    &tx_internal,
                                    None,
                                )
                                .await
                                {
                                    continue;
                                }

                                if let Err(e) = ws_logic::process_and_publish_message(subject, body, message_id, ctx.user_id, &ctx.username, &channel_name, &state).await {
                                     let error_msg = ws_logic::format_stomp_error(&e.to_string(), None);
                                     let _ = tx_internal.send(error_msg).await;
                                 }
                            }
                            WsAction::PublishReadMarker(channel_name, message_id) => {
                                if !ensure_channel_verified(
                                    &state,
                                    user_id,
                                    &channel_name,
                                    &mut verified_channels,
                                    &tx_internal,
                                    None,
                                )
                                .await
                                {
                                    continue;
                                }

                                if let Err(e) = ws_logic::publish_read_marker(&channel_name, user_id, message_id, &state).await {
                                    let error_msg = ws_logic::format_stomp_error(&e.to_string(), None);
                                    let _ = tx_internal.send(error_msg).await;
                                }
                            }
                            WsAction::SendReceipt(receipt_id) => {
                                let response = format!("RECEIPT\nreceipt-id:{}\n\n\0", receipt_id);
                                let _ = tx_internal.send(response).await;
                            }
                            WsAction::Error(message, receipt_id) => {
                                let error_msg = ws_logic::format_stomp_error(&message, receipt_id.as_deref());
                                let _ = tx_internal.send(error_msg).await;
                            }
                            WsAction::None => {}
                        }
                    }
                }
                Message::Close(_) => {
                    break;
                }
                _ => {}
            }
        } else {
            break;
        }
    }

    send_task.abort();
}
