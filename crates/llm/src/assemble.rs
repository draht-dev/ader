//! Tool-call assembly for the Chat Completions stream.
//!
//! The stream is only recorded while it runs: every `tool_calls` entry becomes a [`Fragment`], verbatim
//! and in order. The calls are worked out once, when the stream has ended, by [`assemble`], a pure
//! function. Nothing runs before the stream ends, so nothing needs a call's identity earlier.
//!
//! # Rules
//!
//! 1. An explicit `id` or `index` binds a fragment to a call: every fragment with the same index, or
//!    the same id, is one call, and a fragment that has both ties the two together.
//! 2. A fragment with neither attaches to the most recent open call, and only when exactly one call is
//!    open. A call is open from its first name or argument text until its arguments are one whole JSON
//!    value. With no call open it starts a call of its own (an Ollama-style stream of complete calls);
//!    with several open it is ambiguous.
//! 3. One call has one identity: two ids for one index, two indexes for one id, or two names, are an
//!    ambiguity.
//! 4. Whether a call is complete is judged on its assembled arguments, whenever its name arrived. A
//!    call whose arguments are one JSON value followed by more text (two objects back to back, the
//!    same id or index used for two calls) is an ambiguity. Arguments that are not JSON at all are not:
//!    they reach the model as an invalid tool call it can retry.
//! 5. Any tool-call fragment after the `finish_reason` is an ambiguity.
//! 6. After that, a call known only by an id and a call known only by an index are one call when they
//!    can be: their names do not differ, and one of them has no arguments or the two together are one
//!    whole value (an index that arrived without the id, or an id that never got its index). When one
//!    could pair with several, or anything else cannot be placed uniquely, it is an ambiguity. Entries
//!    that carry nothing (no id, no name, no argument text) are no call.
//!
//! An ambiguity fails the whole turn: no tool runs. The caller still reads the rest of the stream, for
//! the usage that bills it.

use std::collections::{BTreeSet, HashMap};

use serde_json::Value;

/// One entry of a `tool_calls` array, as received.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Fragment {
    pub(crate) index: Option<u64>,
    pub(crate) id: Option<String>,
    pub(crate) name: Option<String>,
    /// The arguments text of this fragment (an object-valued `arguments` as its JSON text).
    pub(crate) args: String,
    /// It came after a `finish_reason`.
    pub(crate) after_finish: bool,
}

/// A call as the rules place it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AssembledCall {
    pub(crate) id: Option<String>,
    pub(crate) name: String,
    pub(crate) args: String,
}

/// Why the fragments cannot be assembled into calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ambiguity {
    /// Rule 5.
    AfterFinish,
    /// Rule 3: an id, an index or a name contradicts the call it belongs to.
    Conflict,
    /// Rule 4: more than one value in one call's arguments.
    SameIdOrIndex,
    /// Rules 2 and 6: the fragment or call fits more than one place.
    Unplaceable,
}

impl std::fmt::Display for Ambiguity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::AfterFinish => "the server sent a tool call after the finish_reason",
            Self::Conflict => "conflicting tool call identity: one call was given two ids, indexes or names",
            Self::SameIdOrIndex => "two tool calls of one turn have the same id or index",
            Self::Unplaceable => "ambiguous tool calls: a fragment fits more than one call",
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
    /// The text does not begin with an object or array: it never becomes a whole value.
    not_json: bool,
}

impl Scan {
    /// No value is under way: none has begun, or the last one is whole.
    pub(crate) fn idle(&self) -> bool {
        !self.started || self.done
    }

    pub(crate) fn feed(&mut self, text: &str) {
        for c in text.chars() {
            if self.done || self.not_json {
                continue;
            }
            if self.in_string {
                match c {
                    _ if self.escaped => self.escaped = false,
                    '\\' => self.escaped = true,
                    '"' => self.in_string = false,
                    _ => {}
                }
                continue;
            }
            match c {
                '{' | '[' => {
                    self.started = true;
                    self.depth += 1;
                }
                '}' | ']' if self.started => {
                    self.depth = self.depth.saturating_sub(1);
                    self.done = self.depth == 0;
                }
                '"' if self.started => self.in_string = true,
                c if c.is_whitespace() => {}
                _ if !self.started => self.not_json = true,
                _ => {}
            }
        }
    }

    fn of(text: &str) -> Self {
        let mut scan = Self::default();
        scan.feed(text);
        scan
    }
}

struct Group {
    index: Option<u64>,
    id: Option<String>,
    name: Option<String>,
    /// Positions of its fragments, in stream order.
    at: Vec<usize>,
    scan: Scan,
    blank: bool,
    keyless: bool,
    dead: bool,
}

impl Group {
    /// Has begun (a name or argument text) and is not yet a whole value.
    fn open(&self) -> bool {
        !self.dead && (self.name.is_some() || !self.blank) && !self.scan.done
    }
}

