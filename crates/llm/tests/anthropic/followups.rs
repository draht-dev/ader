use super::*;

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
