use sana::logic::attachments::truncate_filename;

#[test]
fn keeps_ascii_filename_within_limit() {
    let filename = "report.txt";
    assert_eq!(truncate_filename(filename), filename);
}

#[test]
fn keeps_filename_at_byte_boundary() {
    let filename = format!("{}.txt", "a".repeat(251));
    assert_eq!(filename.len(), 255);
    assert_eq!(truncate_filename(&filename), filename);
}

#[test]
fn truncates_non_ascii_filename_without_invalid_utf8() {
    let filename = format!("{}.pdf", "é".repeat(200));
    let truncated = truncate_filename(&filename);

    assert!(truncated.len() <= 255);
    assert!(truncated.ends_with(".pdf"));
    assert_valid_utf8(&truncated);
}

#[test]
fn preserves_extension_when_truncating() {
    let filename = format!("{}.txt", "a".repeat(300));
    let truncated = truncate_filename(&filename);

    assert!(truncated.len() <= 255);
    assert!(truncated.ends_with(".txt"));
}

#[test]
fn handles_multibyte_character_at_boundary_with_extension() {
    let filename = format!("{}é.txt", "a".repeat(250));
    let truncated = truncate_filename(&filename);

    assert_eq!(truncated, format!("{}.txt", "a".repeat(250)));
    assert!(truncated.len() <= 255);
    assert_valid_utf8(&truncated);
}

#[test]
fn handles_multibyte_character_at_boundary_without_extension() {
    let filename = format!("{}é", "a".repeat(254));
    let truncated = truncate_filename(&filename);

    assert_eq!(truncated, "a".repeat(254));
    assert!(truncated.len() <= 255);
    assert_valid_utf8(&truncated);
}

#[test]
fn falls_back_when_truncated_stem_is_empty() {
    let filename = format!("é.{}", "a".repeat(253));
    let truncated = truncate_filename(&filename);

    assert_eq!(truncated, format!("é.{}", "a".repeat(252)));
    assert!(!truncated.starts_with('.'));
    assert!(truncated.len() <= 255);
    assert_valid_utf8(&truncated);
}

fn assert_valid_utf8(value: &str) {
    assert!(std::str::from_utf8(value.as_bytes()).is_ok());
}
