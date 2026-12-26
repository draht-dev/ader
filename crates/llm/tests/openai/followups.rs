use super::*;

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
