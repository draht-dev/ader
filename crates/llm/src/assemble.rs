//! Tool-call assembly for the Chat Completions stream.
//!
//! The stream is only recorded while it runs: every `tool_calls` entry becomes a [`Fragment`], verbatim
//! and in order. The calls are worked out once, when the stream has ended, by [`assemble`], a pure
//! function. Nothing runs before the stream ends, so nothing needs a call's identity earlier.
//!
//! # Rules
//!
//! 1. An explicit `id` or `index` binds a fragment to a call: every fragment with the same index, or
//!    the same id, is one call, and a fragment that has both ties the two together. All explicit
//!    bindings are resolved over the whole recorded stream before any fragment without a key is placed.
//! 2. A fragment with neither attaches to the most recent open call, and only when exactly one call is
//!    open. A call is open from its first name or argument text until its arguments are one whole JSON
//!    value. With no call open it starts a call of its own (an Ollama-style stream of complete calls);
//!    with several open it is ambiguous. A fragment that carries nothing (no name, no argument text) is
//!    no call and is placed nowhere.
//! 3. One call has one identity: two ids for one index, two indexes for one id, or two names, are an
//!    ambiguity.
//! 4. Whether a call is complete is judged on its assembled arguments, whenever its name arrived. A
//!    call whose arguments are one JSON object or array followed by more text (two objects back to
//!    back, the same id or index used for two calls) is an ambiguity. Where a value ends is decided by
//!    a small tokenizer (bracket depth, strings, escapes), not by converting it, so a value that
//!    `serde_json` cannot hold (a huge number, deep nesting) still ends where it ends. Arguments that
//!    are not JSON at all are not an ambiguity: they reach the model as an invalid tool call it can
//!    retry.
//! 5. Any tool-call fragment after the `finish_reason` is an ambiguity.
//! 6. After that, a call known only by an id and a call known only by an index are one call when they
//!    can be: their names do not differ, and one of them has no arguments or the two together are one
//!    whole value (an index that arrived without the id, or an id that never got its index). When one
//!    could pair with several, or anything else cannot be placed uniquely, it is an ambiguity. Entries
//!    that carry nothing (no id, no name, no argument text) are no call. Two calls that are each one
//!    whole value are never paired, so the work is a pass over the calls, not a product.
//! 7. Calls come out in the order of their earliest fragment. A call that never got a name is an
//!    ambiguity: nothing may run in a turn that has one.
//!
//! An ambiguity fails the whole turn: no tool runs. The caller still reads the rest of the stream, for
//! the usage that bills it.

use std::collections::{BTreeSet, HashMap};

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
    /// A call has an id or arguments but never a name.
    Nameless,
}

impl std::fmt::Display for Ambiguity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::AfterFinish => "the server sent a tool call after the finish_reason",
            Self::Conflict => "conflicting tool call identity: one call was given two ids, indexes or names",
            Self::SameIdOrIndex => "two tool calls of one turn have the same id or index",
            Self::Unplaceable => "ambiguous tool calls: a fragment fits more than one call",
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
    /// The text does not begin with an object or array: it never becomes a whole value.
    not_json: bool,
    /// Something other than whitespace came after the value was whole: a second value.
    trailing: bool,
}

impl Scan {
    /// No value is under way: none has begun, or the last one is whole.
    pub(crate) fn idle(&self) -> bool {
        !self.started || self.done
    }

