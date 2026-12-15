//! Tool search: Okapi BM25 over a tool's name, its description and parameters, and its
//! namespace's text. Follows draht/packages/codemode/src/ranking.ts.
//!
//! Word segmentation is UAX #29 (`unicode-segmentation`), not ICU's dictionary segmenter, so
//! Chinese, Japanese and Thai text is split into single characters instead of words. Queries
//! are split the same way, so such text still matches itself.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use serde_json::Value;
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

use crate::schema::resolve;

const K1: f64 = 1.2;
const B: f64 = 0.75;
/// A query term in the name counts this many times its IDF; the text part of a term is at most
/// `K1 + 1` times its IDF, so a name match beats any number of mentions in the text.
const NAME_WEIGHT: f64 = 3.0;
/// Every tool of a namespace shares its text, so it helps find the namespace but not the tool.
const NAMESPACE_WEIGHT: f64 = 0.5;

const STOP_WORDS: [&str; 21] = [
    "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "in", "is", "it", "of", "on", "or",
    "that", "the", "this", "to", "with",
];

/// A tool as the ranker sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchDocument {
    /// Segments separated by `__`, e.g. `mcp__github__list_issues`.
    pub name: String,
    /// Description and parameter names and descriptions, not the name.
    pub text: String,
    /// Name, description and instructions of the tool's namespace. Leave it out when every
    /// document shares one namespace: its words would match every document. Documents of one
    /// namespace share one `Arc`, and its words are indexed once.
    pub namespace_text: Option<Arc<str>>,
}

struct Indexed {
    name_terms: BTreeSet<String>,
    local_terms: Vec<String>,
    text_counts: BTreeMap<String, u32>,
    text_length: u32,
    namespace_terms: Rc<BTreeSet<String>>,
}

/// The names of the best matches, best first; ties keep document order.
/// - A tool matching more of the query's terms, in any field, ranks above one matching fewer.
/// - A query term in the name scores more than any number of mentions in the text.
/// - A tool whose whole local name (after the last `__`) is in the query gets a bonus worth one
///   more match of every query term.
/// - A query that is exactly a tool's name, or its name after a `__`, ranks that tool first.
pub fn rank_documents(query: &str, documents: &[SearchDocument], limit: usize) -> Vec<String> {
    let ranked = rank_indices(query, documents, limit, &|| false).unwrap_or_default();
    ranked.into_iter().map(|i| documents[i].name.clone()).collect()
}

/// Terms of a query that count; the rest are ignored, so a huge query costs no more than a long one.
pub(crate) const MAX_QUERY_TERMS: usize = 32;

/// The caller's deadline passed or the task was cancelled while ranking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stopped;

/// First occurrences of `terms`, in order.
fn unique(terms: Vec<String>, cap: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    terms.into_iter().filter(|t| seen.insert(t.clone())).take(cap).collect()
}

