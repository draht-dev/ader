//! The frontmatter of a `SKILL.md`: the part of YAML that skills use, and nothing more.
//!
//! Top-level `key: value` lines with plain, quoted and block (`|`, `>`) text. Nested values
//! (`metadata`, lists) are skipped, not read. What YAML would refuse or read differently than it
//! looks (a plain value with `: ` in it) is an error with a way out, never a guess.

/// One top-level entry, unread.
struct Entry<'a> {
    key: &'a str,
    /// What follows the colon on the key's line.
    first: &'a str,
    /// The lines below that belong to it.
    rest: Vec<&'a str>,
}

/// The fields ader reads. Every run of whitespace in a text is one space.
#[derive(Debug, PartialEq)]
pub(crate) struct Fields {
    pub name: Option<String>,
    pub description: Option<String>,
    /// `disable-model-invocation: true`
    pub hidden: bool,
}

/// Reads the frontmatter at the start of `head`, which may be cut anywhere after its end.
pub(crate) fn parse(head: &str) -> Result<Fields, String> {
    let head = head.strip_prefix('\u{feff}').unwrap_or(head);
    let mut lines = head.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return Err("no frontmatter (the first line must be `---`)".into());
    }
    let mut entries: Vec<Entry> = Vec::new();
    let mut closed = false;
    for line in lines {
        if line.trim_end() == "---" {
            closed = true;
            break;
        }
        let nested = line.trim().is_empty() || line.starts_with([' ', '\t', '-']);
        match entries.last_mut() {
            Some(entry) if nested => entry.rest.push(line),
            None if line.trim().is_empty() => {}
            _ if line.starts_with('#') => {}
            _ => entries.push(entry(line)?),
        }
    }
    if !closed {
        return Err("the frontmatter has no closing `---` (in the first 16 KiB, in UTF-8)".into());
    }
    for (i, e) in entries.iter().enumerate() {
        if entries[..i].iter().any(|other| other.key == e.key) {
            return Err(format!("the field `{}` is there twice", e.key));
        }
    }
    let field = |key: &str| {
        let found = entries.iter().find(|e| e.key == key);
        found.map(|e| text(e).map_err(|why| format!("`{key}`: {why}"))).transpose()
    };
    let hidden = match field("disable-model-invocation")? {
        None => false,
        Some(Scalar::Plain(v)) if v.is_empty() || v.eq_ignore_ascii_case("false") => false,
        Some(Scalar::Plain(v)) if v.eq_ignore_ascii_case("true") => true,
        Some(_) => return Err("`disable-model-invocation` must be true or false".into()),
    };
    Ok(Fields {
        name: string("name", field("name")?)?,
        description: string("description", field("description")?)?,
        hidden,
    })
}

fn entry(line: &str) -> Result<Entry<'_>, String> {
    let broken = || format!("`{}` is not a `key: value` line", line.trim());
    let (key, first) = line.split_once(':').ok_or_else(broken)?;
    let key = key.trim_end();
    let known = !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c));
    if !known || !(first.is_empty() || first.starts_with([' ', '\t'])) {
        return Err(broken());
    }
    Ok(Entry { key, first: first.trim(), rest: Vec::new() })
}

enum Scalar {
    /// Unquoted, so it can also be a number, a truth value or nothing.
    Plain(String),
    Text(String),
}

/// `None` for an absent or empty field.
fn string(key: &str, value: Option<Scalar>) -> Result<Option<String>, String> {
    let text = match value {
        None => return Ok(None),
        Some(Scalar::Text(text)) => text,
        Some(Scalar::Plain(text)) => {
            let word = matches!(text.to_ascii_lowercase().as_str(), "~" | "null" | "true" | "false");
            let number = text.starts_with(|c: char| c.is_ascii_digit() || "+-.".contains(c));
            if word || (number && text.parse::<f64>().is_ok()) {
                return Err(format!("`{key}` must be text; put it in quotes"));
            }
            text
        }
    };
    Ok(Some(text).filter(|t| !t.is_empty()))
}

fn text(entry: &Entry) -> Result<Scalar, String> {
    let all = || std::iter::once(entry.first).chain(entry.rest.iter().copied());
    match entry.first.chars().next() {
        Some('|' | '>') => {
            let header = entry.first[1..].split(" #").next().unwrap_or_default().trim();
            if !header.chars().all(|c| matches!(c, '+' | '-' | '1'..='9')) {
                return Err("a block text starts on the line after its `|` or `>`".into());
            }
            Ok(Scalar::Text(squeeze(&entry.rest.join(" "))))
        }
        Some(quote @ ('"' | '\'')) => {
            let joined = all().collect::<Vec<_>>().join("\n");
            let (value, after) = quoted(&joined[1..], quote)?;
            let after = after.trim();
            if !(after.is_empty() || after.starts_with('#')) {
                return Err("there is text after the closing quote".into());
            }
            Ok(Scalar::Text(squeeze(&value)))
        }
        _ => plain(all()).map(Scalar::Plain),
    }
}

