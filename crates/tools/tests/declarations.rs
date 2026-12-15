//! Cases from draht packages/codemode/test/declarations.test.ts (commit in fixtures/codemode/README.md).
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

#[test]
fn constraints_the_type_cannot_express_go_on_property_comment_lines() {
    let schema = json!({"type":"object","properties":{
        "timeoutMs":{"type":"integer","minimum":0,"maximum":30000,"default":0,"description":"Wait in milliseconds."},
        "id":{"type":"string","pattern":"^[a-z]+$","maxLength":8},
        "tags":{"type":"array","items":{"type":"string"},"maxItems":5,"uniqueItems":true,"deprecated":true},
        "name":{"type":"string"}
    },"required":["id"]});
    assert_eq!(
        render(schema),
        [
            "{",
            "  // @maxLength 8 @pattern ^[a-z]+$",
            "  id: string;",
            "  name?: string;",
            "  // @maxItems 5 @uniqueItems @deprecated",
            "  tags?: Array<string>;",
            "  // Wait in milliseconds.",
            "  // @integer @minimum 0 @maximum 30000 @default 0",
            "  timeoutMs?: number;",
            "}",
        ]
        .join("\n")
    );
}

#[test]
fn optional_fields_read_constraints_from_the_non_null_branch() {
    // Pydantic's `limit: int | None = Field(None, ge=1, le=100)`.
    let schema = json!({"type":"object","properties":{"limit":{
        "anyOf":[{"type":"integer","minimum":1,"maximum":100},{"type":"null"}], "default":null, "title":"Limit"
    }}});
    assert_eq!(render(schema), "{\n  // @integer @minimum 1 @maximum 100\n  limit?: number | null;\n}");
}

#[test]
fn draft_04_exclusive_bounds_are_booleans() {
    let schema = json!({"type":"object","properties":{
        "n":{"type":"integer","minimum":0,"exclusiveMinimum":true,"maximum":10,"exclusiveMaximum":false},
        "m":{"anyOf":[{"type":"number","maximum":5,"exclusiveMaximum":true},{"type":"null"}],"maximum":8}
    }});
    assert_eq!(
        render(schema),
        [
            "{",
            "  // @maximum 8 @exclusiveMaximum 5",
            "  m?: number | null;",
            "  // @integer @exclusiveMinimum 0 @maximum 10",
            "  n?: number;",
            "}",
        ]
        .join("\n")
    );
}

#[test]
fn long_tags_are_left_out() {
    let schema =
        json!({"type":"object","properties":{"config":{"type":"object","default":{"text":"x".repeat(100)}}}});
    assert_eq!(render(schema), "{ config?: { [key: string]: unknown; }; }");
}

#[test]
fn comments_nest_and_an_overlong_type_becomes_unknown() {
    let nested = json!({"type":"object","properties":{"weather":{
        "type":"array","description":"look up weather for a given list of locations",
        "items":{"type":"object","properties":{"location":{"type":"string"}},"required":["location"]}
    }},"required":["weather"]});
    assert_eq!(
        render(nested),
        "{\n  // look up weather for a given list of locations\n  weather: Array<{ location: string; }>;\n}"
    );
    let properties: serde_json::Map<String, Value> =
        (0..50).map(|i| (format!("field{i}"), json!({"type":"string"}))).collect();
    let schema = json!({"type":"object","properties":properties});
    assert_eq!(schema_to_type(&schema, 100), "unknown");
    assert!(render(schema).contains("field49?: string;"));
}

#[test]
fn references_are_bounded_and_cycles_stop() {
    // Each level references the next one twice: unbounded expansion would be exponential.
    let mut defs = serde_json::Map::new();
    for level in 0..40 {
        let next = format!("#/$defs/L{}", level + 1);
        defs.insert(format!("L{level}"), json!({"properties":{"a":{"$ref":next},"b":{"$ref":next}}}));
    }
    defs.insert("L40".into(), json!({"type":"string"}));
    let schema = json!({"$ref":"#/$defs/L0","$defs":defs});
    let text = render(schema);
    // Past the output limit the whole type is given up; either way it stays small.
    // 32 expansions, then `unknown`: 31 nested objects, and the innermost one ends in it.
    assert_eq!(text.matches("a?: {").count(), 31, "{text}");
    assert!(text.contains("{ a?: unknown; b?: unknown; }") && text.ends_with("b?: unknown; }"), "{text}");
    assert!(text.len() <= 16_000);
    // A chain of `$ref`s that never ends in a type is cut, not followed forever.
    assert_eq!(
        render(json!({"$defs":{"a":{"$ref":"#/$defs/b"},"b":{"$ref":"#/$defs/a"}},"$ref":"#/$defs/a"})),
        "unknown"
    );
    let mut deep = json!({"type":"string"});
    for _ in 0..200 {
        deep = json!({"type":"array","items":deep});
    }
    assert_eq!(render(deep).matches("Array<").count(), 64);
}
