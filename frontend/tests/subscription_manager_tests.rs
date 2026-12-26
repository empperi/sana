use frontend::subscription::{
    SubscriptionManager, SubscriptionOutcome, SubscriptionRequest, MAX_RETRY_DELAY_MS,
};

#[test]
fn test_metadata_marks_ordinary_subscription_success() {
    let manager = SubscriptionManager::default();
    let (manager, accepted) = manager.start(request("general", "r1"));
    assert!(accepted);

    let (manager, succeeded) = manager.metadata("general");
    assert_eq!(succeeded, Some("general".to_string()));

    let (manager, outcome) = manager.receipt("r1");
    assert_eq!(outcome, SubscriptionOutcome::Ignored);
    assert!(manager.is_subscribed("general"));
}

#[test]
fn test_error_waits_for_receipt_then_schedules_retry() {
    let manager = SubscriptionManager::default();
    let (manager, accepted) = manager.start(request("general", "r1"));
    assert!(accepted);

    let (manager, recorded) =
        manager.error(Some("/topic/general"), None, "failed".to_string(), false);
    assert!(recorded);
    let (manager, outcome) = manager.receipt("r1");
    let SubscriptionOutcome::Retry(schedule) = outcome else {
        panic!("expected a retry schedule");
    };
    assert_eq!(schedule.request.channel, "general");
    assert_eq!(schedule.request.frame, request("general", "r1").frame);
    assert_eq!(schedule.attempt, 1);
    assert_eq!(schedule.delay_ms, 1000);
    assert_eq!(schedule.message, "failed");
    assert!(!manager.is_subscribed("general"));
}

#[test]
fn test_receipt_without_metadata_or_error_is_duplicate_success() {
    let manager = SubscriptionManager::default();
    let (manager, accepted) = manager.start(request("general", "r1"));
    assert!(accepted);

    let (manager, outcome) = manager.receipt("r1");
    assert_eq!(outcome, SubscriptionOutcome::Succeeded("general".to_string()));
    assert!(manager.is_subscribed("general"));
}

#[test]
fn test_system_channels_receipt_is_success() {
    let manager = SubscriptionManager::default();
    let (manager, accepted) = manager.start(request("system.channels", "system-receipt"));
    assert!(accepted);

    let (_, outcome) = manager.receipt("system-receipt");
    assert_eq!(
        outcome,
        SubscriptionOutcome::Succeeded("system.channels".to_string())
    );
}

#[test]
fn test_duplicate_in_flight_subscribe_is_rejected() {
    let manager = SubscriptionManager::default();
    let (manager, accepted) = manager.start(request("general", "r1"));
    assert!(accepted);

    let (manager, duplicate_accepted) = manager.start(request("general", "r2"));
    assert!(!duplicate_accepted);
    let (_, outcome) = manager.receipt("r1");
    assert_eq!(outcome, SubscriptionOutcome::Succeeded("general".to_string()));
    let (_, outcome) = manager.receipt("r2");
    assert_eq!(outcome, SubscriptionOutcome::Ignored);
}

#[test]
fn test_transient_failure_retries_beyond_previous_limit_and_caps_delay() {
    let mut manager = SubscriptionManager::default();
    let (next, accepted) = manager.start(request("general", "r0"));
    assert!(accepted);
    manager = next;

    for attempt in 1..=7 {
        let (next, recorded) = manager.error(
            Some("/topic/general"),
            None,
            "failed".to_string(),
            false,
        );
        assert!(recorded);
        manager = next;
        let (next, outcome) = manager.receipt(&format!("r{}", attempt - 1));
        manager = next;
        let SubscriptionOutcome::Retry(schedule) = outcome else {
            panic!("expected retry at attempt {attempt}");
        };
        assert_eq!(schedule.attempt, attempt);
        if attempt >= 6 {
            assert_eq!(schedule.delay_ms, MAX_RETRY_DELAY_MS);
        }

        let (next, accepted) = manager.begin_retry(
            "general",
            attempt,
            request("general", &format!("r{attempt}")),
        );
        assert!(accepted);
        manager = next;
    }
}

#[test]
fn test_permanent_error_fails_without_scheduling_retry() {
    let manager = SubscriptionManager::default();
    let (manager, accepted) = manager.start(request("general", "r1"));
    assert!(accepted);

    let (manager, recorded) = manager.error(
        Some("/topic/general"),
        None,
        "User is not a member of the channel".to_string(),
        true,
    );
    assert!(recorded);
    let (manager, outcome) = manager.receipt("r1");
    assert!(matches!(
        outcome,
        SubscriptionOutcome::Failed { ref channel, .. } if channel == "general"
    ));
    assert!(!manager.is_subscribed("general"));
    let (_, accepted) = manager.begin_retry("general", 1, request("general", "r2"));
    assert!(!accepted);
}

#[test]
fn test_start_rejects_already_subscribed_channel() {
    let manager = SubscriptionManager::default();
    let (manager, accepted) = manager.start(request("general", "r1"));
    assert!(accepted);
    let (manager, outcome) = manager.receipt("r1");
    assert_eq!(outcome, SubscriptionOutcome::Succeeded("general".to_string()));

    let (_, accepted) = manager.start(request("general", "r2"));
    assert!(!accepted);
}

#[test]
fn test_metadata_success_clears_retry_attempts() {
    let manager = SubscriptionManager::default();
    let (manager, _) = manager.start(request("general", "r1"));
    let (manager, _) = manager.error(Some("/topic/general"), None, "failed".to_string(), false);
    let (manager, outcome) = manager.receipt("r1");
    assert!(matches!(outcome, SubscriptionOutcome::Retry(_)));
    assert_eq!(manager.retry_attempt("general"), Some(1));

    let (manager, accepted) = manager.begin_retry("general", 1, request("general", "r2"));
    assert!(accepted);
    let (manager, succeeded) = manager.metadata("general");
    assert_eq!(succeeded, Some("general".to_string()));
    assert_eq!(manager.retry_attempt("general"), None);
}

#[test]
fn test_clear_cancels_scheduled_retry() {
    let manager = SubscriptionManager::default();
    let (manager, _) = manager.start(request("general", "r1"));
    let (manager, _) =
        manager.error(Some("/topic/general"), None, "failed".to_string(), false);
    let (manager, outcome) = manager.receipt("r1");
    assert!(matches!(outcome, SubscriptionOutcome::Retry(_)));

    let manager = manager.clear();
    let (_, accepted) = manager.begin_retry("general", 1, request("general", "r2"));
    assert!(!accepted);
}

fn request(channel: &str, receipt_id: &str) -> SubscriptionRequest {
    SubscriptionRequest {
        channel: channel.to_string(),
        frame: format!("SUBSCRIBE\ndestination:/topic/{channel}\n\n\0"),
        receipt_id: receipt_id.to_string(),
    }
}
