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

#[test]
fn blank_text_of_an_answer_is_not_sent_back() {
    let thinking = json!({"type": "thinking", "thinking": "hm", "signature": "SIG=="});
    let call = json!({"type": "tool_use", "id": "t1", "name": "codemode", "input": {"code": "return 1"}});
    let result = || Message::ToolResult {
        tool_use_id: "t1".into(),
        content: "1".into(),
        is_error: false,
        cache: false,
    };
    for (text, kept) in [("", false), (" \n", false), ("Looking.", true)] {
        let block = json!({"type": "text", "text": text});
        let mock = Mock::start(vec![Reply::sse(vec![sse(&text_stream(&["x"]))])]);
        let mut req = request();
        req.messages.push(Message::Assistant { blocks: vec![thinking.clone(), block.clone(), call.clone()] });
        req.messages.push(result());
        run(&mock.client(api_key()), &req).0.unwrap();
        let sent = mock.seen.lock().unwrap()[0].body["messages"][1].clone();
        let expected = if kept { json!([thinking, block, call]) } else { json!([thinking, call]) };
        assert_eq!(sent, json!({"role": "assistant", "content": expected}), "{text:?}");
    }
    // An answer of nothing but blank text is left out, and the user messages around it become one.
    let mock = Mock::start(vec![Reply::sse(vec![sse(&text_stream(&["x"]))])]);
    let mut req = request();
    req.messages.push(Message::Assistant { blocks: vec![json!({"type": "text", "text": ""})] });
    req.messages.push(Message::User { text: "still there?".into(), cache: false });
    run(&mock.client(api_key()), &req).0.unwrap();
    let sent = mock.seen.lock().unwrap()[0].body["messages"].clone();
    let text = |t: &str| json!({"type": "text", "text": t});
    assert_eq!(sent, json!([{"role": "user", "content": [text("hi"), text("still there?")]}]));
}

#[test]
fn text_in_the_start_of_a_block_is_streamed_too() {
    let mut events = text_stream(&["world"]);
    events[2]["content_block"]["text"] = json!("Hello ");
    let mock = Mock::start(vec![Reply::sse(vec![sse(&events)])]);
    let (r, seen) = run(&mock.client(api_key()), &request());
    assert_eq!(r.unwrap().text, "Hello world");
    assert_eq!(seen, ["text:Hello ", "text:world"]);
}
