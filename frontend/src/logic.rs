use std::collections::{HashMap, HashSet};
use crate::types::{ChatMessage, Channel, ChannelEntry, AttachmentMeta, MessageType};
use crate::services::websocket::{WebSocketService, ConnectionStatus, StompClient, SendError};
use crate::stomp;
use uuid::Uuid;
use yew::prelude::*;
use gloo_net::http::Request;
use web_sys::RequestCredentials;
use std::rc::Rc;
use std::cell::RefCell;
use chrono::Utc;

fn finalize_channel_join(
    channel: Channel,
    dispatch: &Callback<ChatAction>,
    ws_service: &Rc<RefCell<Option<Rc<WebSocketService>>>>,
    on_success: &Callback<String>,
) {
    dispatch.emit(ChatAction::JoinChannel(channel.clone()));

    if let Some(service) = &*ws_service.borrow() {
        let frame = stomp::create_subscribe_frame(&channel.name, None, None);
        if let Err(error) = service.try_send(frame) {
            web_sys::console::error_1(
                &format!("Failed to subscribe to {}: {}", channel.name, error.message).into(),
            );
        }
    }

    on_success.emit(channel.name);
}

pub async fn create_channel(
    name: String, 
    dispatch: Callback<ChatAction>, 
    ws_service: Rc<RefCell<Option<Rc<WebSocketService>>>>,
    on_success: Callback<String>
) {
    let payload = serde_json::json!({
        "name": name
    });

    let resp = match Request::post("/api/channels")
        .credentials(RequestCredentials::Include)
        .json(&payload)
        .unwrap()
        .send()
        .await 
    {
        Ok(r) => r,
        Err(e) => {
            gloo_console::error!(format!("Network error creating channel: {}", e));
            return;
        }
    };

    if resp.status() != 201 {
        gloo_console::error!(format!("Failed to create channel: server returned {}", resp.status()));
        return;
    }

    match resp.json::<Channel>().await {
        Ok(channel) => {
            finalize_channel_join(channel, &dispatch, &ws_service, &on_success);
        },
        Err(e) => {
            gloo_console::error!(format!("Failed to parse created channel: {}", e));
        }
    }
}