struct State<'a> {
    fragments: &'a [Fragment],
    groups: Vec<Group>,
    by_index: HashMap<u64, usize>,
    by_id: HashMap<String, usize>,
    open: BTreeSet<usize>,
}

impl<'a> State<'a> {
    fn args_of(&self, group: &Group) -> String {
        group.at.iter().map(|&i| self.fragments[i].args.as_str()).collect()
    }

    fn refresh(&mut self, g: usize) {
        if self.groups[g].open() {
            self.open.insert(g);
        } else {
            self.open.remove(&g);
        }
    }

    fn new_group(&mut self, index: Option<u64>, id: Option<&str>, keyless: bool) -> usize {
        let g = self.groups.len();
        self.groups.push(Group {
            index,
            id: id.map(str::to_owned),
            name: None,
            at: Vec::new(),
            scan: Scan::default(),
            blank: true,
            keyless,
            dead: false,
        });
        if let Some(i) = index {
            self.by_index.insert(i, g);
        }
        if let Some(id) = id {
            self.by_id.insert(id.to_owned(), g);
        }
        g
    }

    /// Joins the group `from` into `into`: the fragment that has both an id and an index showed that
    /// they are one call.
    fn join(&mut self, into: usize, from: usize) -> Result<(), Ambiguity> {
        let (a, b) = (&self.groups[into], &self.groups[from]);
        let names_differ = matches!((&a.name, &b.name), (Some(x), Some(y)) if x != y);
        if names_differ {
            return Err(Ambiguity::Conflict);
        }
        let b_at = std::mem::take(&mut self.groups[from].at);
        let name = self.groups[from].name.take();
        let id = self.groups[from].id.take();
        let index = self.groups[from].index.take();
        self.groups[from].dead = true;
        self.open.remove(&from);
        let a = &mut self.groups[into];
        a.at.extend(b_at);
        a.at.sort_unstable();
        a.name = a.name.take().or(name);
        a.id = a.id.take().or(id);
        a.index = a.index.or(index);
        let text: String = a.at.iter().map(|&i| self.fragments[i].args.as_str()).collect();
        let a = &mut self.groups[into];
        a.scan = Scan::of(&text);
        a.blank = text.trim().is_empty();
        if let Some(i) = a.index {
            self.by_index.insert(i, into);
        }
        if let Some(id) = a.id.clone() {
            self.by_id.insert(id, into);
        }
        Ok(())
    }

    /// The group a fragment with an explicit id or index belongs to (rule 1), made if need be.
    fn bind(&mut self, index: Option<u64>, id: Option<&str>) -> Result<usize, Ambiguity> {
        let by_index = index.and_then(|i| self.by_index.get(&i).copied());
        let by_id = id.and_then(|id| self.by_id.get(id).copied());
        let g = match (by_index, by_id) {
            (Some(a), Some(b)) if a == b => a,
            (Some(a), Some(b)) => {
                // Found by index and, as another group, by id: one call only if neither has the
                // other's key already.
                if self.groups[a].id.is_some() || self.groups[b].index.is_some() {
                    return Err(Ambiguity::Conflict);
                }
                self.join(a, b)?;
                a
            }
            (Some(a), None) => {
                match (&self.groups[a].id, id) {
                    (Some(_), Some(_)) => return Err(Ambiguity::Conflict),
                    (None, Some(id)) => {
                        self.groups[a].id = Some(id.to_owned());
                        self.by_id.insert(id.to_owned(), a);
                    }
                    _ => {}
                }
                a
            }
            (None, Some(b)) => {
                match (self.groups[b].index, index) {
                    (Some(_), Some(_)) => return Err(Ambiguity::Conflict),
                    (None, Some(i)) => {
                        self.groups[b].index = Some(i);
                        self.by_index.insert(i, b);
                    }
                    _ => {}
                }
                b
            }
            (None, None) => self.new_group(index, id, false),
        };
        Ok(g)
    }

    /// Rule 2.
    fn attach_keyless(&mut self) -> Result<usize, Ambiguity> {
        let mut open = self.open.iter().copied();
        match (open.next(), open.next()) {
            (Some(g), None) => Ok(g),
            (None, _) => Ok(self.new_group(None, None, true)),
            _ => Err(Ambiguity::Unplaceable),
        }
    }
}

