use std::collections::{HashMap, HashSet};

pub const RETRY_BASE_DELAY_MS: u32 = 1000;
pub const MAX_RETRY_DELAY_MS: u32 = 30_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscriptionRequest {
    pub channel: String,
    pub frame: String,
    pub receipt_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetrySchedule {
    pub request: SubscriptionRequest,
    pub delay_ms: u32,
    pub attempt: u32,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubscriptionOutcome {
    Ignored,
    Succeeded(String),
    Retry(RetrySchedule),
    Failed {
        channel: String,
        message: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SubscriptionState {
    InFlight(SubscriptionRequest),
    Failed {
        request: SubscriptionRequest,
        message: String,
        permanent: bool,
    },
    MetadataReceived(SubscriptionRequest),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubscriptionManager {
    states: HashMap<String, SubscriptionState>,
    receipt_channels: HashMap<String, String>,
    attempts: HashMap<String, u32>,
    scheduled: HashSet<String>,
    subscribed: HashSet<String>,
}

impl SubscriptionManager {
    pub fn start(&self, request: SubscriptionRequest) -> (Self, bool) {
        if self.states.contains_key(&request.channel)
            || self.scheduled.contains(&request.channel)
            || self.subscribed.contains(&request.channel)
        {
            return (self.clone(), false);
        }
        let mut next = self.clone();
        next.attempts.remove(&request.channel);
        next.insert_request(request);
        (next, true)
    }

    pub fn metadata(&self, channel: &str) -> (Self, Option<String>) {
        let Some(request) = self.in_flight_request(channel) else {
            return (self.clone(), None);
        };
        let mut next = self.clone();
        next.attempts.remove(channel);
        next.scheduled.remove(channel);
        next.states.insert(
            channel.to_string(),
            SubscriptionState::MetadataReceived(request),
        );
        next.subscribed.insert(channel.to_string());
        (next, Some(channel.to_string()))
    }

    pub fn error(
        &self,
        destination: Option<&str>,
        receipt_id: Option<&str>,
        message: String,
        permanent: bool,
    ) -> (Self, bool) {
        let Some(channel) = self.error_channel(destination, receipt_id) else {
            return (self.clone(), false);
        };
        let Some(request) = self.in_flight_request(&channel) else {
            return (self.clone(), false);
        };
        let mut next = self.clone();
        next.states.insert(
            channel,
            SubscriptionState::Failed {
                request,
                message,
                permanent,
            },
        );
        (next, true)
    }

    pub fn receipt(&self, receipt_id: &str) -> (Self, SubscriptionOutcome) {
        let Some(channel) = self.receipt_channels.get(receipt_id).cloned() else {
            return (self.clone(), SubscriptionOutcome::Ignored);
        };
        let Some(state) = self.states.get(&channel).cloned() else {
            return (self.clone(), SubscriptionOutcome::Ignored);
        };
        let mut next = self.clone();
        next.receipt_channels.remove(receipt_id);
        match state {
            SubscriptionState::InFlight(_) => {
                next.states.remove(&channel);
                next.attempts.remove(&channel);
                next.scheduled.remove(&channel);
                next.subscribed.insert(channel.clone());
                (next, SubscriptionOutcome::Succeeded(channel))
            }
            SubscriptionState::MetadataReceived(_) => {
                next.states.remove(&channel);
                next.attempts.remove(&channel);
                next.scheduled.remove(&channel);
                (next, SubscriptionOutcome::Ignored)
            }
            SubscriptionState::Failed {
                request,
                message,
                permanent,
            } => {
                next.states.remove(&channel);
                if permanent {
                    next.attempts.remove(&channel);
                    next.scheduled.remove(&channel);
                    next.subscribed.remove(&channel);
                    (
                        next,
                        SubscriptionOutcome::Failed { channel, message },
                    )
                } else {
                    let outcome = next.fail(channel, request, message);
                    (next, outcome)
                }
            }
        }
    }

    pub fn begin_retry(
        &self,
        channel: &str,
        attempt: u32,
        request: SubscriptionRequest,
    ) -> (Self, bool) {
        if request.channel != channel
            || self.states.contains_key(channel)
            || !self.scheduled.contains(channel)
            || self.subscribed.contains(channel)
            || self.attempts.get(channel) != Some(&attempt)
        {
            return (self.clone(), false);
        }
        let mut next = self.clone();
        next.scheduled.remove(channel);
        next.insert_request(request);
        (next, true)
    }

    pub fn clear(&self) -> Self {
        Self::default()
    }

    pub fn is_subscribed(&self, channel: &str) -> bool {
        self.subscribed.contains(channel)
    }

    pub fn retry_attempt(&self, channel: &str) -> Option<u32> {
        self.attempts.get(channel).copied()
    }

    fn insert_request(&mut self, request: SubscriptionRequest) {
        self.receipt_channels
            .insert(request.receipt_id.clone(), request.channel.clone());
        self.states
            .insert(request.channel.clone(), SubscriptionState::InFlight(request));
    }

    fn in_flight_request(&self, channel: &str) -> Option<SubscriptionRequest> {
        match self.states.get(channel) {
            Some(SubscriptionState::InFlight(request)) => Some(request.clone()),
            _ => None,
        }
    }

    fn error_channel(&self, destination: Option<&str>, receipt_id: Option<&str>) -> Option<String> {
        receipt_id
            .and_then(|id| self.receipt_channels.get(id))
            .cloned()
            .or_else(|| destination.and_then(channel_from_destination))
    }

    fn fail(
        &mut self,
        channel: String,
        request: SubscriptionRequest,
        message: String,
    ) -> SubscriptionOutcome {
        self.subscribed.remove(&channel);
        let attempt = self.attempts.get(&channel).copied().unwrap_or(0).saturating_add(1);
        self.attempts.insert(channel.clone(), attempt);
        self.scheduled.insert(channel);
        SubscriptionOutcome::Retry(RetrySchedule {
            request,
            delay_ms: retry_delay(attempt),
            attempt,
            message,
        })
    }
}

fn channel_from_destination(destination: &str) -> Option<String> {
    destination
        .strip_prefix("/topic/")
        .map(|channel| channel.trim_end_matches('\0').to_string())
}

fn retry_delay(attempt: u32) -> u32 {
    let exponent = attempt.saturating_sub(1).min(5);
    RETRY_BASE_DELAY_MS
        .saturating_mul(2u32.pow(exponent))
        .min(MAX_RETRY_DELAY_MS)
}
