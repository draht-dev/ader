//! Script source format: the script body, optionally preceded by one options line.
//!
//! ```text
//! // @options: {"max_output_tokens": 2000, "timeout_ms": 30000}
//! ```

use std::time::Duration;

use serde_json::Value;

const OPTIONS_PREFIX: &str = "// @options:";
const SUPPORTED_FIELDS: &str = "`max_output_tokens` and `timeout_ms`";
/// Largest `timeout_ms` accepted (the maximum delay a JavaScript timer supports).
const MAX_TIMEOUT_MS: u64 = 2_147_483_647;
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

#[derive(Debug, PartialEq)]
pub(crate) struct Parsed {
    /// The script with the options line replaced by an empty line, so line numbers stay.
    pub code: String,
    pub max_output_tokens: Option<u64>,
    pub timeout: Option<Duration>,
}

fn safe_integer(value: &Value) -> Option<u64> {
    let number = value.as_number()?;
    if let Some(n) = number.as_u64() {
        return (n as f64 <= MAX_SAFE_INTEGER).then_some(n);
    }
    // JSON such as `2.0` is the integer 2 for JavaScript.
    let f = number.as_f64()?;
    (f >= 0.0 && f.fract() == 0.0 && f <= MAX_SAFE_INTEGER).then_some(f as u64)
}

fn parse_options(directive: &str) -> Result<(Option<u64>, Option<Duration>), String> {
    let not_object = || format!("@options must be a JSON object with supported fields {SUPPORTED_FIELDS}");
    if directive.is_empty() {
        return Err(not_object());
    }
    let value: Value = serde_json::from_str(directive)
        .map_err(|e| format!("@options must be valid JSON with supported fields {SUPPORTED_FIELDS}: {e}"))?;
    let Value::Object(fields) = value else {
        return Err(not_object());
    };
    if let Some(key) = fields.keys().find(|k| *k != "max_output_tokens" && *k != "timeout_ms") {
        return Err(format!("@options only supports {SUPPORTED_FIELDS}; got `{key}`"));
    }
    let tokens = match fields.get("max_output_tokens") {
        None => None,
        Some(v) => Some(
            safe_integer(v)
                .ok_or("@options field `max_output_tokens` must be a non-negative safe integer")?,
        ),
    };
    let timeout = match fields.get("timeout_ms") {
        None => None,
        Some(v) => match safe_integer(v) {
            Some(ms) if (1..=MAX_TIMEOUT_MS).contains(&ms) => Some(Duration::from_millis(ms)),
            _ => {
                return Err(format!(
                    "@options field `timeout_ms` must be a positive integer up to {MAX_TIMEOUT_MS}"
                ))
            }
        },
    };
    Ok((tokens, timeout))
}

/// Leading whitespace as JavaScript sees it: Rust's `trim_start` keeps the byte-order mark U+FEFF.
fn trim_leading(line: &str) -> &str {
    line.trim_start_matches(is_js_space)
}

fn is_js_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

/// JavaScript's `text.trim() === ""`, which counts the byte-order mark as blank too.
fn is_blank(text: &str) -> bool {
    text.trim_matches(is_js_space).is_empty()
}

