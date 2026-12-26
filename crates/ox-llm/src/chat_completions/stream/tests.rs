use super::*;

fn decode_usage(usage: &str) -> Usage {
    let payload = format!(r#"{{"usage":{usage},"choices":[]}}"#);
    let mut decoder = ChunkDecoder::new();
    let mut events = Vec::new();
    decoder
        .decode(&payload, &mut events)
        .expect("usage payload should decode");
    events
        .into_iter()
        .find_map(|event| match event {
            StreamEvent::Usage(usage) => Some(usage),
            _ => None,
        })
        .expect("payload should emit usage")
}

#[test]
fn parses_nested_cache_write_tokens() {
    let usage = decode_usage(
        r#"{"prompt_tokens":10,"completion_tokens":2,"prompt_tokens_details":{"cache_write_tokens":7}}"#,
    );

    assert_eq!(usage.cache_write_tokens, Some(7));
}

#[test]
fn parses_top_level_cache_creation_compatibility_field() {
    let usage = decode_usage(
        r#"{"prompt_tokens":10,"completion_tokens":2,"cache_creation_input_tokens":5}"#,
    );

    assert_eq!(usage.cache_write_tokens, Some(5));
}

#[test]
fn cache_write_fields_use_documented_priority() {
    let usage = decode_usage(
        r#"{"prompt_tokens":10,"completion_tokens":2,"cache_write_tokens":3,"cache_creation_input_tokens":4,"prompt_tokens_details":{"cache_write_tokens":1,"cache_creation_input_tokens":2}}"#,
    );

    assert_eq!(usage.cache_write_tokens, Some(1));
}

#[test]
fn null_cache_write_candidate_falls_back_to_lower_priority_value() {
    let usage = decode_usage(
        r#"{"prompt_tokens":10,"completion_tokens":2,"cache_write_tokens":9,"prompt_tokens_details":{"cache_write_tokens":null,"cache_creation_input_tokens":7}}"#,
    );

    assert_eq!(usage.cache_write_tokens, Some(7));
}

#[test]
fn preserves_zero_and_none_for_reported_or_absent_cache_write() {
    let zero = decode_usage(
        r#"{"prompt_tokens":10,"completion_tokens":2,"prompt_tokens_details":{"cache_write_tokens":0}}"#,
    );
    let absent = decode_usage(
        r#"{"prompt_tokens":10,"completion_tokens":2,"prompt_tokens_details":{"cached_tokens":8}}"#,
    );

    assert_eq!(zero.cache_write_tokens, Some(0));
    assert_eq!(absent.cache_write_tokens, None);
    assert_eq!(absent.cached_tokens, Some(8));
}