/// Resolves the recorded fragments into calls, in the order their first fragment came. See the
/// module documentation for the rules.
pub(crate) fn assemble(fragments: &[Fragment]) -> Result<Vec<AssembledCall>, Ambiguity> {
    if fragments.iter().any(|f| f.after_finish) {
        return Err(Ambiguity::AfterFinish);
    }
    let mut st = State {
        fragments,
        groups: Vec::new(),
        by_index: HashMap::new(),
        by_id: HashMap::new(),
        open: BTreeSet::new(),
    };
    for (i, f) in fragments.iter().enumerate() {
        let g = if f.index.is_some() || f.id.is_some() {
            st.bind(f.index, f.id.as_deref())?
        } else {
            st.attach_keyless()?
        };
        let group = &mut st.groups[g];
        if let Some(name) = &f.name {
            match &group.name {
                Some(known) if known != name => return Err(Ambiguity::Conflict),
                Some(_) => {}
                None => group.name = Some(name.clone()),
            }
        }
        group.at.push(i);
        group.scan.feed(&f.args);
        group.blank &= f.args.trim().is_empty();
        st.refresh(g);
    }
    pair_late_keys(&mut st)?;
    let mut calls = Vec::new();
    for g in 0..st.groups.len() {
        let group = &st.groups[g];
        // Nothing in it: the empty continuation of a call that is complete already.
        if group.dead || (group.name.is_none() && group.id.is_none() && group.blank) {
            continue;
        }
        let args = st.args_of(group);
        if more_than_one_value(&args) {
            return Err(Ambiguity::SameIdOrIndex);
        }
        calls.push(AssembledCall {
            id: group.id.clone(),
            name: group.name.clone().unwrap_or_default(),
            args,
        });
    }
    Ok(calls)
}

/// The text is one JSON value and nothing else.
fn one_value(text: &str) -> bool {
    serde_json::from_str::<Value>(text).is_ok()
}

/// The text begins with a JSON value and goes on with more than whitespace after it.
fn more_than_one_value(text: &str) -> bool {
    let mut values = serde_json::Deserializer::from_str(text).into_iter::<Value>();
    matches!(values.next(), Some(Ok(_))) && !text[values.byte_offset()..].trim().is_empty()
}