/// Splits an optional first-line `// @options: {...}` from the script. Fails for empty input,
/// invalid options, and an options line that is not the first line (it would be ignored silently).
pub(crate) fn parse(input: &str) -> Result<Parsed, String> {
    if is_blank(input) {
        return Err("Expected JavaScript source text (non-empty). Provide JS only, optionally with a first line `// @options: {\"max_output_tokens\": 1000}`.".into());
    }
    if let Some(index) = input
        .split('\n')
        .enumerate()
        .skip(1)
        .find_map(|(i, line)| trim_leading(line).starts_with(OPTIONS_PREFIX).then_some(i))
    {
        return Err(format!(
            "The {OPTIONS_PREFIX} line must be the first line of the input; found one on line {}",
            index + 1
        ));
    }
    let newline = input.find('\n');
    let first = newline.map_or(input, |n| &input[..n]);
    let trimmed = trim_leading(first.trim_end_matches('\r'));
    let Some(directive) = trimmed.strip_prefix(OPTIONS_PREFIX) else {
        return Ok(Parsed { code: input.into(), max_output_tokens: None, timeout: None });
    };
    let code = newline.map_or("", |n| &input[n..]);
    if is_blank(code) {
        return Err("The @options line must be followed by JavaScript source on subsequent lines".into());
    }
    let (max_output_tokens, timeout) = parse_options(directive.trim())?;
    Ok(Parsed { code: code.into(), max_output_tokens, timeout })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(input: &str) -> String {
        parse(input).expect_err(input)
    }

    #[test]
    fn plain_code_is_unchanged() {
        for input in [
            "text('hi')",
            "// just a comment\nreturn 1",
            "// @optionsx {}\ntext(1)",
            "text(\"// @options: {}\")",
        ] {
            assert_eq!(
                parse(input),
                Ok(Parsed { code: input.into(), max_output_tokens: None, timeout: None })
            );
        }
    }

    #[test]
    fn options_line_becomes_an_empty_line() {
        let parsed = parse("// @options: {\"timeout_ms\": 10}\nconst a = 1;\ntext(a)").unwrap();
        assert_eq!(parsed.code, "\nconst a = 1;\ntext(a)");
        assert_eq!(parsed.timeout, Some(Duration::from_millis(10)));

        let parsed = parse("  // @options:{\"max_output_tokens\":0,\"timeout_ms\":1500}\r\ntext(1)").unwrap();
        assert_eq!(parsed.max_output_tokens, Some(0));
        assert_eq!(parsed.timeout, Some(Duration::from_millis(1500)));
        assert_eq!(parse("// @options: {}\ntext(1)").unwrap().code, "\ntext(1)");
        assert_eq!(
            parse("// @options: {\"timeout_ms\": 2.0}\nx").unwrap().timeout,
            Some(Duration::from_millis(2))
        );
    }

    #[test]
    fn options_line_must_be_first() {
        let cases = [
            ("// count things\n// @options: {\"timeout_ms\": 1000}\nwhile (true) {}", 2),
            ("\n  // @options: {\"timeout_ms\": 1000}\nwhile (true) {}", 2),
            ("text(1)\r\n// @options: {\"timeout_ms\": 1}", 2),
            ("// @options: {\"timeout_ms\": 1}\ntext(1)\n// @options: {\"timeout_ms\": 2}", 3),
        ];
        for (input, line) in cases {
            assert_eq!(
                err(input),
                format!(
                    "The // @options: line must be the first line of the input; found one on line {line}"
                )
            );
        }
    }

    #[test]
    fn a_byte_order_mark_counts_as_leading_whitespace() {
        let parsed = parse("\u{feff}// @options: {\"timeout_ms\": 10}\ntext(1)").unwrap();
        assert_eq!(parsed.timeout, Some(Duration::from_millis(10)));
        assert_eq!(parsed.code, "\ntext(1)");
        assert_eq!(
            err("text(1)\n\u{feff}// @options: {\"timeout_ms\": 1}"),
            "The // @options: line must be the first line of the input; found one on line 2"
        );
    }
    #[test]
    fn invalid_input_is_rejected() {
        let cases = [
            ("", "Expected JavaScript source text (non-empty)"),
            ("  \n", "Expected JavaScript source text (non-empty)"),
            ("\u{feff}", "Expected JavaScript source text (non-empty)"),
            (" \u{feff}\n\u{feff} ", "Expected JavaScript source text (non-empty)"),
            (
                "// @options: {\"timeout_ms\": 1}\n\u{feff}",
                "The @options line must be followed by JavaScript source on subsequent lines",
            ),
            (
                "\u{feff}// @options: {\"timeout_ms\": 1}\n \u{feff}\n",
                "The @options line must be followed by JavaScript source on subsequent lines",
            ),
            ("// @options:\ntext(1)", "@options must be a JSON object with supported fields"),
            ("// @options: {timeout_ms: 1}\ntext(1)", "@options must be valid JSON with supported fields"),
            ("// @options: [1]\ntext(1)", "@options must be a JSON object with supported fields"),
            (
                "// @options: {\"yield\": 1}\ntext(1)",
                "@options only supports `max_output_tokens` and `timeout_ms`; got `yield`",
            ),
            (
                "// @options: {\"max_output_tokens\": 1.5}\ntext(1)",
                "@options field `max_output_tokens` must be a non-negative safe integer",
            ),
            (
                "// @options: {\"max_output_tokens\": -1}\ntext(1)",
                "@options field `max_output_tokens` must be a non-negative safe integer",
            ),
            (
                "// @options: {\"timeout_ms\": 0}\ntext(1)",
                "@options field `timeout_ms` must be a positive integer",
            ),
            (
                "// @options: {\"timeout_ms\": 2147483648}\ntext(1)",
                "@options field `timeout_ms` must be a positive integer up to 2147483647",
            ),
            (
                "// @options: {\"timeout_ms\": 1}",
                "The @options line must be followed by JavaScript source on subsequent lines",
            ),
            (
                "// @options: {\"timeout_ms\": 1}\n  \n",
                "The @options line must be followed by JavaScript source on subsequent lines",
            ),
        ];
        for (input, message) in cases {
            assert!(err(input).starts_with(message), "{input:?}: {}", err(input));
        }
    }
}
