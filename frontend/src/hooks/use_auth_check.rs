use futures::future::{AbortHandle, Abortable};
use futures::FutureExt;
use gloo_net::http::Request;
use gloo_timers::future::TimeoutFuture;
use web_sys::RequestCredentials;
use yew::prelude::*;
use yew_router::prelude::*;

use crate::Route;

const INITIAL_RETRY_DELAY_MS: u64 = 250;
const MAX_RETRY_DELAY_MS: u64 = 5_000;

#[derive(Debug, PartialEq, Eq)]
pub enum AuthCheckOutcome {
    Authenticated,
    Unauthorized,
    Retryable(String),
}

pub struct AuthCheckState {
    pub done: bool,
    pub error: Option<String>,
    pub retry: Callback<()>,
}

pub fn classify_auth_response(status: u16, content_type: Option<&str>) -> AuthCheckOutcome {
    if status == 401 {
        return AuthCheckOutcome::Unauthorized;
    }
    if status == 200
        && content_type.is_some_and(|value| value.contains("application/json"))
    {
        return AuthCheckOutcome::Authenticated;
    }
    AuthCheckOutcome::Retryable(format!("Authentication check failed (status {status})"))
}

pub fn auth_retry_delay_ms(attempt: u32) -> u64 {
    let multiplier = 1u64.checked_shl(attempt.min(10)).unwrap_or(1);
    INITIAL_RETRY_DELAY_MS
        .saturating_mul(multiplier)
        .min(MAX_RETRY_DELAY_MS)
}

#[hook]
pub fn use_auth_check() -> AuthCheckState {
    let navigator = use_navigator().unwrap();
    let auth_check_done = use_state(|| false);
    let auth_check_error = use_state(|| None::<String>);
    let retry_generation = use_state(|| 0u32);

    {
        let navigator = navigator.clone();
        let auth_check_done = auth_check_done.clone();
        let auth_check_error = auth_check_error.clone();
        let generation = *retry_generation;
        use_effect_with(generation, move |_| {
            let (abort_handle, abort_registration) = AbortHandle::new_pair();
            let task = Abortable::new(
                async move {
                    let mut attempt = 0u32;
                    loop {
                        let request_fut = Request::get(&crate::get_api_url("/api/auth/me"))
                            .credentials(RequestCredentials::Include)
                            .send();
                        let response = futures::select! {
                            result = request_fut.fuse() => Some(result),
                            _ = TimeoutFuture::new(10_000).fuse() => None,
                        };
                        let outcome = match response {
                            Some(Ok(response)) => {
                                let content_type = response.headers().get("content-type");
                                classify_auth_response(response.status(), content_type.as_deref())
                            }
                            Some(Err(error)) => AuthCheckOutcome::Retryable(format!(
                                "Authentication check network error: {error}"
                            )),
                            None => AuthCheckOutcome::Retryable(
                                "Authentication check timed out".to_string(),
                            ),
                        };

                        match outcome {
                            AuthCheckOutcome::Authenticated => {
                                auth_check_error.set(None);
                                auth_check_done.set(true);
                                return;
                            }
                            AuthCheckOutcome::Unauthorized => {
                                navigator.push(&Route::Login);
                                return;
                            }
                            AuthCheckOutcome::Retryable(message) => {
                                auth_check_error.set(Some(format!("{message}; retrying")));
                                let delay = auth_retry_delay_ms(attempt);
                                attempt = attempt.saturating_add(1);
                                TimeoutFuture::new(u32::try_from(delay).unwrap_or(u32::MAX)).await;
                            }
                        }
                    }
                },
                abort_registration,
            );
            wasm_bindgen_futures::spawn_local(async move {
                let _ = task.await;
            });
            move || abort_handle.abort()
        });
    }

    let retry = {
        let retry_generation = retry_generation.clone();
        let auth_check_error = auth_check_error.clone();
        Callback::from(move |()| {
            auth_check_error.set(None);
            let current = *retry_generation;
            retry_generation.set(current.saturating_add(1));
        })
    };

    AuthCheckState {
        done: *auth_check_done,
        error: (*auth_check_error).clone(),
        retry,
    }
}
