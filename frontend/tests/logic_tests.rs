use frontend::logic::*;
use frontend::types::{AttachmentMeta, ChatMessage, Channel, ChannelEntry, MessageType};
use frontend::services::websocket::{SendError, StompClient, TestStompClient};
use uuid::Uuid;
use chrono::Utc;
use std::cell::RefCell;
use std::rc::Rc;
use yew::prelude::Callback;

#[test]
fn test_initial_state() {
    let state = ChatState::new();
    assert_eq!(state.channels, Vec::<String>::new());
    assert_eq!(state.current_channel, "General");
}

#[test]
fn test_handle_message_current_channel() {
    let mut state = ChatState::new();
    let msg = ChatMessage {
        id: Uuid::new_v4(),
        channel_id: Uuid::new_v4(),
        user_id: Uuid::new_v4(),
        user: "Alice".to_string(),
        timestamp: Utc::now(),
        message: "hi".to_string(),
        pending: false,
        seq: None,
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };
    let entry = ChannelEntry::Message(msg.clone());
    
    state.handle_message("General".to_string(), entry.clone());
    
    assert_eq!(state.messages.get("General").unwrap()[0], entry);
    assert!(state.unread_channels.is_empty());
}


#[test]
fn test_prepend_historical_messages() {
    let mut state = ChatState::new();
    let channel_id = Uuid::new_v4();
    state.channel_id_map.insert("General".to_string(), channel_id);

    let msg1 = ChatMessage {
        id: Uuid::new_v4(),
        channel_id,
        user_id: Uuid::new_v4(),
        user: "Alice".to_string(),
        timestamp: Utc::now() - chrono::Duration::minutes(20),
        message: "msg 1 (oldest)".to_string(),
        pending: false,
        seq: Some(1),
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };
    let msg2 = ChatMessage {
        id: Uuid::new_v4(),
        channel_id,
        user_id: Uuid::new_v4(),
        user: "Alice".to_string(),
        timestamp: Utc::now() - chrono::Duration::minutes(10),
        message: "msg 2 (middle)".to_string(),
        pending: false,
        seq: Some(2),
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };
    let msg3 = ChatMessage {
        id: Uuid::new_v4(),
        channel_id,
        user_id: Uuid::new_v4(),
        user: "Bob".to_string(),
        timestamp: Utc::now(),
        message: "msg 3 (newest)".to_string(),
        pending: false,
        seq: Some(3),
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };

    // Add msg3 first (simulating what's already in the channel)
    state.handle_message("General".to_string(), ChannelEntry::Message(msg3.clone()));

    // Prepend msg2 and msg1 in DESC order (simulating REST API response: newest of history first)
    let history = vec![
        ChannelEntry::Message(msg2.clone()),
        ChannelEntry::Message(msg1.clone()),
    ];
    state.prepend_historical_messages("General".to_string(), history);

    let msgs = state.messages.get("General").unwrap();
    assert_eq!(msgs.len(), 3);

    // Final order should be ASC: msg1, msg2, msg3
    if let ChannelEntry::Message(m1) = &msgs[0] {
        assert_eq!(m1.message, "msg 1 (oldest)");
    } else { panic!("expected message 1"); }

    if let ChannelEntry::Message(m2) = &msgs[1] {
        assert_eq!(m2.message, "msg 2 (middle)");
    } else { panic!("expected message 2"); }

    if let ChannelEntry::Message(m3) = &msgs[2] {
        assert_eq!(m3.message, "msg 3 (newest)");
    } else { panic!("expected message 3"); }
}

#[test]
fn test_handle_message_other_channel() {
    let mut state = ChatState::new();
    state.channels.push("other".to_string());
    let msg = ChatMessage {
        id: Uuid::new_v4(),
        channel_id: Uuid::new_v4(),
        user_id: Uuid::new_v4(),
        user: "Alice".to_string(),
        timestamp: Utc::now(),
        message: "hi".to_string(),
        pending: false,
        seq: None,
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };
    let entry = ChannelEntry::Message(msg);
    
    state.handle_message("other".to_string(), entry);
    assert!(state.unread_channels.contains("other"));
}

#[test]
fn test_switch_channel_clears_unread() {
    let mut state = ChatState::new();
    state.unread_channels.insert("General".to_string());
    state.switch_channel("General".to_string());
    assert!(state.unread_channels.is_empty());
}

