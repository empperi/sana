use frontend::hooks::use_auth_check::{
    auth_retry_delay_ms, classify_auth_response, AuthCheckOutcome,
};

#[test]
fn only_401_is_an_authentication_failure() {
    assert_eq!(
        classify_auth_response(401, Some("application/json")),
        AuthCheckOutcome::Unauthorized
    );
    assert!(matches!(
        classify_auth_response(500, Some("application/json")),
        AuthCheckOutcome::Retryable(_)
    ));
    assert!(matches!(
        classify_auth_response(403, Some("application/json")),
        AuthCheckOutcome::Retryable(_)
    ));
}

#[test]
fn successful_json_and_invalid_success_responses_are_distinguished() {
    assert_eq!(
        classify_auth_response(200, Some("application/json; charset=utf-8")),
        AuthCheckOutcome::Authenticated
    );
    assert!(matches!(
        classify_auth_response(200, Some("text/plain")),
        AuthCheckOutcome::Retryable(_)
    ));
    assert!(matches!(
        classify_auth_response(200, None),
        AuthCheckOutcome::Retryable(_)
    ));
}

#[test]
fn retry_backoff_is_capped() {
    assert_eq!(auth_retry_delay_ms(0), 250);
    assert_eq!(auth_retry_delay_ms(1), 500);
    assert_eq!(auth_retry_delay_ms(2), 1_000);
    assert_eq!(auth_retry_delay_ms(u32::MAX), 5_000);
}
