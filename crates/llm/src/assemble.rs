//! Tool-call assembly for the Chat Completions stream.
//!
//! The stream is only recorded while it runs: every `tool_calls` entry becomes a [`Fragment`], verbatim
//! and in order. The calls are worked out once, when the stream has ended, by [`assemble`], a pure
//! function. Nothing runs before the stream ends, so nothing needs a call's identity earlier.
//!
//! The rules are deliberately few. What they do not place without doubt is an ambiguity, and an
//! ambiguity fails the whole turn: no tool runs, and the caller still reads the rest of the stream
//! for the usage that bills it. Refusing a malformed stream is acceptable; running changed code is not.
//!
//! # Rules
//!
//! 0. An entry with no id, no index, no name and no `arguments` field at all carries nothing and is
//!    ignored; one with an index or an id was announced as a call and is never dropped (with no name it is
//!    an ambiguity). Every other entry is a fragment, and its argument text (the empty string and
//!    whitespace included) is payload: it is appended to its call verbatim, never trimmed or dropped.
//! 1. If any fragment carries an `index`, every fragment must. The index is the key of the call. Its
//!    id and name may be on any of its fragments but must agree (one id, one name per index), and an
//!    id must not be on two indexes.
//! 2. If no fragment has an index, a fragment with an id opens or continues that id's call (one name
//!    per id). A fragment with neither continues the single call that is open, that is, one that has an
//!    id, a name or arguments but whose arguments are not yet one whole JSON value (a call with only an
//!    id is open: its payload is still to come); a keyless fragment that carries a name starts a call
//!    of its own when none is open (an Ollama-style stream of whole calls). With several calls open,
//!    or none open and no name, the turn is ambiguous. A later fragment never binds a key to an
//!    earlier one: there is no late pairing.
//! 3. Where a call's arguments are whole is decided by a small tokenizer (bracket depth, strings, escapes,
//!    scalar tokens), not by `serde_json`, so a value it cannot hold (a huge number, deep nesting) still
//!    ends where it ends. A second payload for a call that is whole is no ambiguity of placement: the text
//!    is kept as it came (`true {..}`, two objects back to back) and fails the strict parse of the caller
//!    like any other arguments that are not one object, so every call of the turn gets an error result.
//! 4. Any tool-call fragment after the `finish_reason` is an ambiguity, and so is a call that never
//!    got a name.
//! 5. Calls come out in the order of their earliest fragment.
//!
//! Once placed, the arguments of every call are parsed strictly by the caller (one object, no member
//! given twice, no value `serde_json` cannot hold). A turn runs all its tools or none: if one call
//! fails that, no call of the turn runs.

use std::collections::{BTreeSet, HashMap};

/// One entry of a `tool_calls` array, as received.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Fragment {
    pub(crate) index: Option<u64>,
    pub(crate) id: Option<String>,
    pub(crate) name: Option<String>,
    /// The arguments text of this fragment (an object-valued `arguments` as its JSON text).
    pub(crate) args: String,
    /// The entry had an `arguments` field (not absent, not null).
    pub(crate) args_present: bool,
    /// Provider fields of the call that are sent back as they came (Gemini's `extra_content`).
    pub(crate) extra: Option<serde_json::Value>,
    /// It came after a `finish_reason`.
    pub(crate) after_finish: bool,
}

/// A call as the rules place it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AssembledCall {
    pub(crate) id: Option<String>,
    pub(crate) name: String,
    pub(crate) args: String,
    /// The `extra_content` of its last fragment that had one.
    pub(crate) extra: Option<serde_json::Value>,
}

/// Why the fragments cannot be assembled into calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ambiguity {
    /// Rule 4.
    AfterFinish,
    /// Rules 1 and 2: an id, an index or a name contradicts the call it belongs to.
    Conflict,
    /// Rules 1 and 2: the fragment cannot be placed with certainty.
    Unplaceable,
    /// Rule 4: a call has an id or arguments but never a name.
    Nameless,
}

impl std::fmt::Display for Ambiguity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::AfterFinish => "the server sent a tool call after the finish_reason",
            Self::Conflict => "conflicting tool call identity: one call was given two ids, indexes or names",
            Self::Unplaceable => "ambiguous tool calls: a fragment cannot be placed with certainty",
            Self::Nameless => "a tool call never got a name",
        })
    }
}