#[test]
fn test_handle_system_message_updates_metadata_only() {
    let mut state = ChatState::new();
    let channel = Channel {
        id: Uuid::new_v4(),
        name: "new-room".to_string(),
        is_private: false,
        created_at: Utc::now(),
    };
    let payload = serde_json::to_string(&channel).unwrap();
    let result = state.handle_system_message(payload);
    
    // Should NOT return a channel name for subscription
    assert_eq!(result, None);
    // Should NOT be in the sidebar channels list
    assert!(!state.channels.contains(&"new-room".to_string()));
    // SHOULD be in the metadata map for when the user decides to join
    assert_eq!(state.channel_id_map.get("new-room"), Some(&channel.id));
}

#[test]
fn test_channel_creation_pending_and_confirmation() {
    let mut state = ChatState::new();
    let channel_name = "local-room".to_string();
    
    // 1. User creates channel locally
    state.add_pending_channel(channel_name.clone());
    assert!(state.channels.contains(&channel_name));
    assert!(state.pending_channels.contains(&channel_name));

    // 2. Backend confirms channel via NATS/STOMP
    let confirmed_id = Uuid::new_v4();
    let channel = Channel {
        id: confirmed_id,
        name: channel_name.clone(),
        is_private: false,
        created_at: Utc::now(),
    };
    let payload = serde_json::to_string(&channel).unwrap();
    let result = state.handle_system_message(payload);

    // 3. State should be updated, but result should be None because we already have it
    assert_eq!(result, None);
    assert!(state.channels.contains(&channel_name));
    assert!(!state.pending_channels.contains(&channel_name));
    assert_eq!(state.channel_id_map.get(&channel_name), Some(&confirmed_id));
}

#[test]
fn test_handle_system_message_ignore_duplicates() {
    let mut state = ChatState::new();
    let channel = Channel {
        id: Uuid::new_v4(),
        name: "General".to_string(),
        is_private: false,
        created_at: Utc::now(),
    };
    let payload = serde_json::to_string(&channel).unwrap();
    
    // Should return None because "General" already exists
    let result = state.handle_system_message(payload);
    assert_eq!(result, None);
}

#[test]
fn test_set_channels() {
    let mut state = ChatState::new();
    let c1 = Channel {
        id: Uuid::new_v4(),
        name: "test-1".to_string(),
        is_private: false,
        created_at: Utc::now(),
    };
    
    state.set_channels(vec![c1.clone()]);
    
    assert!(state.channels.contains(&"test-1".to_string()));
    assert!(state.channels.contains(&"General".to_string())); // Should be preserved
    assert_eq!(state.channel_id_map.get("test-1"), Some(&c1.id));
}

#[test]
fn test_join_channel() {
    let mut state = ChatState::new();
    let c1 = Channel {
        id: Uuid::new_v4(),
        name: "new-joined".to_string(),
        is_private: false,
        created_at: Utc::now(),
    };
    
    state.join_channel(c1.clone());
    
    assert!(state.channels.contains(&"new-joined".to_string()));
    assert_eq!(state.channel_id_map.get("new-joined"), Some(&c1.id));
}

#[test]
fn test_pending_message_replacement_different_user_id() {
    let mut state = ChatState::new();
    let msg_id = Uuid::new_v4();
    let pending = ChatMessage {
        id: msg_id,
        channel_id: Uuid::new_v4(),
        user_id: Uuid::new_v4(),
        user: "User9999".to_string(),
        timestamp: Utc::now(),
        message: "hi".to_string(),
        pending: true,
        seq: None,
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };
    state.add_pending_message("General".to_string(), pending);
    
    // On reconnect, we might get a different user_id
    let confirmed_msg = ChatMessage {
        id: msg_id,
        channel_id: Uuid::new_v4(),
        user_id: Uuid::new_v4(),
        user: "User1111".to_string(),
        timestamp: Utc::now(),
        message: "hi".to_string(),
        pending: false,
        seq: None,
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };
    let confirmed_entry = ChannelEntry::Message(confirmed_msg.clone());
    state.handle_message("General".to_string(), confirmed_entry.clone());
    
    let entries = state.messages.get("General").unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0], confirmed_entry);
    
    if let ChannelEntry::Message(ref m) = entries[0] {
        assert!(!m.pending);
        assert_eq!(m.user, "User1111");
    } else {
        panic!("Expected Message variant");
    }
}

