use yew::prelude::*;
use std::rc::Rc;
use std::cell::RefCell;
use uuid::Uuid;

use crate::services::websocket::{WebSocketService, ConnectionStatus, StompClient};
use crate::types::ChannelEntry;
use crate::stomp;
use crate::state::{ChatStateContext, ChatAction};
use crate::logic::dispatch_for_generation;

#[hook]
pub fn use_chat_websocket(
    auth_check_done: bool,
) -> Rc<RefCell<Option<Rc<WebSocketService>>>> {
    let ctx = use_context::<ChatStateContext>().expect("ChatStateContext not found");
    let ws_service = use_mut_ref(|| None::<Rc<WebSocketService>>);

    {
        let dispatch = dispatch_for_generation(ctx.dispatch.clone(), ctx.state.generation);
        let ws_service_ref = ws_service.clone();

        use_effect_with(auth_check_done, move |&done| {
            if done {
                let on_message = create_on_message_callback(dispatch.clone());
                let on_system_message = create_on_system_message_callback(dispatch.clone());
                let on_connected = create_on_connected_callback(dispatch.clone());
                let on_status_change = create_on_status_change_callback(dispatch.clone(), ws_service_ref.clone());

                let on_subscription = create_on_subscription_callback(dispatch.clone());
                let on_subscription_failure = create_on_subscription_failure_callback(dispatch.clone());
                let service = Rc::new(WebSocketService::connect(
                    on_message, 
                    on_system_message, 
                    on_connected, 
                    on_status_change,
                    on_subscription,
                    on_subscription_failure
                ));
                *ws_service_ref.borrow_mut() = Some(service);
            }
            
            let ws_service_ref = ws_service_ref.clone();
            move || {
                if let Some(service) = ws_service_ref.borrow_mut().take() {
                    service.stop();
                }
            }
        });
    }

    {
        let previous_generation = use_mut_ref(|| ctx.state.generation);
        let ws_service_ref = ws_service.clone();
        let generation = ctx.state.generation;
        use_effect_with(generation, move |&generation| {
            if *previous_generation.borrow() != generation {
                if let Some(service) = ws_service_ref.borrow_mut().take() {
                    service.stop();
                }
                *previous_generation.borrow_mut() = generation;
            }
            || {}
        });
    }

    {
        let ws_service_ref = ws_service.clone();
        let ctx = ctx.clone();
        let channels = ctx.state.channels.clone();
        let status = ctx.state.connection_status;

        use_effect_with((channels, status), move |(channels, status)| {
            if *status == ConnectionStatus::Connected {
                if let Some(service) = &*ws_service_ref.borrow() {
                    let subscribed_channels = &ctx.state.subscribed_channels;
                    let messages = &ctx.state.messages;

                    for channel in channels {
                        if !subscribed_channels.contains(channel) {
                            let last_seq = messages.get(channel).and_then(|e| e.iter().rev().find_map(|entry| {
                                if let ChannelEntry::Message(m) = entry { m.seq } else { None }
                            }));
                            let frame = stomp::create_subscribe_frame(channel, None, last_seq);
                            if let Err(error) = service.try_send(frame) {
                                web_sys::console::error_1(
                                    &format!("Failed to subscribe to {channel}: {}", error.message).into(),
                                );
                            }
                        }
                    }
                }
            }
            || {}
        });
    }

    ws_service
}

fn create_on_subscription_callback(dispatch: Callback<ChatAction>) -> Callback<String> {
    Callback::from(move |channel| {
        dispatch.emit(ChatAction::AddSubscribedChannel(channel));
    })
}

fn create_on_subscription_failure_callback(
    dispatch: Callback<ChatAction>,
) -> Callback<(String, String)> {
    Callback::from(move |(channel, message)| {
        dispatch.emit(ChatAction::SubscriptionFailed { channel, message });
    })
}

fn create_on_message_callback(dispatch: Callback<ChatAction>) -> Callback<(String, ChannelEntry)> {
    Callback::from(move |(channel, entry)| {
        dispatch.emit(ChatAction::HandleMessage { channel, entry });
    })
}

fn create_on_system_message_callback(
    dispatch: Callback<ChatAction>, 
) -> Callback<(String, String)> {
    Callback::from(move |(_topic, body): (String, String)| {
        dispatch.emit(ChatAction::HandleSystemMessage(body));
    })
}

fn create_on_connected_callback(dispatch: Callback<ChatAction>) -> Callback<(String, Uuid)> {
    Callback::from(move |(username, user_id)| {
        dispatch.emit(ChatAction::SetUserInfo { username, user_id });
    })
}

fn create_on_status_change_callback(
    dispatch: Callback<ChatAction>, 
    ws_service_ref: Rc<RefCell<Option<Rc<WebSocketService>>>>
) -> Callback<ConnectionStatus> {
    Callback::from(move |status| {
        dispatch.emit(ChatAction::SetConnectionStatus(status));
        if status == ConnectionStatus::Connected {
            if let Some(service) = &*ws_service_ref.borrow() {
                let service: &Rc<WebSocketService> = service;
                let frame = stomp::create_subscribe_frame("system.channels", None, None);
                if let Err(error) = service.try_send(frame) {
                    web_sys::console::error_1(
                        &format!("Failed to subscribe to system.channels: {}", error.message).into(),
                    );
                }
            }
        } else {
            dispatch.emit(ChatAction::ClearSubscriptions);
        }
    })
}
