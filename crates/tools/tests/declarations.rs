//! Cases from draht 71a6ebb8b, packages/codemode/test/declarations.test.ts.
//! Keep expected strings independent of the Rust renderer; no JS toolchain needed for cargo test.

use ader_tools::schema_to_type;
use serde_json::{json, Value};

fn render(schema: Value) -> String {
    schema_to_type(&schema, 16_000)
}

#[test]
fn primitives_literals_and_composition() {
    for (schema, expected) in [
        (json!(true), "unknown"),
        (json!(false), "never"),
        (json!({"type":"integer"}), "number"),
        (json!({"type":["string","null"]}), "string | null"),
        (json!({"const":"a"}), r#""a""#),
        (json!({"enum":["a",1,null]}), r#""a" | 1 | null"#),
        (json!({"anyOf":[{"type":"string"},{}]}), "unknown"),
        (json!({"oneOf":[{"type":"string"},{"type":"string"}]}), "string"),
        (
            json!({"allOf":[{"anyOf":[{"type":"string"},{"type":"number"}]},{"const":1}]}),
            "(string | number) & 1",
        ),
        (json!({"type":"array","items":{"type":"string"}}), "Array<string>"),
        (json!({"type":"array","prefixItems":[{"type":"string"},{"type":"number"}]}), "[string, number]"),
        (json!({"type":"array"}), "unknown[]"),
        (json!({"type":"object"}), "{ [key: string]: unknown; }"),
        (json!({"type":"object","properties":{},"additionalProperties":false}), "{}"),
        (json!({"additionalProperties":{"type":"number"}}), "{ [key: string]: number; }"),
    ] {
        assert_eq!(render(schema), expected);
    }
}

#[test]
fn optional_fields_are_sorted_and_quoted() {
    let schema = json!({
        "type":"object", "properties":{"max-lines":{"type":"number"}, "city":{"type":"string"}},
        "required":["city"], "additionalProperties":false
    });
    assert_eq!(render(schema), r#"{ city: string; "max-lines"?: number; }"#);
}

#[test]
fn local_references_resolve_and_recursive_or_remote_ones_stop() {
    let schema = json!({
        "properties":{
            "item":{"$ref":"#/$defs/Item"}, "legacy":{"$ref":"#/definitions/Legacy"},
            "remote":{"$ref":"https://example.com/schema.json"}
        },
        "required":["item"],
        "$defs":{"Item":{"properties":{"id":{"type":"string"},"parent":{"$ref":"#/$defs/Item"}},"required":["id"]}},
        "definitions":{"Legacy":{"enum":["a","b"]}}
    });
    assert_eq!(
        render(schema),
        r#"{ item: { id: string; parent?: unknown; }; legacy?: "a" | "b"; remote?: unknown; }"#
    );
    for (key, reference) in [("a/b", "a~1b"), ("c~d", "c~0d"), ("e f", "e%20f")] {
        assert_eq!(
            render(json!({"$defs":{(key):{"type":"string"}}, "$ref":format!("#/$defs/{reference}")})),
            "string"
        );
    }
    for reference in ["#", "#/missing", "#/$defs/%E0%A4%A"] {
        assert_eq!(render(json!({"$ref":reference})), "unknown");
    }
}

#[test]
fn nested_comments_and_constraint_budget() {
    let schema = json!({"properties":{"outer":{"description":"Outer",
        "properties":{"inner":{"type":"string","description":"Inner"}}}}});
    assert_eq!(render(schema), "{\n  // Outer\n  outer?: {\n    // Inner\n    inner?: string;\n  };\n}");
    let schema = json!({"properties":{"n":{"type":"integer","minimum":1}}});
    assert_eq!(schema_to_type(&schema, 100), "{\n  // @integer @minimum 1\n  n?: number;\n}");
    assert_eq!(schema_to_type(&schema, 20), "{ n?: number; }");
    assert_eq!(schema_to_type(&schema, 10), "unknown");
}

#[test]
fn nullable_fields_combine_bounds_including_openapi_exclusive_flags() {
    let schema = json!({"properties":{"n":{
        "anyOf":[{"type":"integer","minimum":10,"maximum":50,"format":"int32"},{"type":"null"}],
        "minimum":0,"maximum":20,"format":"port"
    }}});
    assert_eq!(
        render(schema),
        "{\n  // @integer @minimum 10 @maximum 20 @format port @format int32\n  n?: number | null;\n}"
    );
    let schema = json!({"properties":{"n":{
        "type":"integer","minimum":0,"exclusiveMinimum":true,"maximum":10,"exclusiveMaximum":false
    }}});
    assert_eq!(render(schema), "{\n  // @integer @exclusiveMinimum 0 @maximum 10\n  n?: number;\n}");
}

#[test]
fn property_tags_cannot_break_comment_lines() {
    let schema = json!({"properties":{"sep":{
        "type":"string", "pattern":"^[\r\n\u{2028}\u{2029}]$", "default":"\u{2028}", "description":"a\u{2028}b"
    }}});
    assert_eq!(render(schema), "{\n  // a\n  // b\n  // @pattern ^[\\u000d\\u000a\\u2028\\u2029]$ @default \"\\u2028\"\n  sep?: string;\n}");
}