#[test]
fn test_message_update_with_seq() {
    let mut state = ChatState::new();
    let msg_id = Uuid::new_v4();
    let initial_msg = ChatMessage {
        id: msg_id,
        channel_id: Uuid::new_v4(),
        user_id: Uuid::new_v4(),
        user: "Alice".to_string(),
        timestamp: Utc::now(),
        message: "hello".to_string(),
        pending: false,
        seq: None,
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };
    state.handle_message("General".to_string(), ChannelEntry::Message(initial_msg));
    
    let updated_msg = ChatMessage {
        id: msg_id,
        channel_id: Uuid::new_v4(),
        user_id: Uuid::new_v4(),
        user: "Alice".to_string(),
        timestamp: Utc::now(),
        message: "hello".to_string(),
        pending: false,
        seq: Some(123),
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };
    let updated_entry = ChannelEntry::Message(updated_msg);
    state.handle_message("General".to_string(), updated_entry.clone());
    
    let entries = state.messages.get("General").unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0], updated_entry);
    
    if let ChannelEntry::Message(ref m) = entries[0] {
        assert_eq!(m.seq, Some(123));
    } else {
        panic!("Expected Message variant");
    }
}

#[test]
fn test_prepend_historical_messages_overlapping_deduplication() {
    let mut state = ChatState::new();
    let channel_id = Uuid::new_v4();
    state.channel_id_map.insert("General".to_string(), channel_id);

    let msg1 = ChatMessage {
        id: Uuid::new_v4(),
        channel_id,
        user_id: Uuid::new_v4(),
        user: "Alice".to_string(),
        timestamp: Utc::now() - chrono::Duration::minutes(20),
        message: "msg 1".to_string(),
        pending: false,
        seq: Some(1),
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };
    let msg2 = ChatMessage {
        id: Uuid::new_v4(),
        channel_id,
        user_id: Uuid::new_v4(),
        user: "Alice".to_string(),
        timestamp: Utc::now() - chrono::Duration::minutes(10),
        message: "msg 2".to_string(),
        pending: false,
        seq: Some(2),
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };

    // Add msg2 first
    state.handle_message("General".to_string(), ChannelEntry::Message(msg2.clone()));

    // Prepend msg1 and msg2 (overlapping)
    let history = vec![
        ChannelEntry::Message(msg2.clone()),
        ChannelEntry::Message(msg1.clone()),
    ];
    state.prepend_historical_messages("General".to_string(), history);

    let msgs = state.messages.get("General").unwrap();
    assert_eq!(msgs.len(), 2); // Should not have 3 messages

    // Order should be ASC: msg1, msg2
    if let ChannelEntry::Message(m1) = &msgs[0] {
        assert_eq!(m1.id, msg1.id);
    } else { panic!("expected message 1"); }

    if let ChannelEntry::Message(m2) = &msgs[1] {
        assert_eq!(m2.id, msg2.id);
    } else { panic!("expected message 2"); }
}

#[test]
fn test_handle_batch_message() {
    let mut state = ChatState::new();
    let msg1 = ChatMessage {
        id: Uuid::new_v4(),
        channel_id: Uuid::new_v4(),
        user_id: Uuid::new_v4(),
        user: "A".to_string(),
        timestamp: Utc::now(),
        message: "1".to_string(),
        pending: false,
        seq: Some(1),
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };
    let msg2 = ChatMessage {
        id: Uuid::new_v4(),
        channel_id: Uuid::new_v4(),
        user_id: Uuid::new_v4(),
        user: "B".to_string(),
        timestamp: Utc::now(),
        message: "2".to_string(),
        pending: false,
        seq: Some(2),
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };
    
    let batch = ChannelEntry::Batch(vec![
        ChannelEntry::Message(msg1),
        ChannelEntry::Message(msg2),
    ]);
    
    state.handle_message("General".to_string(), batch);
    
    let entries = state.messages.get("General").unwrap();
    assert_eq!(entries.len(), 2);
}

#[test]
fn test_handle_read_marker() {
    let mut state = ChatState::new();
    let user_id = Uuid::new_v4();
    state.user_id = user_id;
    let message_id = Uuid::new_v4();
    
    // 1. Another channel has unread
    state.unread_channels.insert("other".to_string());
    
    // 2. Handle read marker for that user
    let marker = ChannelEntry::ReadMarker { user_id, message_id };
    state.handle_message("other".to_string(), marker);
    
    // 3. Metadata should be updated
    assert_eq!(state.last_read_message_map.get("other"), Some(&Some(message_id)));
    
    // 4. Since it's not the current channel, it might still be unread 
    // IF the marked message is not the last one. 
    // In this test, there are NO messages, so it should be considered read.
    assert!(!state.unread_channels.contains("other"));
}

