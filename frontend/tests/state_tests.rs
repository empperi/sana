use frontend::state::*;
use frontend::logic::{ChatState, ChatAction, LightboxImage};
use frontend::types::{Channel, ChannelEntry};
use uuid::Uuid;
use chrono::Utc;
use std::rc::Rc;

#[test]
fn test_chat_action_set_channels() {
    let state = Rc::new(ChatState::new());
    let channels = vec![
        Channel {
            id: Uuid::new_v4(),
            name: "General".to_string(),
            is_private: false,
            created_at: Utc::now(),
        },
        Channel {
            id: Uuid::new_v4(),
            name: "Rust".to_string(),
            is_private: false,
            created_at: Utc::now(),
        },
    ];
    
    let action = ChatAction::SetChannels(channels);
    let new_state = reducer(state, action);
    
    assert_eq!(new_state.channels.len(), 2);
    assert!(new_state.channels.contains(&"General".to_string()));
    assert!(new_state.channels.contains(&"Rust".to_string()));
}

#[test]
fn test_chat_action_switch_channel() {
    let mut state = ChatState::new();
    state.channels.push("General".to_string());
    state.channels.push("Rust".to_string());
    let state = Rc::new(state);
    
    let action = ChatAction::SelectChannel("Rust".to_string());
    let new_state = reducer(state, action);
    
    assert_eq!(new_state.current_channel, "Rust");
}

#[test]
fn test_attachment_actions() {
    let state = Rc::new(ChatState::new());
    
    let att1 = frontend::types::AttachmentMeta {
        id: Uuid::new_v4(),
        original_filename: "test1.png".to_string(),
        file_size: 1024,
        mime_type: "image/png".to_string(),
    };
    
    let att2 = frontend::types::AttachmentMeta {
        id: Uuid::new_v4(),
        original_filename: "test2.pdf".to_string(),
        file_size: 2048,
        mime_type: "application/pdf".to_string(),
    };

    // Add first attachment
    let new_state = reducer(state, ChatAction::AddPendingAttachment(att1.clone()));
    assert_eq!(new_state.pending_attachments.len(), 1);
    assert_eq!(new_state.pending_attachments[0].id, att1.id);

    // Add second attachment
    let new_state = reducer(new_state, ChatAction::AddPendingAttachment(att2.clone()));
    assert_eq!(new_state.pending_attachments.len(), 2);
    
    // Set error
    let new_state = reducer(new_state, ChatAction::SetAttachmentError(Some("Too large".to_string())));
    assert_eq!(new_state.attachment_error, Some("Too large".to_string()));

    // Remove first attachment
    let new_state = reducer(new_state, ChatAction::RemovePendingAttachment(att1.id));
    assert_eq!(new_state.pending_attachments.len(), 1);
    assert_eq!(new_state.pending_attachments[0].id, att2.id);

    // Clear all
    let new_state = reducer(new_state, ChatAction::ClearPendingAttachments);
    assert!(new_state.pending_attachments.is_empty());
}

#[test]
fn test_open_image_lightbox_sets_state() {
    let state = Rc::new(ChatState::new());
    let action = ChatAction::OpenImageLightbox {
        url: "/api/attachments/abc".into(),
        alt: "photo.png".into(),
    };
    let new_state = reducer(state, action);
    assert_eq!(
        new_state.lightbox_image,
        Some(LightboxImage {
            url: "/api/attachments/abc".into(),
            alt: "photo.png".into(),
        })
    );
}

#[test]
fn test_close_image_lightbox_clears_state() {
    let mut state = ChatState::new();
    state.lightbox_image = Some(LightboxImage {
        url: "/api/attachments/abc".into(),
        alt: "photo.png".into(),
    });
    let state = Rc::new(state);
    let action = ChatAction::CloseImageLightbox;
    let new_state = reducer(state, action);
    assert!(new_state.lightbox_image.is_none());
}

#[test]
fn test_open_image_lightbox_replaces_existing() {
    let mut state = ChatState::new();
    state.lightbox_image = Some(LightboxImage {
        url: "/api/attachments/old".into(),
        alt: "old.png".into(),
    });
    let state = Rc::new(state);
    let action = ChatAction::OpenImageLightbox {
        url: "/api/attachments/new".into(),
        alt: "new.png".into(),
    };
    let new_state = reducer(state, action);
    assert_eq!(
        new_state.lightbox_image,
        Some(LightboxImage {
            url: "/api/attachments/new".into(),
            alt: "new.png".into(),
        })
    );
}