/// Follows the arguments text as it grows, without parsing it again: where it stands in a JSON value.
#[derive(Debug, Clone, Default)]
pub(crate) struct Scan {
    depth: u32,
    in_string: bool,
    escaped: bool,
    started: bool,
    done: bool,
    /// The text does not begin a JSON value: it never becomes a whole one.
    not_json: bool,
    /// A top-level scalar (`true`, `null`, a number) under way.
    token: String,
}

/// The longest scalar token followed; a longer one is no JSON number or literal anyway.
const MAX_TOKEN: usize = 64;

impl Scan {
    /// No value is under way: none has begun, or the last one is whole.
    pub(crate) fn idle(&self) -> bool {
        !self.started || self.complete()
    }

    // At a fragment boundary a complete literal or number needs no trailing space.
    // Keep the token itself so a keyed continuation can still extend a number.
    fn complete(&self) -> bool {
        self.done || (!self.not_json && !self.token.is_empty() && scalar(&self.token))
    }

    pub(crate) fn feed(&mut self, text: &str) {
        for c in text.chars() {
            self.step(c);
        }
    }

    fn step(&mut self, c: char) {
        if self.not_json {
            return;
        }
        if self.done {
            return;
        }
        if self.in_string {
            match c {
                _ if self.escaped => self.escaped = false,
                '\\' => self.escaped = true,
                '"' => {
                    self.in_string = false;
                    self.done = self.depth == 0;
                }
                _ => {}
            }
            return;
        }
        if !self.token.is_empty() {
            let ends = c.is_whitespace() || matches!(c, '{' | '}' | '[' | ']' | '"' | ',' | ':');
            if !ends {
                self.token.push(c);
                self.not_json = self.token.len() > MAX_TOKEN;
                return;
            }
            if !scalar(&self.token) {
                self.not_json = true;
                return;
            }
            self.token.clear();
            self.done = true;
            return;
        }
        match c {
            c if c.is_whitespace() => {}
            '{' | '[' => {
                self.started = true;
                self.depth += 1;
            }
            '}' | ']' if self.started && self.depth > 0 => {
                self.depth -= 1;
                self.done = self.depth == 0;
            }
            '"' => {
                self.started = true;
                self.in_string = true;
            }
            '}' | ']' | ',' | ':' if self.depth == 0 => self.not_json = true,
            ',' | ':' => {}
            _ if self.depth == 0 => {
                self.started = true;
                self.token.push(c);
            }
            _ => {}
        }
    }
}

/// A JSON literal or number.
fn scalar(token: &str) -> bool {
    if matches!(token, "true" | "false" | "null") {
        return true;
    }
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let s = token.strip_prefix('-').unwrap_or(token);
    let (mantissa, exponent) = match s.split_once(['e', 'E']) {
        Some((m, e)) => (m, Some(e)),
        None => (s, None),
    };
    let (whole, fraction) = match mantissa.split_once('.') {
        Some((w, f)) => (w, Some(f)),
        None => (mantissa, None),
    };
    let int_ok = whole == "0" || (digits(whole) && !whole.starts_with('0'));
    int_ok
        && fraction.is_none_or(digits)
        && exponent.is_none_or(|e| digits(e.strip_prefix(['+', '-']).unwrap_or(e)))
}

/// Takes the `extra_content` of one more fragment: an empty object never replaces a value, the same value
/// again changes nothing, and two different values cannot be told apart, so the caller refuses them.
pub(crate) fn merge_extra(into: &mut Option<serde_json::Value>, new: &serde_json::Value) -> Result<(), ()> {
    let empty = |v: &serde_json::Value| v.as_object().is_some_and(serde_json::Map::is_empty);
    match into {
        None => *into = Some(new.clone()),
        Some(old) if empty(old) => *old = new.clone(),
        Some(_) if empty(new) => {}
        Some(old) if old == new => {}
        Some(_) => return Err(()),
    }
    Ok(())
}

/// A call as it is worked out: the fragments that belong to it, fed in stream order.
struct Group {
    id: Option<String>,
    name: Option<String>,
    args: String,
    extra: Option<serde_json::Value>,
    scan: Scan,
    /// Position of its first fragment: the order the calls come out in.
    first: usize,
    /// It was named by an explicit index or id: a call the server announced, never dropped as empty.
    keyed: bool,
}

impl Group {
    fn new(first: usize, keyed: bool) -> Self {
        Self { id: None, name: None, args: String::new(), extra: None, scan: Scan::default(), first, keyed }
    }

    /// Has begun (an id, a name or argument text) and is not yet a whole value: a call that is only an
    /// id is open, its arguments are still to come.
    fn open(&self) -> bool {
        (self.name.is_some() || self.id.is_some() || !self.args.trim().is_empty()) && !self.scan.complete()
    }

