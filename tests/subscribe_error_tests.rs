use sana::logic::ws_logic::format_subscribe_error;

#[test]
fn permanent_subscription_errors_have_an_explicit_marker() {
    let frame = format_subscribe_error(
        "User is not a member of the channel",
        "/topic/general",
        true,
    );
    assert!(frame.contains("permanent:true\n"));
    assert!(frame.contains("destination:/topic/general\n"));
}

#[test]
fn transient_subscription_errors_are_not_marked_permanent() {
    let frame = format_subscribe_error("Subscription failed", "/topic/general", false);
    assert!(!frame.contains("permanent:"));
}