/// Rule 6: a call known only by an id and one known only by an index.
fn pair_late_keys(st: &mut State<'_>) -> Result<(), Ambiguity> {
    let live = |g: &Group| !g.dead && !g.keyless && !(g.name.is_none() && g.id.is_none() && g.blank);
    let by_id: Vec<usize> = (0..st.groups.len())
        .filter(|&g| live(&st.groups[g]) && st.groups[g].id.is_some() && st.groups[g].index.is_none())
        .collect();
    let by_index: Vec<usize> = (0..st.groups.len())
        .filter(|&g| live(&st.groups[g]) && st.groups[g].index.is_some() && st.groups[g].id.is_none())
        .collect();
    if by_id.is_empty() || by_index.is_empty() {
        return Ok(());
    }
    let fits = |st: &State<'_>, a: usize, b: usize| {
        let (x, y) = (&st.groups[a], &st.groups[b]);
        let names = !matches!((&x.name, &y.name), (Some(p), Some(q)) if p != q);
        let together = || {
            let mut at: Vec<usize> = x.at.iter().chain(&y.at).copied().collect();
            at.sort_unstable();
            let text: String = at.iter().map(|&i| st.fragments[i].args.as_str()).collect();
            one_value(&text)
        };
        names && (x.blank || y.blank || together())
    };
    let mut pairs = Vec::new();
    for &a in &by_id {
        let partners: Vec<usize> = by_index.iter().copied().filter(|&b| fits(st, a, b)).collect();
        match partners.as_slice() {
            [] => {}
            [b] => pairs.push((a, *b)),
            _ => return Err(Ambiguity::Unplaceable),
        }
    }
    for &b in &by_index {
        if pairs.iter().filter(|(_, x)| *x == b).count() > 1 {
            return Err(Ambiguity::Unplaceable);
        }
    }
    for (a, b) in pairs {
        st.join(a, b)?;
    }
    Ok(())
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
            after_finish: false,
        }
    }

    const A: &str = "{\"code\":\"42\"}";
    const B: &str = "{\"code\":\"43\"}";

    fn shown(
        calls: Result<Vec<AssembledCall>, Ambiguity>,
    ) -> Result<Vec<(String, String, String)>, Ambiguity> {
        calls.map(|v| v.into_iter().map(|c| (c.id.unwrap_or_default(), c.name, c.args)).collect())
    }

    type Expected = Result<Vec<(String, String, String)>, Ambiguity>;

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
                "role-only entries carry nothing",
                vec![f(None, None, None, ""), f(Some(0), None, None, "")],
                Ok(vec![]),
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
                "trailing empty and blank fragments of a complete call",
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
                "arguments that are not JSON stay one call for the model to answer",
                vec![f(None, Some("a"), n, "not json")],
                Ok(vec![call("a", "codemode", "not json")]),
            ),
            // 2bac7f3 and d1c4101: identity.
            (
                "two complete calls, one id",
                vec![f(None, Some("a"), n, A), f(None, Some("a"), n, B), f(Some(1), Some("c"), n, A)],
                Err(Ambiguity::SameIdOrIndex),
            ),
            (
                "two complete calls, one id and one index",
                vec![f(Some(0), Some("a"), n, A), f(Some(0), Some("a"), n, B), f(Some(1), Some("c"), n, A)],
                Err(Ambiguity::SameIdOrIndex),
            ),
            (
                "the index arrives only with the second complete call",
                vec![f(None, Some("a"), n, A), f(Some(0), Some("a"), n, B), f(Some(1), Some("c"), n, A)],
                Err(Ambiguity::SameIdOrIndex),
            ),
            (
                "a second complete payload for an index",
                vec![f(Some(0), Some("a"), n, A), f(Some(0), None, None, B)],
                Err(Ambiguity::SameIdOrIndex),
            ),
            (
                "two objects back to back in one call",
                vec![f(None, Some("a"), n, &format!("{A}{B}"))],
                Err(Ambiguity::SameIdOrIndex),
            ),
            (
                "an id and an index that is not its own",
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
            (
                "an id, then an index without the id",
                vec![f(None, Some("a"), n, ""), f(Some(0), None, None, A)],
                Ok(vec![call("a", "codemode", A)]),
            ),
            (
                "an id, then an index without the id and with the name repeated",
                vec![f(None, Some("a"), n, ""), f(Some(0), None, n, A)],
                Ok(vec![call("a", "codemode", A)]),
            ),
            (
                "an id, then an index with another name",
                vec![f(None, Some("a"), n, ""), f(Some(0), None, Some("other"), "{}")],
                Ok(vec![call("a", "codemode", ""), call("", "other", "{}")]),
            ),
            (
                "a complete call, then the argument prefix of an indexed one that gets its id later",
                vec![
                    f(None, Some("a"), n, A),
                    f(Some(1), None, None, "{\"code\":"),
                    f(Some(1), Some("b"), n, "\"43\"}"),
                ],
                Ok(vec![call("a", "codemode", A), call("b", "codemode", B)]),
            ),
            (
                "an unfinished call, a named prefix of an indexed one, explicit ids completing both",
                vec![
                    f(None, Some("a"), n, "{\"code\":"),
                    f(Some(1), None, n, "{\"code\":"),
                    f(None, Some("a"), None, "\"42\"}"),
                    f(Some(1), Some("b"), None, "\"43\"}"),
                ],
                Ok(vec![call("a", "codemode", A), call("b", "codemode", B)]),
            ),
            (
                "a complete call and an empty indexed continuation",
                vec![f(None, Some("a"), n, A), f(Some(0), None, None, "")],
                Ok(vec![call("a", "codemode", A)]),
            ),
            (
                "a complete call and an empty continuation with the id repeated",
                vec![f(None, Some("a"), n, A), f(Some(0), Some("a"), None, "")],
                Ok(vec![call("a", "codemode", A)]),
            ),
            (
                "an id-only call and an index-only call, both complete, stay two",
                vec![f(None, Some("a"), n, A), f(Some(1), None, n, B)],
                Ok(vec![call("a", "codemode", A), call("", "codemode", B)]),
            ),
            (
                "one index-only call that two id-only calls could take",
                vec![f(None, Some("a"), n, ""), f(None, Some("b"), n, ""), f(Some(0), None, None, A)],
                Err(Ambiguity::Unplaceable),
            ),
            (
                "an argument piece with no key while two calls are open",
                vec![f(None, Some("a"), n, "{"), f(None, Some("b"), n, "{"), f(None, None, None, "}")],
                Err(Ambiguity::Unplaceable),
            ),
            (
                "an argument piece with no key while one call is open",
                vec![f(None, Some("a"), n, "{\"code\":"), f(None, None, None, "\"42\"}")],
                Ok(vec![call("a", "codemode", A)]),
            ),
            // 5: after the finish.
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
        ];
        for (what, fragments, want) in cases {
            assert_eq!(shown(assemble(&fragments)), want, "{what}");
        }
    }

    #[test]
    fn many_calls_pair_and_stay_in_order() {
        for count in [256usize, 16_384] {
            let mut fragments = Vec::new();
            for i in 0..count {
                let id = format!("call_{i}");
                fragments.push(f(Some(i as u64), Some(&id), Some("codemode"), "{\"code\":"));
            }
            for i in (0..count).rev() {
                fragments.push(f(Some(i as u64), None, None, "\"x\"}"));
            }
            let calls = assemble(&fragments).unwrap();
            assert_eq!(calls.len(), count);
            assert!(calls.iter().enumerate().all(|(i, c)| c.id.as_deref() == Some(&format!("call_{i}"))));
            assert!(calls.iter().all(|c| c.args == "{\"code\":\"x\"}"));
        }
    }
}