fn plain<'a>(lines: impl Iterator<Item = &'a str>) -> Result<String, String> {
    let mut out = String::new();
    let mut commented = false;
    for line in lines.map(str::trim).filter(|l| !l.is_empty()) {
        if line.starts_with('#') {
            commented = !out.is_empty();
            continue;
        }
        if commented {
            return Err("there is text after a comment; put the value in quotes".into());
        }
        let value = match line.find(" #") {
            Some(at) => {
                commented = true;
                line[..at].trim_end()
            }
            None => line,
        };
        if value.contains(": ") || value.contains(":\t") || value.ends_with(':') {
            return Err("a value with `: ` in it must be in quotes".into());
        }
        let first = value.chars().next().unwrap_or_default();
        let indicator = "[]{},&*!|>'\"%@`".contains(first)
            || (matches!(first, '-' | '?') && value[1..].chars().next().is_none_or(char::is_whitespace));
        if out.is_empty() && indicator {
            return Err(
                "expected one text; put a value that starts with a special character in quotes".into()
            );
        }
        out.push_str(if out.is_empty() { "" } else { " " });
        out.push_str(value);
    }
    Ok(squeeze(&out))
}

/// The text up to the closing quote (the opening one is gone), and what follows it.
fn quoted(source: &str, quote: char) -> Result<(String, &str), String> {
    let mut out = String::new();
    let mut chars = source.char_indices();
    while let Some((at, c)) = chars.next() {
        if c == quote {
            // In single quotes a quote is written twice.
            if quote == '\'' && source[at + 1..].starts_with('\'') {
                chars.next();
                out.push('\'');
                continue;
            }
            return Ok((out, &source[at + 1..]));
        }
        if c != '\\' || quote == '\'' {
            out.push(c);
            continue;
        }
        let escape = chars.next().map(|(_, e)| e).unwrap_or_default();
        let hex = match escape {
            'n' | 'r' | 't' => {
                out.push(' ');
                continue;
            }
            '"' | '\\' | '/' | ' ' => {
                out.push(escape);
                continue;
            }
            'x' => 2,
            'u' => 4,
            'U' => 8,
            _ => return Err(format!("unknown escape `\\{}`", escape.escape_default())),
        };
        let digits: String = chars.by_ref().take(hex).map(|(_, d)| d).collect();
        let code = (digits.len() == hex).then(|| u32::from_str_radix(&digits, 16).ok()).flatten();
        out.push(code.and_then(char::from_u32).ok_or_else(|| format!("bad escape `\\{escape}`"))?);
    }
    Err("the closing quote is missing".into())
}

fn squeeze(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(body: &str) -> Result<Fields, String> {
        parse(&format!("---\n{body}\n---\n# Body\nname: not this one\n"))
    }

    fn description(body: &str) -> Result<Option<String>, String> {
        read(body).map(|f| f.description)
    }

    #[test]
    fn every_way_to_write_a_text_gives_the_same_description() {
        for body in [
            "description: Use it, don't guess",
            "description: Use it,\n  don't guess",
            "description:\n  Use it,\n  don't guess",
            "description: Use it, don't guess # a comment",
            "description: \"Use it, don't guess\"",
            "description: \"Use it,\n  don\\u0027t guess\" # a comment",
            "description: 'Use it, don''t guess'",
            "description: >-\n  Use it,\n  don't guess\n",
            "description: |\n    Use it,\n    don't guess\nlicense: MIT",
            "metadata:\n  description: nested\n  tags:\n  - a\ndescription: Use it, don't guess\ntools:\n- b",
            "# first a comment\n\ndescription: Use it, don't guess\r",
        ] {
            assert_eq!(description(body), Ok(Some("Use it, don't guess".to_owned())), "{body}");
        }
    }

    #[test]
    fn what_yaml_reads_differently_than_it_looks_is_an_error() {
        for body in [
            "description: Use when: always",
            "description: [a, b]",
            "description:\n  - a",
            "description:\n  nested: map",
            "description: \"open",
            "description: \"a\" b",
            "description: \"\\q\"",
            "description: \"joined\\\n  lines\"",
            "description: 12",
            "description: true",
            "description: a\ndescription: b",
            "description: a\nno colon here",
            "description: a\ndisable-model-invocation: maybe",
        ] {
            assert!(read(body).is_err(), "{body}");
        }
        assert!(parse("# No frontmatter\n").is_err());
        assert!(parse("---\ndescription: never closed\n").is_err());
    }

    #[test]
    fn absent_and_empty_fields_are_none() {
        let fields = read("name:\nlicense: MIT\ndisable-model-invocation: true").unwrap();
        assert_eq!(fields, Fields { name: None, description: None, hidden: true });
    }
}
