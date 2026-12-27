use super::*;

#[test]
fn a_mock_preserves_the_process_proxy_settings() {
    let before = std::env::var_os("NO_PROXY");
    let _mock = Mock::start(vec![]);
    assert_eq!(std::env::var_os("NO_PROXY"), before);
}

#[test]
fn byok_without_a_fee_and_only_one_upstream_part_is_unknown() {
    let u = json!({"prompt_tokens": 20, "completion_tokens": 5, "is_byok": true,
        "cost_details": {"upstream_inference_prompt_cost": 0.6}});
    assert!(bill_is_unknown(vec![u]));
}

#[test]
fn an_empty_tool_entry_after_finish_is_ignored() {
    let mut events = text_stream(&["done"]);
    events.insert(3, chunk(json!({"tool_calls": [{}]}), None));
    let r = run(&one_stream(events).client(), &request()).0.unwrap();
    assert_eq!(r.text, "done");
    assert!(r.tool_uses.is_empty());
    assert_eq!(r.billing().budget_tokens(), Some(2013));
}

#[test]
fn an_indexed_call_can_stream_the_offered_name_in_pieces() {
    let events = vec![
        chunk(call_fragment(0, Some("a"), Some("co"), ""), None),
        chunk(call_fragment(0, None, Some("de"), ""), None),
        chunk(call_fragment(0, None, Some("mode"), r#"{"code":"42"}"#), None),
        chunk(json!({}), Some("tool_calls")),
    ];
    let (r, seen) = run(&one_stream(events).client(), &request());
    let r = r.unwrap();
    assert_eq!(r.tool_uses.len(), 1);
    assert_eq!(r.tool_uses[0].name, "codemode");
    assert_eq!(r.tool_uses[0].input, json!({"code": "42"}));
    assert_eq!(seen, ["start:codemode", r#"input:{"code":"42"}"#]);
    for (first, args, second) in [("code", "", "other"), ("code", "{", "mode"), ("codemode", "", "mode")] {
        let events = vec![
            chunk(call_fragment(0, Some("a"), Some(first), args), None),
            chunk(call_fragment(0, None, Some(second), "{}"), Some("tool_calls")),
        ];
        assert!(run(&one_stream(events).client(), &request()).0.is_err());
    }
}

/// Like any call that is cut off: a refusal drops it, and at the token limit the error names the limit.
#[test]
fn a_turn_that_ends_before_a_call_has_its_name_is_still_a_refusal_or_cut_off() {
    for name in [Some("co"), None] {
        let turn = |end| one_stream(vec![chunk(call_fragment(0, Some("a"), name, ""), None), end]);
        for end in [chunk(json!({}), Some("content_filter")), chunk(json!({"refusal": "No."}), Some("stop"))]
        {
            let r = run(&turn(end).client(), &request()).0.unwrap();
            assert_eq!(r.stop_reason, StopReason::Refusal, "{name:?}");
            assert!(r.tool_uses.is_empty(), "{name:?}");
        }
        let e = run(&turn(chunk(json!({}), Some("length"))).client(), &request()).0.unwrap_err();
        assert!(matches!(e.kind(), LlmError::ToolInput(_)), "{name:?}: {e:?}");
        // The server says that the call is complete, and it is not.
        let e = run(&turn(chunk(json!({}), Some("tool_calls"))).client(), &request()).0.unwrap_err();
        assert!(matches!(e.kind(), LlmError::Stream(_)), "{name:?}: {e:?}");
    }
}

#[test]
fn a_whole_scalar_does_not_absorb_the_next_keyless_call() {
    for scalar in ["true", "false", "null", "-3.1e+2", "0"] {
        let events = vec![
            fragment_of(None, Some("codemode"), scalar),
            fragment_of(None, Some("codemode"), r#"{"code":"42"}"#),
            chunk(json!({}), Some("stop")),
        ];
        let r = run(&one_stream(events).client(), &request()).0.unwrap();
        assert_eq!(r.tool_uses.len(), 2, "{scalar}");
        assert!(r.tool_uses.iter().all(|call| call.invalid.is_some()));
    }
}

#[test]
fn an_unexplained_gap_in_the_total_keeps_the_prompt_and_cache_counts() {
    let mut usage = json!({"prompt_tokens": 758, "completion_tokens": 102, "total_tokens": 1725});
    for cached in [None, Some(600)] {
        if let Some(n) = cached {
            usage["prompt_tokens_details"] = json!({"cached_tokens": n});
        }
        let events = vec![chunk(json!({"content":"ok"}), Some("stop")), usage_chunk(usage.clone())];
        let r = run(&one_stream(events).client(), &request()).0.unwrap();
        assert!(r.known.input && !r.known.output);
        assert_eq!(r.usage.input, 758 - cached.unwrap_or(0));
        assert_eq!(r.known.cache_read.then_some(r.usage.cache_read), cached);
        assert_eq!(r.billing().budget_tokens(), Some(1725));
    }
}

#[test]
fn stale_usage_parts_are_not_published_as_the_final_breakdown() {
    let interim = usage_chunk(json!({"prompt_tokens": 100, "completion_tokens": 10}));
    for last in [
        json!({"prompt_tokens": 100, "total_tokens": 150}),
        json!({"prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 150}),
        json!({"total_tokens": 150}),
    ] {
        let events = vec![chunk(json!({"content":"ok"}), Some("stop")), interim.clone(), usage_chunk(last)];
        let r = run(&one_stream(events).client(), &request()).0.unwrap();
        assert_eq!(r.billing().budget_tokens(), Some(150));
        assert!(r.known.input && !r.known.output, "{r:?}");
        assert_eq!(r.usage.input, 100);
    }
    let deferred = usage_chunk(json!({"prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 110,
        "deferred_tools_details": {"total_tokens": 150}}));
    let events = vec![chunk(json!({"content":"ok"}), Some("stop")), deferred];
    let r = run(&one_stream(events).client(), &request()).0.unwrap();
    assert_eq!(r.billing().budget_tokens(), Some(150));
    assert!(r.known.input && r.known.output);
    assert_eq!((r.usage.input, r.usage.output), (100, 10));
}

#[test]
fn grok_reports_reasoning_beside_the_completion_in_final_and_interim_usage() {
    // The Chat Completions examples from xAI and Grok on Vertex, respectively.
    for (prompt, cached, completion, reasoning, total, input, output) in
        [(32, 6, 9, 94, 135, 26, 103), (663, 654, 50, 124, 837, 9, 174)]
    {
        let usage = |c, t| {
            usage_chunk(json!({"prompt_tokens": prompt, "completion_tokens": c, "total_tokens": t,
                "prompt_tokens_details": {"cached_tokens": cached, "text_tokens": prompt},
                "completion_tokens_details": {"reasoning_tokens": reasoning}}))
        };
        for interim in [false, true] {
            let mut events = vec![];
            if interim {
                events.push(usage(0, prompt + reasoning));
            }
            events.push(chunk(json!({"content":"ok"}), Some("stop")));
            events.push(usage(completion, total));
            let r = run(&one_stream(events).client(), &request()).0.unwrap();
            assert!(r.known.input && r.known.cache_read && r.known.output);
            assert_eq!((r.usage.input, r.usage.cache_read, r.usage.output), (input, cached, output));
            assert_eq!(r.billing().budget_tokens(), Some(total));
        }
    }
}

#[test]
fn reasoning_smaller_than_the_completion_is_added_only_when_the_total_confirms_it() {
    for (total, output) in [(135, 103), (126, 94)] {
        let usage = json!({"prompt_tokens": 32, "completion_tokens": 94, "total_tokens": total,
            "completion_tokens_details": {"reasoning_tokens": 9}});
        let events = vec![chunk(json!({"content":"ok"}), Some("stop")), usage_chunk(usage)];
        let r = run(&one_stream(events).client(), &request()).0.unwrap();
        assert!(r.known.input && r.known.output);
        assert_eq!((r.usage.input, r.usage.output), (32, output));
        assert_eq!(r.billing().budget_tokens(), Some(total));
    }
}

#[test]
fn excess_reasoning_with_an_inexact_total_is_still_malformed() {
    for (prompt, total) in [(32, 134), (32, 136), (u64::MAX, u64::MAX)] {
        let usage = json!({"prompt_tokens": prompt, "completion_tokens": 9, "total_tokens": total,
            "completion_tokens_details": {"reasoning_tokens": 94}});
        let e = refused(vec![chunk(json!({"content":"ok"}), Some("stop")), usage_chunk(usage)]);
        assert!(matches!(e.kind(), LlmError::Stream(_)));
        assert!(e.billing().is_some_and(|b| b.budget_tokens().is_none()));
    }
}
