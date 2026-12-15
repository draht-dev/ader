//! Tool search: Okapi BM25 over a tool's name, its description and parameters, and its
//! namespace's text. Follows draht/packages/codemode/src/ranking.ts.
//!
//! Word segmentation is UAX #29 (`unicode-segmentation`), not ICU's dictionary segmenter, so
//! Chinese, Japanese and Thai text is split into single characters instead of words. Queries
//! are split the same way, so such text still matches itself.

use std::collections::{BTreeMap, BTreeSet};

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
    /// document shares one namespace: its words would match every document.
    pub namespace_text: Option<String>,
}

struct Indexed {
    name_terms: BTreeSet<String>,
    local_terms: Vec<String>,
    text_counts: BTreeMap<String, u32>,
    text_length: u32,
    namespace_terms: BTreeSet<String>,
}

/// The names of the best matches, best first; ties keep document order.
/// - A tool matching more of the query's terms, in any field, ranks above one matching fewer.
/// - A query term in the name scores more than any number of mentions in the text.
/// - A tool whose whole local name (after the last `__`) is in the query gets a bonus worth one
///   more match of every query term.
/// - A query that is exactly a tool's name, or its name after a `__`, ranks that tool first.
pub fn rank_documents(query: &str, documents: &[SearchDocument], limit: usize) -> Vec<String> {
    rank_indices(query, documents, limit).into_iter().map(|i| documents[i].name.clone()).collect()
}

pub(crate) fn rank_indices(query: &str, documents: &[SearchDocument], limit: usize) -> Vec<usize> {
    let mut query_terms: Vec<String> = Vec::new();
    for term in tokenize(query) {
        if !query_terms.contains(&term) {
            query_terms.push(term);
        }
    }
    if query_terms.is_empty() || documents.is_empty() || limit == 0 {
        return Vec::new();
    }
    let indexed: Vec<Indexed> = documents.iter().map(index).collect();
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
    hits.into_iter().take(limit).map(|h| h.index).collect()
}

fn index(document: &SearchDocument) -> Indexed {
    let mut text_counts = BTreeMap::new();
    for term in tokenize(&document.text) {
        *text_counts.entry(term).or_insert(0u32) += 1;
    }
    let local = document.name.rsplit("__").next().unwrap_or_default();
    let mut local_terms: Vec<String> = Vec::new();
    for term in tokenize(local) {
        if !local_terms.contains(&term) {
            local_terms.push(term);
        }
    }
    Indexed {
        name_terms: tokenize(&document.name).into_iter().collect(),
        local_terms,
        text_length: text_counts.values().sum(),
        text_counts,
        namespace_terms: tokenize(document.namespace_text.as_deref().unwrap_or_default())
            .into_iter()
            .collect(),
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

/// Search text of a tool: its description and its parameters' names and descriptions, following
/// local `$ref`s. Parameters are visited by name, so the text does not depend on key order.
pub fn tool_search_text(description: &str, input_schema: &Value) -> String {
    let mut parts = vec![description.to_owned()];
    let mut seen = BTreeSet::from([address(input_schema)]);
    schema_text(input_schema, input_schema, &mut parts, &mut seen);
    parts.retain(|p| !p.trim().is_empty());
    parts.join(" ")
}

fn address(value: &Value) -> usize {
    std::ptr::from_ref(value) as usize
}

/// Schema descriptions and property names, recursively. `seen` holds the subschemas already
/// reached through a reference, so recursive and shared definitions are read once and
/// definitions no property references are not read.
fn schema_text(schema: &Value, root: &Value, parts: &mut Vec<String>, seen: &mut BTreeSet<usize>) {
    let Some(object) = schema.as_object() else { return };
    if let Some(target) = object.get("$ref").and_then(Value::as_str).and_then(|r| resolve(root, r)) {
        if target.is_object() && seen.insert(address(target)) {
            schema_text(target, root, parts, seen);
        }
    }
    if let Some(description) = object.get("description").and_then(Value::as_str) {
        parts.push(description.to_owned());
    }
    if let Some(properties) = object.get("properties").and_then(Value::as_object) {
        let mut sorted: Vec<_> = properties.iter().collect();
        sorted.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
        for (name, property) in sorted {
            parts.push(name.clone());
            schema_text(property, root, parts, seen);
        }
    }
    if let Some(items) = object.get("items") {
        schema_text(items, root, parts, seen);
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        for variant in object.get(key).and_then(Value::as_array).into_iter().flatten() {
            schema_text(variant, root, parts, seen);
        }
    }
}
