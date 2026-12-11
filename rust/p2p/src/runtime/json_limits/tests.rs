use super::{MAX_JSON_STRUCTURE_TOKENS, within_structure_limit};

#[test]
fn bounds_large_arrays_before_dynamic_json_allocation() {
    let input = format!(
        "[{}]",
        vec!["null"; MAX_JSON_STRUCTURE_TOKENS + 2].join(",")
    );

    assert!(!within_structure_limit(&input));
}

#[test]
fn allows_normal_signaling_payloads_and_punctuation_inside_strings() {
    let input = r#"{"route":5,"data":{"candidate":"candidate:1,2:[3] {x} \"quoted\""}}"#;

    assert!(serde_json::from_str::<serde_json::Value>(input).is_ok());
    assert!(within_structure_limit(input));
    assert!(within_structure_limit(
        r#"{"route":1,"data":{"session_id":"member"}}"#
    ));
}
