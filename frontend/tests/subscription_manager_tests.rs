use frontend::subscription::{
    SubscriptionManager, SubscriptionOutcome, SubscriptionRequest, MAX_SUBSCRIPTION_RETRIES,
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

    let (manager, recorded) = manager.error(Some("/topic/general"), None, "failed".to_string());
    assert!(recorded);
    let (manager, outcome) = manager.receipt("r1");
    let SubscriptionOutcome::Retry(schedule) = outcome else {
        panic!("expected a retry schedule");
    };
    assert_eq!(schedule.request.channel, "general");
    assert_eq!(schedule.request.frame, request("general", "r1").frame);
    assert_eq!(schedule.attempt, 1);
    assert_eq!(schedule.delay_ms, 1000);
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
fn test_persistent_failure_is_bounded() {
    let mut manager = SubscriptionManager::default();
    let (next, accepted) = manager.start(request("general", "r0"));
    assert!(accepted);
    manager = next;

    for attempt in 1..=MAX_SUBSCRIPTION_RETRIES {
        let (next, _) = manager.error(Some("/topic/general"), None, "failed".to_string());
        manager = next;
        let (next, outcome) = manager.receipt(&format!("r{}", attempt - 1));
        manager = next;
        let SubscriptionOutcome::Retry(schedule) = outcome else {
            panic!("expected retry at attempt {attempt}");
        };
        assert_eq!(schedule.attempt, attempt);

        let (next, accepted) = manager.begin_retry(
            "general",
            attempt,
            request("general", &format!("r{attempt}")),
        );
        assert!(accepted);
        manager = next;
    }

    let (next, _) = manager.error(Some("/topic/general"), None, "failed".to_string());
    manager = next;
    let (_, outcome) = manager.receipt(&format!("r{MAX_SUBSCRIPTION_RETRIES}"));
    assert!(matches!(outcome, SubscriptionOutcome::Failed { .. }));
}

#[test]
fn test_clear_cancels_scheduled_retry() {
    let manager = SubscriptionManager::default();
    let (manager, _) = manager.start(request("general", "r1"));
    let (manager, _) = manager.error(Some("/topic/general"), None, "failed".to_string());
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
