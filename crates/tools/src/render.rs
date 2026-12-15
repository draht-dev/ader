//! Signatures as TypeScript text, for the prefix and for `api()`.

use serde_json::Value;

use crate::catalog::SigRef;
use crate::schema::schema_to_type_until;

/// Largest rendered input or output type, in characters, before it becomes `unknown`.
pub(crate) const MAX_TYPE_CHARS: usize = 16_000;
/// A search hit's description up to this many UTF-16 code units is shown whole.
const HIT_DESCRIPTION_CHARS: usize = 600;

/// How much of a description a signature shows. `Summary`: the first sentence. `Hit`: the whole
/// description when it is short. `Full`: all of it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Detail {
    Summary,
    Hit,
    Full,
}

/// Text that cannot end a comment it is put in.
pub(crate) fn comment(text: &str) -> String {
    text.replace("*/", "*\\/")
}

pub(crate) fn doc_comment(description: &str, indent: &str) -> String {
    let text = description.trim();
    if text.is_empty() {
        return String::new();
    }
    let lines: Vec<_> = comment(text).lines().map(str::to_owned).collect();
    if let [line] = lines.as_slice() {
        return format!("{indent}/** {line} */\n");
    }
    let body: Vec<_> = lines
        .iter()
        .map(|l| if l.is_empty() { format!("{indent} *") } else { format!("{indent} * {l}") })
        .collect();
    format!("{indent}/**\n{}\n{indent} */\n", body.join("\n"))
}

/// The first sentence: up to the first period followed by whitespace, or the first line.
/// "e.g." does not end it.
pub(crate) fn first_sentence(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut end = 0;
    while end < chars.len() {
        match chars[end] {
            '\n' => break,
            '.' if chars.get(end + 1).is_none_or(|c| c.is_whitespace()) => break,
            _ => end += 1,
        }
    }
    if chars.get(end) == Some(&'.') {
        end += 1;
    }
    chars[..end].iter().collect::<String>().trim().to_owned()
}

fn type_of(schema: &Value, stop: &dyn Fn() -> bool) -> String {
    schema_to_type_until(schema, MAX_TYPE_CHARS, stop)
}

/// `name(args: In): Promise<Out>;` under its description as a doc comment.
pub(crate) fn signature(sig: SigRef<'_>, name: &str, detail: Detail, stop: &dyn Fn() -> bool) -> String {
    let description = sig.description.trim();
    let first = first_sentence(description);
    let whole =
        detail == Detail::Full || (detail == Detail::Hit && units(description) <= HIT_DESCRIPTION_CHARS);
    let shown = if whole {
        description.to_owned()
    } else if first.len() < description.len() {
        format!("{first} …")
    } else {
        first
    };
    let output = sig.output_schema.map_or_else(|| "unknown".to_owned(), |s| type_of(s, stop));
    format!(
        "{}{name}(args: {}): Promise<{output}>;",
        doc_comment(&shown, ""),
        type_of(sig.input_schema, stop)
    )
}

/// Length in UTF-16 code units, the unit of every size limit of the prompt and of `api()`.
pub(crate) fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The longest prefix of `text` of at most `max` UTF-16 code units, cut between characters.
pub(crate) fn cut_units(text: &str, max: usize) -> &str {
    let mut used = 0;
    for (at, c) in text.char_indices() {
        used += c.len_utf16();
        if used > max {
            return &text[..at];
        }
    }
    text
}
