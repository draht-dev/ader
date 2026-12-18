//! Strict JSON for what a provider sends: the usual parser, except that an object member given twice
//! is an error (the usual parser keeps the last one, so which of two values was meant could not be
//! said), and so is anything it cannot hold (nesting over its limit, a number out of range, invalid
//! UTF-8). A provider event or a complete error body that does not parse this way is malformed, and
//! what it billed is unknown: see the module `openai`.

use std::fmt;

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

/// A [`Value`] that refuses repeated object members while it is read.
struct Strict(Value);

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(Value::Number(v.into()))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(Value::Number(v.into()))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
        Number::from_f64(v).map(Value::Number).ok_or_else(|| E::custom("a number out of range"))
    }

    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_owned()))
    }

    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }

    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(Strict(v)) = seq.next_element()? {
            items.push(v);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut members = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if members.contains_key(&key) {
                return Err(de::Error::custom(format!("the member `{key}` is given twice")));
            }
            let Strict(v) = map.next_value()?;
            members.insert(key, v);
        }
        Ok(Value::Object(members))
    }
}

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(StrictVisitor).map(Strict)
    }
}

/// Parses one JSON value and nothing else.
pub(crate) fn parse(bytes: &[u8]) -> Result<Value, String> {
    serde_json::from_slice::<Strict>(bytes).map(|s| s.0).map_err(|e| e.to_string())
}

pub(crate) fn parse_str(text: &str) -> Result<Value, String> {
    parse(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_member_given_twice_is_refused_at_any_depth() {
        for text in [
            r#"{"a":1,"a":2}"#,
            r#"{"x":{"a":1,"a":1}}"#,
            r#"[{"usage":{"total_tokens":220,"total_tokens":0}}]"#,
        ] {
            assert!(parse_str(text).is_err(), "{text}");
        }
        assert_eq!(parse_str(r#"{"a":1,"b":[1,2,{"c":null}]}"#).unwrap()["b"][2]["c"], Value::Null);
    }

    #[test]
    fn what_the_parser_cannot_hold_and_bad_utf8_are_refused() {
        assert!(parse_str(r#"{"a":1e9999}"#).is_err());
        assert!(parse_str(&format!("{}{}", "[".repeat(400), "]".repeat(400))).is_err());
        assert!(parse(b"{\"a\":\"\xff\"}").is_err());
        assert!(parse_str(r#"{"a":1} {"b":2}"#).is_err());
        assert!(parse_str(r#"{"a":1,}"#).is_err());
    }
}