    pub(crate) fn feed(&mut self, text: &str) {
        for c in text.chars() {
            if self.done {
                self.trailing |= !c.is_whitespace();
                continue;
            }
            if self.not_json {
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

    pub(crate) fn of(text: &str) -> Self {
        let mut scan = Self::default();
        scan.feed(text);
        scan
    }
}

/// A call as it is worked out: the fragments that belong to it, fed in stream order.
struct Group {
    index: Option<u64>,
    id: Option<String>,
    name: Option<String>,
    args: String,
    scan: Scan,
    blank: bool,
    /// Position of its first fragment: the order the calls come out in.
    first: usize,
}

impl Group {
    fn new(index: Option<u64>, id: Option<String>, first: usize) -> Self {
        Self { index, id, name: None, args: String::new(), scan: Scan::default(), blank: true, first }
    }

    /// Has begun (a name or argument text) and is not yet a whole value.
    fn open(&self) -> bool {
        (self.name.is_some() || !self.blank) && !self.scan.done
    }

    /// Nothing in it: the empty continuation of a call that is complete already.
    fn empty(&self) -> bool {
        self.name.is_none() && self.id.is_none() && self.blank
    }

    fn add(&mut self, f: &Fragment) -> Result<(), Ambiguity> {
        if let Some(name) = &f.name {
            match &self.name {
                Some(known) if known != name => return Err(Ambiguity::Conflict),
                Some(_) => {}
                None => self.name = Some(name.clone()),
            }
        }
        self.args.push_str(&f.args);
        self.scan.feed(&f.args);
        self.blank &= f.args.trim().is_empty();
        Ok(())
    }
}

fn find(parent: &mut [usize], mut x: usize) -> usize {
    while parent[x] != x {
        parent[x] = parent[parent[x]];
        x = parent[x];
    }
    x
}

/// Rule 1, over the whole stream: the fragments with an explicit key, grouped by the keys they share,
/// in the order of their first fragment. Returns the group of every such fragment (`None` for a
/// fragment with neither key).
fn bind_explicit(fragments: &[Fragment]) -> Result<(Vec<Group>, Vec<Option<usize>>), Ambiguity> {
    let mut parent: Vec<usize> = (0..fragments.len()).collect();
    let mut first_of_index: HashMap<u64, usize> = HashMap::new();
    let mut first_of_id: HashMap<&str, usize> = HashMap::new();
    // What each root has: one index and one id at most (rule 3).
    let mut keys: Vec<(Option<u64>, Option<&str>)> =
        fragments.iter().map(|f| (f.index, f.id.as_deref())).collect();
    for (i, f) in fragments.iter().enumerate() {
        let others = [
            f.index.and_then(|k| first_of_index.insert(k, i)),
            f.id.as_deref().and_then(|k| first_of_id.insert(k, i)),
        ];
        // `insert` keeps the latest; the earlier holder is the one to join.
        for other in others.into_iter().flatten() {
            let (a, b) = (find(&mut parent, i), find(&mut parent, other));
            if a == b {
                continue;
            }
            let (ka, kb) = (keys[a], keys[b]);
            if matches!((ka.0, kb.0), (Some(x), Some(y)) if x != y)
                || matches!((ka.1, kb.1), (Some(x), Some(y)) if x != y)
            {
                return Err(Ambiguity::Conflict);
            }
            parent[b] = a;
            keys[a] = (ka.0.or(kb.0), ka.1.or(kb.1));
        }
    }
    let mut group_of_root: HashMap<usize, usize> = HashMap::new();
    let mut groups: Vec<Group> = Vec::new();
    let mut of = vec![None; fragments.len()];
    for (i, f) in fragments.iter().enumerate() {
        if f.index.is_none() && f.id.is_none() {
            continue;
        }
        let root = find(&mut parent, i);
        let g = *group_of_root.entry(root).or_insert_with(|| {
            groups.push(Group::new(keys[root].0, keys[root].1.map(str::to_owned), i));
            groups.len() - 1
        });
        groups[g].add(f)?;
        of[i] = Some(g);
    }
    Ok((groups, of))
}

/// Rule 6: which id-only group and index-only group are one call. Returns for every group the group
/// it is merged into (itself when it is not).
fn pair_late_keys(groups: &[Group]) -> Result<Vec<usize>, Ambiguity> {
    let mut target: Vec<usize> = (0..groups.len()).collect();
    let live = |g: &Group| !g.empty();
    let by_id: Vec<usize> =
        (0..groups.len()).filter(|&g| live(&groups[g]) && groups[g].index.is_none()).collect();
    let by_index: Vec<usize> =
        (0..groups.len()).filter(|&g| live(&groups[g]) && groups[g].id.is_none()).collect();
    if by_id.is_empty() || by_index.is_empty() {
        return Ok(target);
    }
    // A call whose text is one whole value can only pair with one that has no text, so two such
    // calls are never compared: a turn of thousands of complete calls costs a pass, not a product.
    let settled = |g: &Group| !g.blank && g.scan.done;
    let unsettled_ids: Vec<usize> = by_id.iter().copied().filter(|&g| !settled(&groups[g])).collect();
    let unsettled_indexes: Vec<usize> = by_index.iter().copied().filter(|&g| !settled(&groups[g])).collect();
    let work =
        unsettled_ids.len() * by_index.len() + (by_id.len() - unsettled_ids.len()) * unsettled_indexes.len();
    if work > MAX_PAIR_CHECKS {
        return Err(Ambiguity::Unplaceable);
    }
    // Text in stream order is not kept per group; a pair is judged on the two texts in the order of
    // their first fragments, which is how a prefix and its remainder arrive.
    let fits = |a: &Group, b: &Group| -> bool {
        let names = !matches!((&a.name, &b.name), (Some(p), Some(q)) if p != q);
        names
            && (a.blank || b.blank || {
                let (x, y) = if a.first <= b.first { (a, b) } else { (b, a) };
                let scan = Scan::of(&format!("{}{}", x.args, y.args));
                scan.done && !scan.trailing
            })
    };
    let mut partner_of_index: HashMap<usize, usize> = HashMap::new();
    let mut pairs = Vec::new();
    for &a in &by_id {
        let candidates: &[usize] = if settled(&groups[a]) { &unsettled_indexes } else { &by_index };
        let mut found = candidates.iter().copied().filter(|&b| fits(&groups[a], &groups[b]));
        match (found.next(), found.next()) {
            (None, _) => {}
            (Some(b), None) => {
                if partner_of_index.insert(b, a).is_some() {
                    return Err(Ambiguity::Unplaceable);
                }
                pairs.push((a, b));
            }
            _ => return Err(Ambiguity::Unplaceable),
        }
    }
    for (a, b) in pairs {
        target[b] = a;
    }
    Ok(target)
}

/// The most pairs of an id-only and an index-only call that are compared.
const MAX_PAIR_CHECKS: usize = 1 << 22;

/// Resolves the recorded fragments into calls, in the order their first fragment came. See the
/// module documentation for the rules.
pub(crate) fn assemble(fragments: &[Fragment]) -> Result<Vec<AssembledCall>, Ambiguity> {
    if fragments.iter().any(|f| f.after_finish) {
        return Err(Ambiguity::AfterFinish);
    }
    let (explicit, of) = bind_explicit(fragments)?;
    let target = pair_late_keys(&explicit)?;
    // The groups again, now with the pairs joined, and fed in stream order together with the
    // fragments that have no key.
    let mut keys: Vec<(Option<u64>, Option<String>)> = vec![(None, None); explicit.len()];
    for (e, group) in explicit.iter().enumerate() {
        let k = &mut keys[target[e]];
        k.0 = k.0.or(group.index);
        k.1 = k.1.take().or_else(|| group.id.clone());
    }
    let mut groups: Vec<Group> = Vec::new();
    let mut slot: Vec<Option<usize>> = vec![None; explicit.len()];
    let mut open: BTreeSet<usize> = BTreeSet::new();
    for (i, f) in fragments.iter().enumerate() {
        let g = match of[i] {
            Some(e) => {
                let t = target[e];
                *slot[t].get_or_insert_with(|| {
                    groups.push(Group::new(keys[t].0, keys[t].1.clone(), i));
                    groups.len() - 1
                })
            }
            None if f.name.is_none() && f.args.trim().is_empty() => continue,
            None => {
                let mut now = open.iter().copied();
                match (now.next(), now.next()) {
                    (Some(g), None) => g,
                    (None, _) => {
                        groups.push(Group::new(None, None, i));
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
        if group.empty() {
            continue;
        }
        if group.scan.trailing {
            return Err(Ambiguity::SameIdOrIndex);
        }
        let Some(name) = group.name else {
            return Err(Ambiguity::Nameless);
        };
        calls.push(AssembledCall { id: group.id, name, args: group.args });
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
            // Round 10: order, explicit keys anywhere in the stream, names, tokenizer.
            (
                "id-only prefix, a complete call, the index-only remainder, then the explicit binding",
                vec![
                    f(None, Some("a"), n, "{\"code\":"),
                    f(None, Some("b"), n, B),
                    f(Some(0), None, None, "\"42\"}"),
                    f(Some(0), Some("a"), None, ""),
                ],
                Ok(vec![call("a", "codemode", A), call("b", "codemode", B)]),
            ),
            (
                "index-only prefix, a complete call, the id-only remainder",
                vec![
                    f(Some(0), None, n, "{\"code\":"),
                    f(None, Some("b"), n, B),
                    f(None, Some("a"), None, "\"42\"}"),
                ],
                Ok(vec![call("a", "codemode", A), call("b", "codemode", B)]),
            ),
            (
                "two complete calls, an empty index, then the first id bound to that index",
                vec![
                    f(None, Some("a"), n, A),
                    f(None, Some("b"), n, B),
                    f(Some(0), None, None, ""),
                    f(Some(0), Some("a"), None, ""),
                ],
                Ok(vec![call("a", "codemode", A), call("b", "codemode", B)]),
            ),
            (
                "an empty entry between two open indexed calls",
                vec![
                    f(Some(0), Some("a"), n, "{\"code\":"),
                    f(Some(1), Some("b"), n, "{\"code\":"),
                    f(None, None, None, ""),
                    f(Some(0), None, None, "\"42\"}"),
                    f(Some(1), None, None, "\"43\"}"),
                ],
                Ok(vec![call("a", "codemode", A), call("b", "codemode", B)]),
            ),
            (
                "id-only prefix, index-only continuation, a keyless remainder, the explicit binding last",
                vec![
                    f(None, Some("a"), n, "{\"code\":"),
                    f(Some(0), None, None, "\"4"),
                    f(None, None, None, "2\"}"),
                    f(Some(0), Some("a"), None, ""),
                ],
                Ok(vec![call("a", "codemode", A)]),
            ),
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
            (
                "two complete objects, the first beyond serde_json's number range",
                vec![f(None, Some("a"), n, "{\"x\":1e999999}"), f(None, Some("a"), n, B)],
                Err(Ambiguity::SameIdOrIndex),
            ),
            (
                "two complete objects, the first nested beyond serde_json's depth limit",
                vec![
                    f(Some(0), Some("a"), n, &format!("{}{}", "[".repeat(300), "]".repeat(300))),
                    f(Some(0), None, None, B),
                ],
                Err(Ambiguity::SameIdOrIndex),
            ),
            (
                "braces and escapes inside a string do not end the value",
                vec![f(None, Some("a"), n, "{\"code\":\"}\\\"{\"}")],
                Ok(vec![call("a", "codemode", "{\"code\":\"}\\\"{\"}")]),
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
    fn thousands_of_mixed_complete_calls_cost_a_pass_not_a_product() {
        let count = 16_384usize;
        let mut fragments = Vec::new();
        for i in 0..count {
            if i % 2 == 0 {
                fragments.push(f(None, Some(&format!("call_{i}")), Some("codemode"), A));
            } else {
                fragments.push(f(Some(i as u64), None, Some("codemode"), A));
            }
        }
        let started = std::time::Instant::now();
        let calls = assemble(&fragments).unwrap();
        assert_eq!(calls.len(), count);
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "{:?}", started.elapsed());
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