pub(crate) fn rank_indices(
    query: &str,
    documents: &[SearchDocument],
    limit: usize,
    stop: &dyn Fn() -> bool,
) -> Result<Vec<usize>, Stopped> {
    let query_terms = unique(tokenize(query), MAX_QUERY_TERMS);
    if query_terms.is_empty() || documents.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let mut indexed: Vec<Indexed> = Vec::with_capacity(documents.len());
    let mut namespaces: HashMap<*const u8, Rc<BTreeSet<String>>> = HashMap::new();
    for document in documents {
        if stop() {
            return Err(Stopped);
        }
        indexed.push(index(document, &mut namespaces));
    }
    let average = {
        let total: f64 = indexed.iter().map(|d| f64::from(d.text_length)).sum();
        let average = total / indexed.len() as f64;
        if average == 0.0 {
            1.0
        } else {
            average
        }
    };
    let n = indexed.len() as f64;
    let idf: Vec<f64> = query_terms
        .iter()
        .map(|term| {
            let frequency = indexed
                .iter()
                .filter(|d| {
                    d.name_terms.contains(term)
                        || d.text_counts.contains_key(term)
                        || d.namespace_terms.contains(term)
                })
                .count() as f64;
            (1.0 + (n - frequency + 0.5) / (frequency + 0.5)).ln()
        })
        .collect();
    let full_name_bonus: f64 = idf.iter().sum();
    let exact_query = normalize_name(&query.replace(['.', '/'], "__"));

    struct Hit {
        index: usize,
        score: f64,
        covered: usize,
        exact: bool,
    }
    let mut hits = Vec::new();
    for (index, doc) in indexed.iter().enumerate() {
        if stop() {
            return Err(Stopped);
        }
        let norm = K1 * (1.0 - B + B * f64::from(doc.text_length) / average);
        let mut score = 0.0;
        let mut covered = 0;
        for (term, idf) in query_terms.iter().zip(&idf) {
            let count = f64::from(doc.text_counts.get(term).copied().unwrap_or(0));
            let weight = if doc.name_terms.contains(term) { NAME_WEIGHT } else { 0.0 }
                + if doc.namespace_terms.contains(term) { NAMESPACE_WEIGHT } else { 0.0 }
                + count * (K1 + 1.0) / (count + norm);
            if weight > 0.0 {
                covered += 1;
            }
            score += idf * weight;
        }
        if score == 0.0 {
            continue;
        }
        if !doc.local_terms.is_empty() && doc.local_terms.iter().all(|t| query_terms.contains(t)) {
            score += full_name_bonus;
        }
        let exact = is_exact_name_query(&exact_query, &documents[index].name);
        hits.push(Hit { index, score, covered, exact });
    }
    hits.sort_by(|a, b| {
        b.exact
            .cmp(&a.exact)
            .then(b.covered.cmp(&a.covered))
            .then(b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal))
    });
    Ok(hits.into_iter().take(limit).map(|h| h.index).collect())
}

fn index(document: &SearchDocument, namespaces: &mut HashMap<*const u8, Rc<BTreeSet<String>>>) -> Indexed {
    let mut text_counts = BTreeMap::new();
    for term in tokenize(&document.text) {
        *text_counts.entry(term).or_insert(0u32) += 1;
    }
    let local = document.name.rsplit("__").next().unwrap_or_default();
    let local_terms = unique(tokenize(local), usize::MAX);
    Indexed {
        name_terms: tokenize(&document.name).into_iter().collect(),
        local_terms,
        text_length: text_counts.values().sum(),
        text_counts,
        namespace_terms: match &document.namespace_text {
            Some(text) => Rc::clone(
                namespaces
                    .entry(text.as_ptr())
                    .or_insert_with(|| Rc::new(tokenize(text).into_iter().collect())),
            ),
            None => Rc::default(),
        },
    }
}

/// Words of `text`: identifier boundaries and Unicode words, without stop words, plural
/// endings folded for ASCII words.
pub fn tokenize(text: &str) -> Vec<String> {
    let normalized: String = text.nfc().collect();
    let lower = split_identifiers(&normalized).to_lowercase();
    // ASCII punctuation, including `_`, separates words; UAX #29 would join `a_b`.
    let spaced: String =
        lower.chars().map(|c| if c.is_ascii() && !c.is_ascii_alphanumeric() { ' ' } else { c }).collect();
    spaced
        .unicode_words()
        .filter(|w| !STOP_WORDS.contains(w))
        .map(|w| {
            if w.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) {
                stem(w)
            } else {
                w.to_owned()
            }
        })
        .collect()
}

/// `fooBar` as `foo Bar`, `HTTPServer` as `HTTP Server`.
fn split_identifiers(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 8);
    for (i, &c) in chars.iter().enumerate() {
        if i > 0 && c.is_ascii_uppercase() {
            let prev = chars[i - 1];
            let next_lower = chars.get(i + 1).is_some_and(char::is_ascii_lowercase);
            if prev.is_ascii_lowercase() || prev.is_ascii_digit() || (prev.is_ascii_uppercase() && next_lower)
            {
                out.push(' ');
            }
        }
        out.push(c);
    }
    out
}