    fn add(&mut self, f: &Fragment) -> Result<(), Ambiguity> {
        for (known, new) in [(&mut self.name, &f.name), (&mut self.id, &f.id)] {
            match (&*known, new) {
                (Some(a), Some(b)) if a != b => return Err(Ambiguity::Conflict),
                (None, Some(b)) => *known = Some(b.clone()),
                _ => {}
            }
        }
        if let Some(new) = &f.extra {
            if merge_extra(&mut self.extra, new).is_err() {
                return Err(Ambiguity::Conflict);
            }
        }
        self.args.push_str(&f.args);
        self.scan.feed(&f.args);
        Ok(())
    }
}

/// Resolves the recorded fragments into calls. See the module documentation for the rules.
pub(crate) fn assemble(fragments: &[Fragment]) -> Result<Vec<AssembledCall>, Ambiguity> {
    if fragments.iter().any(|f| f.after_finish) {
        return Err(Ambiguity::AfterFinish);
    }
    let carries = |f: &&Fragment| {
        f.index.is_some() || f.id.is_some() || f.name.is_some() || f.args_present || f.extra.is_some()
    };
    let used: Vec<(usize, &Fragment)> = fragments.iter().enumerate().filter(|(_, f)| carries(f)).collect();
    // A fragment with only `extra_content` has no key to place by whatever the others carry.
    let extra_only = |f: &Fragment| {
        f.index.is_none() && f.id.is_none() && f.name.is_none() && f.args.is_empty() && f.extra.is_some()
    };
    let indexed = used.iter().any(|(_, f)| f.index.is_some());
    if indexed && used.iter().any(|(_, f)| f.index.is_none()) {
        return Err(Ambiguity::Unplaceable);
    }
    let mut groups: Vec<Group> = Vec::new();
    let mut by_key: HashMap<(bool, String), usize> = HashMap::new();
    let mut index_of_id: HashMap<&str, u64> = HashMap::new();
    let mut open: BTreeSet<usize> = BTreeSet::new();
    for (i, f) in used {
        let key = match (f.index, &f.id) {
            (Some(n), id) => {
                if let Some(id) = id {
                    if index_of_id.insert(id, n).is_some_and(|other| other != n) {
                        return Err(Ambiguity::Conflict);
                    }
                }
                Some((true, n.to_string()))
            }
            (None, Some(id)) => Some((false, id.clone())),
            (None, None) => None,
        };
        let g = match key {
            Some(key) => *by_key.entry(key).or_insert_with(|| {
                groups.push(Group::new(i, true));
                groups.len() - 1
            }),
            // A fragment with nothing but `extra_content` has no key: it goes to the one call that could take it, the
            // single open call of an unindexed stream, and is an ambiguity everywhere else.
            None if extra_only(f) => {
                let mut now = open.iter().copied();
                match (indexed, now.next(), now.next()) {
                    (false, Some(g), None) => g,
                    _ => return Err(Ambiguity::Unplaceable),
                }
            }
            None => {
                let mut now = open.iter().copied();
                match (now.next(), now.next(), f.name.is_some()) {
                    (Some(g), None, _) => g,
                    (None, _, true) => {
                        groups.push(Group::new(i, false));
                        groups.len() - 1
                    }
                    _ => return Err(Ambiguity::Unplaceable),
                }
            }
        };
        groups[g].add(f)?;
        if groups[g].open() {
            open.insert(g);
        } else {
            open.remove(&g);
        }
    }
    groups.sort_by_key(|g| g.first);
    let mut calls = Vec::new();
    for group in groups {
        if !group.keyed && group.name.is_none() && group.id.is_none() && group.args.is_empty() {
            continue;
        }
        let Some(name) = group.name else {
            return Err(Ambiguity::Nameless);
        };
        calls.push(AssembledCall { id: group.id, name, args: group.args, extra: group.extra });
    }
    Ok(calls)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(index: Option<u64>, id: Option<&str>, name: Option<&str>, args: &str) -> Fragment {
        Fragment {
            index,
            id: id.map(str::to_owned),
            name: name.map(str::to_owned),
            args: args.to_owned(),
            args_present: true,
            extra: None,
            after_finish: false,
        }
    }

    /// An entry that has no `arguments` field.
    fn bare(index: Option<u64>, id: Option<&str>, name: Option<&str>) -> Fragment {
        Fragment { args_present: false, ..f(index, id, name, "") }
    }

    const A: &str = "{\"code\":\"42\"}";
    const B: &str = "{\"code\":\"43\"}";
    const C: &str = "{\"code\":\"44\"}";

    type Expected = Result<Vec<(String, String, String)>, Ambiguity>;

    fn shown(calls: Result<Vec<AssembledCall>, Ambiguity>) -> Expected {
        calls.map(|v| v.into_iter().map(|c| (c.id.unwrap_or_default(), c.name, c.args)).collect())
    }

    fn call(id: &str, name: &str, args: &str) -> (String, String, String) {
        (id.to_owned(), name.to_owned(), args.to_owned())
    }

    /// Every shape the reviews of this slice raised, with the one answer the rules give.
    #[test]
    fn the_rules_give_one_answer_for_every_shape_that_was_raised() {
        let n = Some("codemode");
        let cases: Vec<(&str, Vec<Fragment>, Expected)> = vec![
            ("nothing", vec![], Ok(vec![])),
            (
                "entries that carry nothing are ignored",
                vec![bare(None, None, None), bare(None, None, None)],
                Ok(vec![]),
            ),
            (
                "an entry with an index and no name is a call that was announced and has none, even when empty",
                vec![f(Some(0), None, None, ""), f(Some(1), Some("b"), n, A)],
                Err(Ambiguity::Nameless),
            ),
            (
                "an extra_content alone goes to the single open call of an unindexed stream",
                vec![f(None, Some("a"), n, "{\"code\":"), Fragment { extra: Some(serde_json::json!({"s": 1})), ..bare(None, None, None) }, f(None, None, None, "\"42\"}")],
                Ok(vec![call("a", "codemode", A)]),
            ),
            (
                "an extra_content alone with no open call, or in an indexed stream, cannot be placed",
                vec![f(None, Some("a"), n, A), Fragment { extra: Some(serde_json::json!({"s": 1})), ..bare(None, None, None) }],
                Err(Ambiguity::Unplaceable),
            ),
            (
                "an extra_content alone in an indexed stream cannot be placed",
                vec![f(Some(0), Some("a"), n, "{"), Fragment { extra: Some(serde_json::json!({"s": 1})), ..bare(None, None, None) }],
                Err(Ambiguity::Unplaceable),
            ),
            (
                "indexed call in pieces",
                vec![f(Some(0), Some("a"), n, "{\"code\":"), f(Some(0), None, None, "\"42\"}")],
                Ok(vec![call("a", "codemode", A)]),
            ),
            (
                "ids repeated in every fragment, interleaved, no index",
                vec![
                    f(None, Some("a"), n, "{\"code\":"),
                    f(None, Some("b"), n, "{\"code\":"),
                    f(None, Some("a"), n, "\"42\"}"),
                    f(None, Some("b"), n, "\"43\"}"),
                ],
                Ok(vec![call("a", "codemode", A), call("b", "codemode", B)]),
            ),
            (
                "trailing empty and blank fragments of a complete call are payload, verbatim",
                vec![f(None, Some("a"), n, A), f(None, Some("a"), None, ""), f(None, Some("a"), None, " ")],
                Ok(vec![call("a", "codemode", &format!("{A} "))]),
            ),
            (
                "indexed calls interleaved, the id repeated or not",
                vec![
                    f(Some(0), Some("a"), n, "{\"code\":"),
                    f(Some(1), Some("b"), n, "{\"code\":"),
                    f(Some(0), None, None, "\"42\"}"),
                    f(Some(1), Some("b"), None, "\"43\"}"),
                ],
                Ok(vec![call("a", "codemode", A), call("b", "codemode", B)]),
            ),
            (
                "whole object calls without id or index are separate",
                vec![f(None, None, n, A), f(None, None, n, B)],
                Ok(vec![call("", "codemode", A), call("", "codemode", B)]),
            ),
            (
                "a name alone, then its arguments",
                vec![f(None, None, n, ""), f(None, None, None, A)],
                Ok(vec![call("", "codemode", A)]),
            ),
            (
                "the name repeated while the call is open",
                vec![f(None, None, n, "{\"code\":"), f(None, None, n, "\"42\"}")],
                Ok(vec![call("", "codemode", A)]),
            ),
            (
                "keyless pieces, a space between them is payload",
                vec![
                    f(None, None, n, "{\"code\":\"return 'a"),
                    f(None, None, None, " "),
                    f(None, None, None, "b'\"}"),
                ],
                Ok(vec![call("", "codemode", "{\"code\":\"return 'a b'\"}")]),
            ),
            (
                "arguments that are not JSON stay one call for the model to answer",
                vec![f(None, Some("a"), n, "not json")],
                Ok(vec![call("a", "codemode", "not json")]),
            ),
            (
                "a scalar value is one value",
                vec![f(None, Some("a"), n, "true ")],
                Ok(vec![call("a", "codemode", "true ")]),
            ),
            (
                "braces and escapes inside a string do not end the value",
                vec![f(None, Some("a"), n, "{\"code\":\"}\\\"{\"}")],
                Ok(vec![call("a", "codemode", "{\"code\":\"}\\\"{\"}")]),
            ),
            // Identity.
            (
                "two complete calls, one id",
                vec![f(None, Some("a"), n, A), f(None, Some("a"), n, B), f(None, Some("c"), n, A)],
                Ok(vec![call("a", "codemode", &format!("{A}{B}")), call("c", "codemode", A)]),
            ),
            (
                "two complete calls, one index",
                vec![f(Some(0), Some("a"), n, A), f(Some(0), Some("a"), n, B), f(Some(1), Some("c"), n, A)],
                Ok(vec![call("a", "codemode", &format!("{A}{B}")), call("c", "codemode", A)]),
            ),
            (
                "a second complete payload for an index",
                vec![f(Some(0), Some("a"), n, A), f(Some(0), None, None, B)],
                Ok(vec![call("a", "codemode", &format!("{A}{B}"))]),
            ),
            (
                "two objects back to back in one call",
                vec![f(None, Some("a"), n, &format!("{A}{B}"))],
                Ok(vec![call("a", "codemode", &format!("{A}{B}"))]),
            ),
            (
                "an id on two indexes",
                vec![f(Some(0), Some("a"), n, "{"), f(Some(1), Some("a"), None, "}")],
                Err(Ambiguity::Conflict),
            ),
            (
                "two ids for one index",
                vec![f(Some(0), Some("a"), n, "{"), f(Some(0), Some("b"), None, "}")],
                Err(Ambiguity::Conflict),
            ),
            (
                "two names for one index",
                vec![f(Some(0), Some("a"), n, "{"), f(Some(0), None, Some("other"), "}")],
                Err(Ambiguity::Conflict),
            ),
            // R1: an index on some fragments only, no late pairing.
            (
                "an id, then an index without the id: no pairing",
                vec![f(None, Some("a"), n, ""), f(Some(0), None, None, A)],
                Err(Ambiguity::Unplaceable),
            ),
            (
                "an id-only prefix, an index-only middle, the id again",
                vec![
                    f(None, Some("a"), n, "{\"code\":\"return 4"),
                    f(Some(0), None, None, "2"),
                    f(None, Some("a"), None, "\"}"),
                ],
                Err(Ambiguity::Unplaceable),
            ),
            (
                "the same with the name repeated on the middle fragment",
                vec![
                    f(None, Some("a"), n, "{\"code\":\"return 4"),
                    f(Some(0), None, n, "2"),
                    f(None, Some("a"), None, "\"}"),
                ],
                Err(Ambiguity::Unplaceable),
            ),
            (
                "an id with no arguments, a keyless complete call, an indexed named complete call",
                vec![f(None, Some("a"), n, ""), f(None, None, n, A), f(Some(1), None, n, B)],
                Err(Ambiguity::Unplaceable),
            ),
            (
                "indexed and keyless fragments in one turn",
                vec![f(None, Some("a"), n, A), f(Some(1), None, n, B)],
                Err(Ambiguity::Unplaceable),
            ),
            // R2: keyless fragments.
            (
                "a keyless space between two open indexed calls",
                vec![
                    f(Some(0), Some("a"), n, "{\"code\":"),
                    f(Some(1), Some("b"), n, "{\"code\":"),
                    f(None, None, None, " "),
                ],
                Err(Ambiguity::Unplaceable),
            ),
            (
                "a keyless piece while two id calls are open",
                vec![f(None, Some("a"), n, "{"), f(None, Some("b"), n, "{"), f(None, None, None, "}")],
                Err(Ambiguity::Unplaceable),
            ),
            (
                "a keyless piece with no call open and no name",
                vec![f(None, Some("a"), n, A), f(None, None, None, " ")],
                Err(Ambiguity::Unplaceable),
            ),
            (
                "a keyless piece while one id call is open",
                vec![f(None, Some("a"), n, "{\"code\":"), f(None, None, None, "\"42\"}")],
                Ok(vec![call("a", "codemode", A)]),
            ),
            // R3 and R4: a second value, whether or not it can be converted.
            (
                "two complete objects, the first beyond serde_json's number range",
                vec![f(None, Some("a"), n, "{\"x\":1e999999}"), f(None, Some("a"), n, B)],
                Ok(vec![call("a", "codemode", &format!("{{\"x\":1e999999}}{B}"))]),
            ),
            (
                "two complete objects, the first nested beyond serde_json's depth limit",
                vec![
                    f(Some(0), Some("a"), n, &format!("{}{}", "[".repeat(300), "]".repeat(300))),
                    f(Some(0), None, None, B),
                ],
                Ok(vec![call("a", "codemode", &format!("{}{}{B}", "[".repeat(300), "]".repeat(300)))]),
            ),
            // After the finish.
            (
                "a complete call after the finish_reason",
                vec![f(None, Some("a"), n, A), Fragment { after_finish: true, ..f(None, Some("c"), n, B) }],
                Err(Ambiguity::AfterFinish),
            ),
            (
                "an empty entry after the finish_reason",
                vec![f(None, Some("a"), n, A), Fragment { after_finish: true, ..f(Some(0), None, None, "") }],
                Err(Ambiguity::AfterFinish),
            ),
            // Names.
            ("an id that never gets a name", vec![f(None, Some("a"), None, A)], Err(Ambiguity::Nameless)),
            (
                "an unnamed call before a named one",
                vec![f(None, Some("a"), None, A), f(None, Some("c"), n, B)],
                Err(Ambiguity::Nameless),
            ),
            (
                "an index with arguments and no name",
                vec![f(Some(0), None, None, A)],
                Err(Ambiguity::Nameless),
            ),
            // Order.
            (
                "calls come out in the order of their earliest fragment",
                vec![
                    f(Some(1), Some("b"), n, B),
                    f(Some(0), Some("a"), n, "{\"code\":"),
                    f(Some(0), None, None, "\"42\"}"),
                ],
                Ok(vec![call("b", "codemode", B), call("a", "codemode", A)]),
            ),
        ];
        for (what, fragments, want) in cases {
            assert_eq!(shown(assemble(&fragments)), want, "{what}");
        }
    }

    /// A call's arguments are exactly one value, which the caller checks: a scalar first, then a whole call, stays
    /// one call whose text holds both, so that it fails there with the others of its turn.
    #[test]
    fn a_scalar_then_an_object_is_one_call_with_both_in_its_text() {
        let n = Some("codemode");
        for first in ["true ", "null", "123", "\"x\"", "-1.5e3", "false\n"] {
            for pieces in [vec![format!("{first}{A}")], vec![first.to_owned(), A.to_owned()]] {
                let mut fragments: Vec<Fragment> = pieces.iter().map(|p| f(None, Some("a"), n, p)).collect();
                fragments.push(f(None, Some("c"), n, C));
                let calls = assemble(&fragments).unwrap();
                assert_eq!(
                    calls.iter().map(|c| c.args.clone()).collect::<Vec<_>>(),
                    [format!("{first}{A}"), C.to_owned()],
                    "{first:?}"
                );
            }
        }
        // And in index mode.
        let fragments =
            [f(Some(0), Some("a"), n, "true "), f(Some(0), None, None, A), f(Some(1), Some("c"), n, C)];
        assert_eq!(assemble(&fragments).unwrap()[0].args, format!("true {A}"));
        // A scalar split across fragments is still one token.
        let fragments = [f(None, Some("a"), n, "tr"), f(None, Some("a"), None, "ue ")];
        assert_eq!(shown(assemble(&fragments)), Ok(vec![call("a", "codemode", "true ")]));
    }

    #[test]
    fn thousands_of_calls_cost_a_pass() {
        let count = 16_384usize;
        let mut fragments = Vec::new();
        for i in 0..count {
            fragments.push(f(Some(i as u64), Some(&format!("call_{i}")), Some("codemode"), "{\"code\":"));
        }
        for i in (0..count).rev() {
            fragments.push(f(Some(i as u64), None, None, "\"x\"}"));
        }
        let started = std::time::Instant::now();
        let calls = assemble(&fragments).unwrap();
        assert_eq!(calls.len(), count);
        assert!(calls.iter().enumerate().all(|(i, c)| c.id.as_deref() == Some(&format!("call_{i}"))));
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "{:?}", started.elapsed());
    }
}
