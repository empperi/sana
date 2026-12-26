use axum::http::HeaderValue;
use sana::attachments::format_content_disposition;

#[test]
fn safe_ascii_filename_uses_legacy_content_disposition() {
    assert_eq!(
        format_content_disposition("test.pdf"),
        "attachment; filename=\"test.pdf\""
    );
}

#[test]
fn non_ascii_filename_produces_valid_content_disposition() {
    let value = format_content_disposition("résumé.pdf");
    assert_single_line_header(&value);
    let header = HeaderValue::from_str(&value).expect("header must be valid");
    let rendered = header.to_str().expect("header must be visible ASCII");

    assert_eq!(
        rendered,
        "attachment; filename=\"r_sum_.pdf\"; filename*=UTF-8''r%C3%A9sum%C3%A9.pdf"
    );
    assert!(rendered.contains("%C3%A9"));
    assert!(rendered.is_ascii());
}

#[test]
fn delimiter_characters_cannot_inject_headers() {
    let value = format_content_disposition("bad\"\r\ninjected.pdf");
    assert_single_line_header(&value);
    let header = HeaderValue::from_str(&value).expect("header must be valid");
    let rendered = header.to_str().expect("header must be visible ASCII");

    assert!(!rendered.contains('\r'));
    assert!(!rendered.contains('\n'));
    assert_eq!(
        rendered,
        "attachment; filename=\"bad___injected.pdf\"; filename*=UTF-8''bad%22%0D%0Ainjected.pdf"
    );
    assert!(rendered.contains("%22"));
    assert!(rendered.contains("%0D"));
    assert!(rendered.contains("%0A"));
}

#[test]
fn empty_filename_uses_unknown_for_both_forms() {
    let value = format_content_disposition("");
    assert_single_line_header(&value);
    assert_eq!(
        value,
        "attachment; filename=\"unknown\"; filename*=UTF-8''unknown"
    );
}

fn assert_single_line_header(value: &str) {
    assert!(!value.contains('\r'));
    assert!(!value.contains('\n'));
    assert!(HeaderValue::from_str(value).is_ok());
}