pub async fn join_channel(
    channel: Channel, 
    dispatch: Callback<ChatAction>, 
    ws_service: Rc<RefCell<Option<Rc<WebSocketService>>>>,
    on_success: Callback<String>
) {
    let payload = serde_json::json!({
        "channel_id": channel.id
    });

    let resp = match Request::post("/api/channels/join")
        .credentials(RequestCredentials::Include)
        .json(&payload)
        .unwrap()
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            gloo_console::error!(format!("Network error joining channel: {}", e));
            return;
        }
    };

    if resp.status() != 200 {
        gloo_console::error!(format!("Failed to join channel: server returned {}", resp.status()));
        return;
    }

    finalize_channel_join(channel, &dispatch, &ws_service, &on_success);
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct LightboxImage {
    pub url: String,
    pub alt: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChatState {
    pub channels: Vec<String>,
    pub channel_id_map: HashMap<String, Uuid>,
    pub pending_channels: HashSet<String>,
    pub current_channel: String,
    pub username: String,
    pub user_id: Uuid,
    pub messages: HashMap<String, Vec<ChannelEntry>>,
    pub last_read_message_map: HashMap<String, Option<Uuid>>,
    pub last_read_message_index: HashMap<String, Option<usize>>,
    pub unread_channels: HashSet<String>,
    pub subscribed_channels: HashSet<String>,
    pub failed_subscriptions: HashMap<String, String>,
    pub connection_status: ConnectionStatus,
    pub pending_attachments: Vec<AttachmentMeta>,
    pub attachment_error: Option<String>,
    pub lightbox_image: Option<LightboxImage>,
    pub generation: u64,
}

#[derive(Clone, PartialEq, Debug)]
pub enum ChatAction {
    Logout,
    IfGeneration {
        generation: u64,
        action: Box<ChatAction>,
    },
    HandleMessage { channel: String, entry: ChannelEntry },
    PrependHistory { channel: String, history: Vec<ChannelEntry> },
    HandleSystemMessage(String),
    SelectChannel(String),
    SetConnectionStatus(ConnectionStatus),
    SetUserInfo { username: String, user_id: Uuid },
    SetChannels(Vec<Channel>),
    JoinChannel(Channel),
    AddPendingChannel(String),
    AddPendingMessage { channel: String, msg: ChatMessage },
    AddSubscribedChannel(String),
    SubscriptionFailed { channel: String, message: String },
    ClearSubscriptions,
    AddPendingAttachment(AttachmentMeta),
    RemovePendingAttachment(Uuid),
    ClearPendingAttachments,
    SetAttachmentError(Option<String>),
    OpenImageLightbox { url: String, alt: String },
    CloseImageLightbox,
}

impl Default for ChatState {
    fn default() -> Self {
        Self::new()
    }
}

impl ChatState {
    pub fn new() -> Self {
        Self {
            channels: Vec::new(),
            channel_id_map: HashMap::new(),
            pending_channels: HashSet::new(),
            current_channel: "General".to_string(), // Keep as default selection
            username: String::new(),
            user_id: Uuid::nil(),
            messages: HashMap::new(),
            last_read_message_map: HashMap::new(),
            last_read_message_index: HashMap::new(),
            unread_channels: HashSet::new(),
            subscribed_channels: HashSet::new(),
            failed_subscriptions: HashMap::new(),
            connection_status: ConnectionStatus::Disconnected,
            pending_attachments: Vec::new(),
            attachment_error: None,
            lightbox_image: None,
            generation: 0,
        }
    }

    pub fn logout(&mut self) {
        let generation = self.generation + 1;
        *self = Self::new();
        self.generation = generation;
    }

    pub fn open_lightbox(&mut self, url: String, alt: String) {
        self.lightbox_image = Some(LightboxImage { url, alt });
    }

    pub fn close_lightbox(&mut self) {
        self.lightbox_image = None;
    }

    pub fn handle_message(&mut self, channel: String, entry: ChannelEntry) {
        match entry {
            ChannelEntry::Metadata { last_read_message_id } => {
                self.last_read_message_map.insert(channel.clone(), last_read_message_id);
                self.update_read_index(&channel);
            }
            ChannelEntry::Batch(entries) => {
                for e in entries {
                    self.handle_single_entry(&channel, e);
                }
            }
            ChannelEntry::ReadMarker { user_id, message_id } => {
                if user_id == self.user_id {
                    self.last_read_message_map.insert(channel.clone(), Some(message_id));
                    self.update_read_index(&channel);
                }
            }
            _ => {
                self.handle_single_entry(&channel, entry);
            }
        }
    }

    fn update_read_index(&mut self, channel: &str) {
        let last_id = self.last_read_message_map.get(channel).cloned().flatten();
        let messages = self.messages.get(channel);
        
        let index = if let (Some(id), Some(msgs)) = (last_id, messages) {
            msgs.iter().position(|e| {
                match e {
                    ChannelEntry::Message(m) => m.id == id,
                    ChannelEntry::UserJoined { id: eid, .. } => *eid == id,
                    _ => false,
                }
            })
        } else {
            None
        };

        self.last_read_message_index.insert(channel.to_string(), index);
        self.recalculate_unread(channel);
    }

    fn recalculate_unread(&mut self, channel: &str) {
        if channel == self.current_channel {
            self.unread_channels.remove(channel);
            return;
        }

        let msgs = self.messages.get(channel);
        let read_idx = self.last_read_message_index.get(channel).cloned().flatten();

        let has_unread = match (msgs, read_idx) {
            (Some(msgs), Some(idx)) => {
                // If the last read message is not the last message in the list
                idx < msgs.len() - 1
            }
            (Some(msgs), None) => !msgs.is_empty(),
            _ => false,
        };

        if has_unread {
            self.unread_channels.insert(channel.to_string());
        } else {
            self.unread_channels.remove(channel);
        }
    }

    fn handle_single_entry(&mut self, channel: &str, entry: ChannelEntry) {
        let messages = self.messages.entry(channel.to_string()).or_default();
        
        let entry_id = match &entry {
            ChannelEntry::Message(m) => m.id,
            ChannelEntry::UserJoined { id, .. } => *id,
            _ => return, // Should not happen here
        };

        // Find existing message by ID
        if let Some(pos) = messages.iter().position(|e| {
            let id = match e {
                ChannelEntry::Message(m) => m.id,
                ChannelEntry::UserJoined { id, .. } => *id,
                _ => Uuid::nil(),
            };
            id == entry_id
        }) {
            // Update if the existing message is pending or if the new one has a sequence number
            let should_update = match (&messages[pos], &entry) {
                (ChannelEntry::Message(old), ChannelEntry::Message(new)) => {
                    old.pending || (old.seq.is_none() && new.seq.is_some())
                },
                _ => false, // Non-message entries are idempotent based on ID
            };

            if should_update {
                messages[pos] = entry;
            }
        } else {
            // New message, add it
            messages.push(entry);
        }
        
        self.update_read_index(channel);
    }

    pub fn prepend_historical_messages(&mut self, channel: String, mut history: Vec<ChannelEntry>) {
        let messages = self.messages.entry(channel.clone()).or_default();
        
        // The REST API returns messages in DESC order (newest of history first).
        // We want them in ASC order in our state.
        history.reverse();

        let mut new_entries = Vec::new();
        for entry in history {
            let entry_id = match &entry {
                ChannelEntry::Message(m) => m.id,
                ChannelEntry::UserJoined { id, .. } => *id,
                _ => continue, // REST API shouldn't return Metadata or Batch
            };
            
            // Deduplicate: check if it already exists
            let exists = messages.iter().any(|e| {
                let id = match e {
                    ChannelEntry::Message(m) => m.id,
                    ChannelEntry::UserJoined { id, .. } => *id,
                    _ => Uuid::nil(),
                };
                id == entry_id
            });
            
            if !exists {
                new_entries.push(entry);
            }
        }
        
        // Prepend non-duplicate historical messages
        // Since history is older, they go to the beginning.
        // We assume 'history' is already sorted chronologically (oldest to newest among the batch).
        if !new_entries.is_empty() {
            new_entries.append(messages);
            *messages = new_entries;
            self.update_read_index(&channel);
        }
    }

    pub fn handle_system_message(&mut self, body: String) -> Option<String> {
        if let Ok(channel) = serde_json::from_str::<Channel>(&body) {
            let name = channel.name.clone();
            let is_already_joined = self.channels.contains(&name);
            let is_pending = self.pending_channels.contains(&name);

            // Update metadata map regardless
            self.channel_id_map.insert(name.clone(), channel.id);

            if is_pending {
                // If it was a channel we just created, keep it in the list and clear pending status
                self.pending_channels.remove(&name);
                return None; 
            }

            if !is_already_joined {
                return None;
            }
        }
        None
    }

    pub fn switch_channel(&mut self, channel: String) {
        let old_channel = self.current_channel.clone();
        self.current_channel = channel.clone();
        self.unread_channels.remove(&channel);
        self.recalculate_unread(&old_channel);
    }

    pub fn set_connection_status(&mut self, status: ConnectionStatus) {
        self.connection_status = status;
    }

    pub fn set_user_info(&mut self, username: String, user_id: Uuid) {
        self.username = username;
        self.user_id = user_id;
    }
    
    pub fn set_channels(&mut self, channels: Vec<Channel>) {
        self.channels = channels.iter().map(|c| c.name.clone()).collect();
        self.channel_id_map = channels.into_iter().map(|c| (c.name, c.id)).collect();
        
        // Ensure "General" is always present if for some reason it's missing from API
        if !self.channels.iter().any(|c| c == "General") {
            self.channels.insert(0, "General".to_string());
            let gen_id = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
            self.channel_id_map.insert("General".to_string(), gen_id);
        }
    }

    pub fn join_channel(&mut self, channel: Channel) {
        if !self.channels.contains(&channel.name) {
            self.channels.push(channel.name.clone());
            self.channel_id_map.insert(channel.name, channel.id);
        }
    }

    pub fn add_pending_channel(&mut self, name: String) {
        if !self.channels.contains(&name) {
            self.channels.push(name.clone());
            self.pending_channels.insert(name);
        }
    }

    pub fn add_pending_message(&mut self, channel: String, msg: ChatMessage) {
        let messages = self.messages.entry(channel).or_default();
        messages.push(ChannelEntry::Message(msg));
    }

    pub fn add_pending_attachment(&mut self, attachment: AttachmentMeta) {
        self.pending_attachments.push(attachment);
    }

    pub fn remove_pending_attachment(&mut self, id: Uuid) {
        self.pending_attachments.retain(|a| a.id != id);
    }

    pub fn clear_pending_attachments(&mut self) {
        self.pending_attachments.clear();
    }

    pub fn set_attachment_error(&mut self, error: Option<String>) {
        self.attachment_error = error;
    }
}

pub fn handle_send_message<C: StompClient>(
    text: String,
    state: &ChatState,
    dispatch: &Callback<ChatAction>,
    client: Option<&C>,
) -> Result<(), SendError> {
    let message_id = Uuid::new_v4();
    let channel_name = state.current_channel.clone();
    let channel_id = state
        .channel_id_map
        .get(&channel_name)
        .cloned()
        .unwrap_or_else(Uuid::nil);
    let payload_str = if state.pending_attachments.is_empty() {
        text.clone()
    } else {
        let attachment_ids: Vec<Uuid> = state.pending_attachments.iter().map(|a| a.id).collect();
        serde_json::json!({
            "message": text.clone(),
            "attachment_ids": attachment_ids
        })
        .to_string()
    };
    let frame = stomp::create_send_frame(&channel_name, &message_id.to_string(), &payload_str);
    let Some(client) = client else {
        return Err(SendError {
            frame,
            message: "WebSocket service unavailable".to_string(),
        });
    };
    client.try_send(frame)?;

    let pending_msg = ChatMessage {
        id: message_id,
        channel_id,
        user_id: state.user_id,
        user: state.username.clone(),
        timestamp: Utc::now(),
        message: text,
        pending: true,
        seq: None,
        msg_type: MessageType::Chat,
        attachments: state.pending_attachments.clone(),
    };
    dispatch.emit(ChatAction::AddPendingMessage {
        channel: channel_name,
        msg: pending_msg,
    });
    dispatch.emit(ChatAction::ClearPendingAttachments);
    Ok(())
}

pub fn handle_attachment_upload_result(
    result: Result<AttachmentMeta, String>,
    dispatch: Callback<ChatAction>,
    generation: u64,
) {
    let dispatch = dispatch_for_generation(dispatch, generation);
    match result {
        Ok(meta) => dispatch.emit(ChatAction::AddPendingAttachment(meta)),
        Err(error) => dispatch.emit(ChatAction::SetAttachmentError(Some(error))),
    }
}

pub fn dispatch_for_generation(
    dispatch: Callback<ChatAction>,
    generation: u64,
) -> Callback<ChatAction> {
    Callback::from(move |action| {
        dispatch.emit(ChatAction::IfGeneration {
            generation,
            action: Box::new(action),
        });
    })
}
