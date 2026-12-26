use super::*;

#[test]
fn a_mock_preserves_the_process_proxy_settings() {
    let before = std::env::var_os("NO_PROXY");
    let _mock = Mock::start(vec![]);
    assert_eq!(std::env::var_os("NO_PROXY"), before);
}

#[test]
fn a_thinking_block_must_start_with_string_content() {
    for block in [
        json!({"type": "thinking"}),
        json!({"type": "thinking", "thinking": null}),
        json!({"type": "thinking", "thinking": 42}),
    ] {
        let mut events = text_stream(&["ignored"]);
        events[2]["content_block"] = block;
        events[3]["delta"] = json!({"type": "reasoning_delta", "text": "thought"});
        let error = run_events(events).unwrap_err();
        assert!(matches!(error.kind(), LlmError::Stream(_)) && bill_is_unknown(&error));
    }
}

#[test]
fn cache_writes_use_the_larger_count_per_iteration() {
    let end = json!({"output_tokens": 5, "iterations": [
        {"cache_creation_input_tokens": 1000},
        {"cache_creation": {"ephemeral_5m_input_tokens": 300, "ephemeral_1h_input_tokens": 200}}
    ]});
    let start = json!({"input_tokens": 10, "cache_creation_input_tokens": 1000});
    let r = run_events(usage_stream(start.clone(), end.clone())).unwrap();
    assert_eq!((r.usage.cache_write, r.cache_write_5m), (1500, 300));
    assert_eq!(r.billing().budget_tokens(), Some(1515));
    let mut both = end;
    both["iterations"][1]["cache_creation_input_tokens"] = json!(600);
    let r = run_events(usage_stream(start, both)).unwrap();
    assert_eq!((r.usage.cache_write, r.cache_write_5m), (1600, 300));
}