/// Naive singular form, so `issues` matches `issue` and `searches` matches `search`.
fn stem(term: &str) -> String {
    let n = term.len();
    if n > 4 && term.ends_with("ies") {
        return format!("{}y", &term[..n - 3]);
    }
    if n > 4 && ["ches", "shes", "sses", "xes", "zes"].iter().any(|s| term.ends_with(s)) {
        return term[..n - 2].to_owned();
    }
    if n > 3 && term.ends_with('s') && !term.ends_with("ss") {
        return term[..n - 1].to_owned();
    }
    term.to_owned()
}

/// Lowercase with characters invalid in script identifiers as `_`, so `dev-radius` matches `dev_radius`.
fn normalize_name(name: &str) -> String {
    name.trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '$' { c } else { '_' })
        .collect()
}

/// Whether the whole query is the tool's name or its name after a `__` separator.
fn is_exact_name_query(query: &str, name: &str) -> bool {
    let normalized = normalize_name(name);
    normalized == query || normalized.ends_with(&format!("__{query}"))
}

/// Limits on reading one schema for search: nodes visited, references followed and bytes of text
/// kept. Past them the rest of the schema is not read.
pub(crate) const MAX_TEXT_NODES: usize = 5_000;
const MAX_TEXT_REFS: usize = 32;
/// The stop signal is polled each time this many nodes were visited.
pub(crate) const POLL_EVERY: usize = 64;
pub(crate) const MAX_TEXT_BYTES: usize = 32 * 1024;

/// Search text of a tool: its description and its parameters' names and descriptions, following
/// local `$ref`s. Parameters are visited by name, so the text does not depend on key order.
/// The walk uses an explicit stack, so a schema cannot overflow the call stack however its
/// references chain, and it is cut at fixed node, reference and size limits.
pub fn tool_search_text(description: &str, input_schema: &Value) -> String {
    tool_search_text_until(description, input_schema, &|| false).unwrap_or_default()
}