#[test]
fn test_handle_read_marker_other_user_ignored() {
    let mut state = ChatState::new();
    state.user_id = Uuid::new_v4();
    let other_user = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    
    let marker = ChannelEntry::ReadMarker { user_id: other_user, message_id };
    state.handle_message("General".to_string(), marker);
    
    assert_eq!(state.last_read_message_map.get("General"), None);
}

#[test]
fn test_handle_send_message_missing_service_does_not_change_pending_state() {
    let mut state = ChatState::new();
    let attachment = test_attachment();
    state.pending_attachments.push(attachment.clone());
    let actions = Rc::new(RefCell::new(Vec::new()));
    let dispatch = recording_dispatch(actions.clone());

    let result = handle_send_message(
        "hello".to_string(),
        &state,
        &dispatch,
        None::<&TestStompClient>,
    );

    assert!(result.is_err());
    assert!(actions.borrow().is_empty());
    assert_eq!(state.pending_attachments, vec![attachment]);
}

#[test]
fn test_handle_send_message_persistent_failure_preserves_frame_and_state() {
    let mut state = ChatState::new();
    let attachment = test_attachment();
    state.pending_attachments.push(attachment.clone());
    let actions = Rc::new(RefCell::new(Vec::new()));
    let dispatch = recording_dispatch(actions.clone());
    let client = FailingStompClient;

    let result = handle_send_message("hello".to_string(), &state, &dispatch, Some(&client));

    let error = result.unwrap_err();
    assert_eq!(error.message, "channel closed");
    assert!(error.frame.starts_with("SEND\n"));
    assert!(error.frame.contains("hello"));
    assert!(error.frame.contains(&attachment.id.to_string()));
    assert!(actions.borrow().is_empty());
    assert_eq!(state.pending_attachments, vec![attachment]);
}

#[test]
fn test_logout_method_resets_state_and_advances_generation() {
    let mut state = ChatState::new();
    state.username = "Alice".to_string();
    state.user_id = Uuid::new_v4();
    state.pending_attachments.push(test_attachment());
    state.messages.insert("General".to_string(), Vec::new());
    let generation = state.generation;

    state.logout();

    assert_eq!(state.generation, generation + 1);
    assert_eq!(state.username, "");
    assert!(state.user_id.is_nil());
    assert!(state.pending_attachments.is_empty());
    assert!(state.messages.is_empty());
}

#[test]
fn test_handle_send_message_success_adds_pending_message_and_clears_attachments() {
    let mut state = ChatState::new();
    let attachment = test_attachment();
    state.pending_attachments.push(attachment.clone());
    let actions = Rc::new(RefCell::new(Vec::new()));
    let dispatch = recording_dispatch(actions.clone());
    let client = TestStompClient {
        sent_frames: Rc::new(RefCell::new(Vec::new())),
    };

    let result = handle_send_message("hello".to_string(), &state, &dispatch, Some(&client));

    assert!(result.is_ok());
    assert_eq!(client.sent_frames.borrow().len(), 1);
    assert_eq!(actions.borrow().len(), 2);
    assert!(matches!(actions.borrow()[0], ChatAction::AddPendingMessage { .. }));
    assert!(matches!(actions.borrow()[1], ChatAction::ClearPendingAttachments));
}

#[test]
fn test_attachment_upload_completion_uses_generation_guard() {
    let actions = Rc::new(RefCell::new(Vec::new()));
    let dispatch = recording_dispatch(actions.clone());

    handle_attachment_upload_result(Ok(test_attachment()), dispatch, 7);

    let actions = actions.borrow();
    assert_eq!(actions.len(), 1);
    match &actions[0] {
        ChatAction::IfGeneration { generation, action } => {
            assert_eq!(*generation, 7);
            assert!(matches!(action.as_ref(), ChatAction::AddPendingAttachment(_)));
        }
        other => panic!("expected generation-guarded upload action, got {other:?}"),
    }
}

struct FailingStompClient;

impl StompClient for FailingStompClient {
    fn try_send(&self, frame: String) -> Result<(), SendError> {
        Err(SendError {
            frame,
            message: "channel closed".to_string(),
        })
    }
}

fn recording_dispatch(actions: Rc<RefCell<Vec<ChatAction>>>) -> Callback<ChatAction> {
    Callback::from(move |action| actions.borrow_mut().push(action))
}

fn test_attachment() -> AttachmentMeta {
    AttachmentMeta {
        id: Uuid::new_v4(),
        original_filename: "test.txt".to_string(),
        file_size: 4,
        mime_type: "text/plain".to_string(),
    }
}
