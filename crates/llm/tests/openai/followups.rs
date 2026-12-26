use super::*;

#[test]
fn byok_without_a_fee_and_only_one_upstream_part_is_unknown() {
    let u = json!({"prompt_tokens": 20, "completion_tokens": 5, "is_byok": true,
        "cost_details": {"upstream_inference_prompt_cost": 0.6}});
    assert!(bill_is_unknown(vec![u]));
}