/// [`tool_search_text`] that gives up once `stop` returns true. The stop signal is polled every few
/// nodes and before a node's properties are collected; collecting charges the same node
/// budget as visiting, so a node with a huge `properties`, `anyOf` or `allOf` is read only as far
/// as the budget goes, before anything is sorted.
pub(crate) fn tool_search_text_until(
    description: &str,
    input_schema: &Value,
    stop: &dyn Fn() -> bool,
) -> Result<String, Stopped> {
    enum Work<'a> {
        Schema(&'a Value),
        Word(&'a str),
    }
    let mut parts: Vec<&str> = vec![description];
    let mut bytes = description.len();
    let mut seen = BTreeSet::from([address(input_schema)]);
    let (mut nodes, mut refs) = (0, 0);
    // Schemas queued so far. Every one is visited later, so this bounds what is collected.
    let mut queued = 1usize;
    let mut stack = vec![Work::Schema(input_schema)];
    while let Some(work) = stack.pop() {
        let schema = match work {
            Work::Word(word) => {
                bytes += word.len() + 1;
                if bytes <= MAX_TEXT_BYTES {
                    parts.push(word);
                }
                continue;
            }
            Work::Schema(schema) => schema,
        };
        nodes += 1;
        if nodes > MAX_TEXT_NODES || bytes > MAX_TEXT_BYTES {
            break;
        }
        if nodes % POLL_EVERY == 1 && stop() {
            return Err(Stopped);
        }
        let Some(object) = schema.as_object() else { continue };
        let mut order: Vec<Work> = Vec::new();
        if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
            if let Some(target) = resolve(input_schema, reference) {
                if target.is_object() && refs < MAX_TEXT_REFS && seen.insert(address(target)) {
                    refs += 1;
                    queued += 1;
                    order.push(Work::Schema(target));
                }
            }
        }
        if let Some(text) = object.get("description").and_then(Value::as_str) {
            order.push(Work::Word(text));
        }
        if let Some(properties) = object.get("properties").and_then(Value::as_object) {
            // Only as many as the node budget can still visit are collected, before the sort.
            let room = MAX_TEXT_NODES.saturating_sub(queued);
            let mut sorted: Vec<_> = properties.iter().take(room).collect();
            queued += sorted.len();
            if sorted.len() > POLL_EVERY && stop() {
                return Err(Stopped);
            }
            sorted.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
            for (name, property) in sorted {
                order.push(Work::Word(name));
                order.push(Work::Schema(property));
            }
        }
        if let Some(items) = object.get("items") {
            queued += 1;
            order.push(Work::Schema(items));
        }
        for key in ["anyOf", "oneOf", "allOf"] {
            let room = MAX_TEXT_NODES.saturating_sub(queued);
            for variant in object.get(key).and_then(Value::as_array).into_iter().flatten().take(room) {
                queued += 1;
                order.push(Work::Schema(variant));
            }
        }
        stack.extend(order.into_iter().rev());
    }
    parts.retain(|p| !p.trim().is_empty());
    let mut text = parts.join(" ");
    if text.len() > MAX_TEXT_BYTES {
        let mut end = MAX_TEXT_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    Ok(text)
}

fn address(value: &Value) -> usize {
    std::ptr::from_ref(value) as usize
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use serde_json::json;

    use super::*;

    fn many_properties(count: usize) -> Value {
        let properties: serde_json::Map<String, Value> =
            (0..count).map(|i| (format!("p{i:06}"), json!({"type": "string", "description": "d"}))).collect();
        json!({"type": "object", "properties": properties})
    }

    #[test]
    fn collecting_properties_is_bounded_and_polls_the_stop_signal_before_sorting() {
        let schema = many_properties(70_000);
        let polls = Cell::new(0usize);
        let text = tool_search_text_until("t", &schema, &|| {
            polls.set(polls.get() + 1);
            false
        })
        .unwrap();
        assert!(text.len() <= MAX_TEXT_BYTES);
        // Nodes are visited up to the node budget, polling every `POLL_EVERY`, plus one poll
        // for the collected properties.
        assert!(polls.get() <= MAX_TEXT_NODES / POLL_EVERY + 3, "{} polls", polls.get());
        assert_eq!(tool_search_text_until("t", &schema, &|| true), Err(Stopped));
    }

    #[test]
    fn a_huge_any_of_is_read_only_as_far_as_the_budget_goes() {
        let variants: Vec<Value> = (0..70_000).map(|i| json!({"description": format!("v{i}")})).collect();
        let schema = json!({"anyOf": variants});
        let polls = Cell::new(0usize);
        let _ = tool_search_text_until("t", &schema, &|| {
            polls.set(polls.get() + 1);
            false
        });
        assert!(polls.get() <= MAX_TEXT_NODES / POLL_EVERY + 3, "{} polls", polls.get());
    }

    #[test]
    fn documents_of_one_namespace_index_its_text_once() {
        let text: Arc<str> = Arc::from("shared namespace words ".repeat(1_000));
        let mut cache = HashMap::new();
        let indexed: Vec<Indexed> = (0..384)
            .map(|i| {
                index(
                    &SearchDocument {
                        name: format!("t{i}"),
                        text: String::new(),
                        namespace_text: Some(Arc::clone(&text)),
                    },
                    &mut cache,
                )
            })
            .collect();
        assert_eq!(cache.len(), 1);
        assert!(indexed.iter().all(|d| Rc::ptr_eq(&d.namespace_terms, &indexed[0].namespace_terms)));
    }
}