#[test]
fn test_subscription_failure_state_and_success_cleanup() {
    let state = Rc::new(ChatState::new());
    let state = reducer(
        state,
        ChatAction::SubscriptionFailed {
            channel: "general".to_string(),
            message: "not a member".to_string(),
        },
    );
    assert_eq!(
        state.failed_subscriptions.get("general"),
        Some(&"not a member".to_string())
    );

    let state = reducer(state, ChatAction::AddSubscribedChannel("general".to_string()));
    assert!(!state.failed_subscriptions.contains_key("general"));
    assert!(state.subscribed_channels.contains("general"));
}

#[test]
fn test_close_image_lightbox_is_noop_when_already_closed() {
    let state = Rc::new(ChatState::new());
    let action = ChatAction::CloseImageLightbox;
    let new_state = reducer(state, action);
    assert!(new_state.lightbox_image.is_none());
    assert_eq!(*new_state, ChatState::new());
}

#[test]
fn test_logout_resets_all_user_state() {
    let state = Rc::new(populated_chat_state());
    let generation = state.generation;

    let new_state = reducer(state, ChatAction::Logout);

    assert_eq!(
        *new_state,
        ChatState {
            generation: generation + 1,
            ..ChatState::new()
        }
    );
}

#[test]
fn test_logout_rejects_stale_async_action_and_allows_next_user() {
    let state = Rc::new(ChatState::new());
    let old_generation = state.generation;
    let logged_out = reducer(state, ChatAction::Logout);
    let new_generation = logged_out.generation;

    let stale = reducer(
        logged_out,
        ChatAction::IfGeneration {
            generation: old_generation,
            action: Box::new(ChatAction::SetChannels(vec![test_channel("Old")])),
        },
    );
    assert!(stale.channels.is_empty());
    assert_eq!(stale.generation, new_generation);

    let logged_in = reducer(
        stale,
        ChatAction::IfGeneration {
            generation: new_generation,
            action: Box::new(ChatAction::SetUserInfo {
                username: "Bob".to_string(),
                user_id: Uuid::new_v4(),
            }),
        },
    );
    assert_eq!(logged_in.username, "Bob");
    assert!(logged_in.messages.is_empty());
    assert!(logged_in.pending_attachments.is_empty());
}

#[test]
fn test_stale_join_completion_does_not_add_channel() {
    let state = Rc::new(ChatState::new());
    let old_generation = state.generation;
    let logged_out = reducer(state, ChatAction::Logout);

    let stale = reducer(
        logged_out,
        ChatAction::IfGeneration {
            generation: old_generation,
            action: Box::new(ChatAction::JoinChannel(test_channel("Old"))),
        },
    );

    assert!(stale.channels.is_empty());
    assert!(stale.channel_id_map.is_empty());
}

fn populated_chat_state() -> ChatState {
    let mut state = ChatState::new();
    state.channels = vec!["General".to_string(), "Rust".to_string()];
    state.channel_id_map.insert("Rust".to_string(), Uuid::new_v4());
    state.pending_channels.insert("Pending".to_string());
    state.current_channel = "Rust".to_string();
    state.username = "Alice".to_string();
    state.user_id = Uuid::new_v4();
    state.messages.insert(
        "Rust".to_string(),
        vec![ChannelEntry::UserJoined {
            id: Uuid::new_v4(),
            user_id: state.user_id,
            username: "Alice".to_string(),
            timestamp: Utc::now(),
        }],
    );
    state.last_read_message_map.insert("Rust".to_string(), Some(Uuid::new_v4()));
    state.last_read_message_index.insert("Rust".to_string(), Some(0));
    state.unread_channels.insert("Rust".to_string());
    state.subscribed_channels.insert("Rust".to_string());
    state.failed_subscriptions.insert("Rust".to_string(), "failed".to_string());
    state.connection_status = frontend::services::websocket::ConnectionStatus::Connected;
    state.pending_attachments.push(frontend::types::AttachmentMeta {
        id: Uuid::new_v4(),
        original_filename: "private.txt".to_string(),
        file_size: 10,
        mime_type: "text/plain".to_string(),
    });
    state.attachment_error = Some("attachment failed".to_string());
    state.lightbox_image = Some(LightboxImage {
        url: "/private".to_string(),
        alt: "private".to_string(),
    });
    state
}

fn test_channel(name: &str) -> Channel {
    Channel {
        id: Uuid::new_v4(),
        name: name.to_string(),
        is_private: false,
        created_at: Utc::now(),
    }
}

