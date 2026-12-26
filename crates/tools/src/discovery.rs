//! `api()`: what a script ca ask the catalog. Follows draht/packages/codemode/src/discovery.ts
//! (`answerApi`): a namespace (signatures, or an index of its tool names when it is large), tools
//! by name (their whole documentation), `{ query, namespace?, limit? }` (a ranked search) and
//! `{ namespace }`. Names may be written in any spelling (see [`loose`]).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use ader_engine::HostError;
use serde_json::Value;

use crate::catalog::{Namespace, ToolCatalog, ToolEntry, MAX_ID_BYTES};
use crate::ranking::{
    rank_indices, tool_search_text_until, SearchDocument, MAX_TEXT_BYTES, MAX_TEXT_NODES, POLL_EVERY,
};
use crate::render::{comment, cut_units, first_sentence, signature, units, Detail};

const MAX_ARGS: usize = 32;
const MAX_NAME_BYTES: usize = MAX_ID_BYTES;
/// Longest `query` of the object form.
const MAX_QUERY_BYTES: usize = 1024;
const DEFAULT_SEARCH_LIMIT: usize = 6;
const MAX_SEARCH_LIMIT: usize = 50;
/// Search results after this many are one line each.
const FULL_SEARCH_HITS: usize = 2;
/// A namespace whose signatures are longer than this many UTF-16 code units is shown as an index.
const NAMESPACE_BUDGET: usize = 6000;
/// Namespace instructions longer than this are cut in answers.
const INSTRUCTIONS_UNITS: usize = 400;
/// Tools a bare name may mean (`get_me` for `mcp.github.get_me`) are listed up to this many.
const MAX_NAME_MATCHES: usize = 5;
/// The most one answer holds, in UTF-16 code units. Loose spellings can match any number of tools.
const MAX_ANSWER_UNITS: usize = 64 * 1024;
const TRUNCATED: &str = "// truncated: true - the answer reached its size limit; ask for a more exact name or use api({ query, namespace })";
const HINT: &str = "// api() takes tool and namespace names, { query, namespace?, limit? } and { namespace }";

/// `name` as written, without a leading `tools.`: what an identifier is compared with.
pub(crate) fn literal(name: &str) -> &str {
    let name = name.trim();
    name.strip_prefix("tools.").unwrap_or(name)
}

/// A name as models write it: lowercase, `/` and `__` as `.`, characters invalid in
/// identifiers as `_`, without a leading `tools.`. `GitHub/get_me` is `github.get_me`.
pub(crate) fn loose(name: &str) -> String {
    let dotted = name.trim().replace('/', ".").replace("__", ".").to_lowercase();
    let cleaned: String = dotted
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '.') { c } else { '_' })
        .collect();
    cleaned.strip_prefix("tools.").map_or_else(|| cleaned.clone(), str::to_owned)
}

/// The spellings of a path that name it: as scripts call it, as the source names it, and each
/// without a leading `mcp.` (`github.get_me` for `mcp.github.get_me`).
fn spellings(paths: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for path in paths {
        let name = loose(path);
        if let Some(rest) = name.strip_prefix("mcp.") {
            out.push(rest.to_owned());
        }
        out.push(name);
    }
    out
}

fn tool_spellings(entry: &ToolEntry) -> Vec<String> {
    let raw =
        entry.namespace.iter().map(String::as_str).chain([entry.name.as_str()]).collect::<Vec<_>>().join(".");
    spellings(&[entry.id(), &raw])
}

fn namespace_spellings(namespace: &Namespace) -> Vec<String> {
    let raw = namespace.info.path.join(".");
    let mut paths = vec![namespace.id.as_str(), raw.as_str()];
    paths.extend(namespace.info.aliases.iter().map(String::as_str));
    spellings(&paths)
}

/// The error `api()` gives for arguments it cannot answer, whatever the catalog holds.
pub(crate) fn check_args(args: &[Value]) -> Result<(), HostError> {
    if args.len() > MAX_ARGS {
        return Err(HostError::new(format!("api() accepts at most {MAX_ARGS} arguments")));
    }
    args.iter().try_for_each(check_arg)
}

fn check_arg(arg: &Value) -> Result<(), HostError> {
    match arg {
        Value::Object(object) => {
            let longer = |key: &str, most: usize| {
                object.get(key).and_then(Value::as_str).is_some_and(|text| text.len() > most)
            };
            if longer("query", MAX_QUERY_BYTES) || longer("namespace", MAX_NAME_BYTES) {
                return Err(HostError::new(format!(
                    "api() query must be at most {MAX_QUERY_BYTES} bytes and namespace at most {MAX_NAME_BYTES}"
                )));
            }
            Ok(())
        }
        Value::String(name) if !name.trim().is_empty() && name.len() <= MAX_NAME_BYTES => Ok(()),
        _ => Err(HostError::new(format!(
            "api() expects tool or namespace names (1–{MAX_NAME_BYTES} bytes) or {{ query, namespace?, limit? }}"
        ))),
    }
}

impl ToolCatalog {
    /// Answers one `api(...)` call. Looking things up does not run them or grant permission.
    pub fn api(&self, args: &[Value]) -> Result<String, HostError> {
        self.api_until(args, &|| false)
    }

    /// Like [`ToolCatalog::api`], but gives up with an error once `stop` returns true (the task's
    /// deadline passed or it was cancelled). Checked between arguments and while ranking and
    /// rendering.
    pub fn api_until(&self, args: &[Value], stop: &dyn Fn() -> bool) -> Result<String, HostError> {
        self.api_parts_until(args, stop).map(|(body, truncated)| fit_answer(&body, truncated))
    }

    /// The answer without its truncation marker, at most [`MAX_ANSWER_UNITS`] units, and whether
    /// it was cut. The caller redacts the text, then makes the final answer with [`fit_answer`]: the
    /// marker is host text, added after redaction, and the limit holds for what is sent.
    pub(crate) fn api_parts_until(
        &self,
        args: &[Value],
        stop: &dyn Fn() -> bool,
    ) -> Result<(String, bool), HostError> {
        if args.len() > MAX_ARGS {
            return Err(HostError::new(format!("api() accepts at most {MAX_ARGS} arguments")));
        }
        let mut answer = Answer::new(self, stop);
        for arg in args {
            if answer.truncated || stop() {
                break;
            }
            check_arg(arg)?;
            match arg {
                Value::Object(object) => {
                    let query = object.get("query").and_then(Value::as_str).unwrap_or_default().trim();
                    let namespace = object.get("namespace").and_then(Value::as_str);
                    let limit = object
                        .get("limit")
                        .and_then(Value::as_f64)
                        .filter(|n| *n > 0.0)
                        .map_or(DEFAULT_SEARCH_LIMIT, |n| (n.ceil() as usize).min(MAX_SEARCH_LIMIT));
                    match (query, namespace) {
                        ("", None) => answer.push(HINT.to_owned()),
                        ("", Some(namespace)) => answer.namespace(namespace),
                        (query, namespace) => answer.search(query, namespace, limit),
                    }
                }
                other => answer.name(other.as_str().unwrap_or_default()),
            }
        }
        if answer.stopped || stop() {
            return Err(HostError::new(
                "api() stopped: the script deadline passed or the task was cancelled",
            ));
        }
        Ok((answer.blocks.join("\n\n"), answer.truncated))
    }

    /// The namespace whose identifier `name` is; else every namespace it names in any spelling.
    pub(crate) fn find_namespaces(&self, name: &str) -> Vec<&Namespace> {
        let exact: Vec<_> = self.namespaces().iter().filter(|n| n.id == literal(name)).collect();
        if !exact.is_empty() {
            return exact;
        }
        let wanted = loose(name);
        self.namespaces().iter().filter(|n| namespace_spellings(n).contains(&wanted)).collect()
    }

    /// The tool `name` names by its full path; else every tool whose path ends in it
    /// (`list` for `notes.list`, `github.get_me` for `mcp.github.get_me`).
    pub(crate) fn find_tools(&self, name: &str) -> Vec<&ToolEntry> {
        if let Some(tool) = self.get(literal(name)) {
            return vec![tool];
        }
        let wanted = loose(name);
        let named: Vec<_> = self.entries().iter().filter(|e| tool_spellings(e).contains(&wanted)).collect();
        if !named.is_empty() {
            return named;
        }
        let suffix = format!(".{wanted}");
        let matches = |e: &&ToolEntry| tool_spellings(e).iter().any(|s| s.ends_with(&suffix) || *s == wanted);
        self.entries().iter().filter(matches).take(MAX_NAME_MATCHES).collect()
    }

    fn tools_under(&self, namespace: &Namespace) -> impl Iterator<Item = &ToolEntry> {
        let prefix = format!("{}.", namespace.id);
        self.entries().iter().filter(move |e| e.id().starts_with(&prefix))
    }
}

/// `body` (already redacted) as an answer of at most [`MAX_ANSWER_UNITS`] UTF-16 code units. A
/// body that is `marked` as cut, or is too long, is cut and ends with the truncation marker, which
/// is part of the limit. The last step before an answer leaves the host: nothing redacts or cuts
/// after it, so the marker is never redacted.
pub(crate) fn fit_answer(body: &str, marked: bool) -> String {
    if !marked && units(body) <= MAX_ANSWER_UNITS {
        return body.to_owned();
    }
    let marker = format!("\n\n{TRUNCATED}");
    format!("{}{marker}", cut_units(body, MAX_ANSWER_UNITS.saturating_sub(units(&marker))))
}

/// One `api()` answer: its blocks and the namespace headers already shown.
struct Answer<'a> {
    catalog: &'a ToolCatalog,
    blocks: Vec<String>,
    /// UTF-16 code units in `blocks`.
    size: usize,
    /// The answer reached [`MAX_ANSWER_UNITS`]: nothing more is added.
    truncated: bool,
    headers: BTreeSet<String>,
    stop: &'a dyn Fn() -> bool,
    stopped: bool,
}

/// All call forms of a tool. A tool with many overloads is cut where the text passes the answer
/// limit, so it is not rendered whole to be thrown away.
fn all_signatures(entry: &ToolEntry, detail: Detail, stop: &dyn Fn() -> bool) -> String {
    let name = format!("tools.{}", entry.id());
    let mut parts = Vec::new();
    let mut size = 0;
    for sig in entry.signatures() {
        if size > MAX_ANSWER_UNITS || stop() {
            break;
        }
        let text = signature(sig, &name, detail, stop);
        size += units(&text);
        parts.push(text);
    }
    parts.join("\n")
}

/// `// <namespace>` and its instructions, the first time an answer mentions the namespace.
fn header(catalog: &ToolCatalog, headers: &mut BTreeSet<String>, id: &str) -> String {
    if id.is_empty() || !headers.insert(id.to_owned()) {
        return String::new();
    }
    let title = format!("// {id}");
    let instructions = catalog
        .namespaces()
        .iter()
        .find(|n| n.id == id)
        .map(|n| n.info.instructions.split_whitespace().collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    if instructions.is_empty() {
        return title;
    }
    let shown = if units(&instructions) > INSTRUCTIONS_UNITS {
        format!("{}…", cut_units(&instructions, INSTRUCTIONS_UNITS).trim_end())
    } else {
        instructions
    };
    format!("{title}\n// {}", comment(&shown))
}

impl<'a> Answer<'a> {
    fn new(catalog: &'a ToolCatalog, stop: &'a dyn Fn() -> bool) -> Self {
        Self {
            catalog,
            blocks: Vec::new(),
            size: 0,
            truncated: false,
            headers: BTreeSet::new(),
            stop,
            stopped: false,
        }
    }

    /// Adds a block; the one that crosses the limit is cut at it, later ones are dropped. The
    /// separator is counted before the block is added, so the size never passes the limit.
    fn push(&mut self, block: String) {
        if self.truncated {
            return;
        }
        let used = self.size.saturating_add(if self.blocks.is_empty() { 0 } else { 2 });
        let room = MAX_ANSWER_UNITS.saturating_sub(used);
        let length = units(&block);
        if length > room {
            if room > 0 {
                self.blocks.push(cut_units(&block, room).to_owned());
            }
            self.size = MAX_ANSWER_UNITS;
            self.truncated = true;
        } else {
            self.size = used + length;
            self.blocks.push(block);
        }
    }

    /// Whether to stop adding: the answer is full, or the deadline passed or the task was cancelled.
    fn done(&mut self) -> bool {
        if !self.stopped && (self.stop)() {
            self.stopped = true;
        }
        self.truncated || self.stopped
    }

    fn name(&mut self, name: &str) {
        // A name that is exactly a tool's or a namespace's identifier is that one and nothing
        // else; only a name that matches no identifier is read loosely.
        let catalog = self.catalog;
        let literal = literal(name);
        if let Some(tool) = catalog.get(literal) {
            self.tools(&[tool]);
            return;
        }
        if let Some(namespace) = catalog.namespaces().iter().find(|n| n.id == literal) {
            self.namespace_view(namespace);
            return;
        }
        let namespaces = self.catalog.find_namespaces(name);
        if !namespaces.is_empty() {
            for namespace in namespaces {
                if self.done() {
                    break;
                }
                self.namespace_view(namespace);
            }
            return;
        }
        let tools = self.catalog.find_tools(name);
        if tools.is_empty() {
            self.push(format!("// no namespace or tool named {name:?}; searching instead"));
            self.search(name, None, DEFAULT_SEARCH_LIMIT);
        } else {
            self.tools(&tools);
        }
    }

    /// Tools asked for by name, with their whole documentation, under their namespaces' headers.
    fn tools(&mut self, tools: &[&ToolEntry]) {
        let (mut text, mut used) = (Vec::new(), 0);
        for tool in tools {
            // Matches by loose spelling can be any number; stop once the answer is full.
            if self.done() {
                break;
            }
            let head = header(self.catalog, &mut self.headers, tool.namespace_id());
            let block = [head, all_signatures(tool, Detail::Full, self.stop)]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            used += units(&block) + 1;
            text.push(block);
            if self.size + used > MAX_ANSWER_UNITS {
                break;
            }
        }
        self.push(text.join("\n"));
    }

    fn namespace(&mut self, name: &str) {
        let namespaces = self.catalog.find_namespaces(name);
        if namespaces.is_empty() {
            self.push(format!("// no namespace named {name:?}"));
        }
        for namespace in namespaces {
            if self.done() {
                break;
            }
            self.namespace_view(namespace);
        }
    }

    /// A namespace: whole documentation when it fits the budget, else its signatures, else an
    /// index of its tools.
    fn namespace_view(&mut self, namespace: &Namespace) {
        if self.fitting(namespace, Detail::Full) || self.fitting(namespace, Detail::Summary) {
            return;
        }
        let head = header(self.catalog, &mut self.headers, &namespace.id);
        let prefix = format!("{}.", namespace.id);
        let tools: Vec<_> = self.catalog.tools_under(namespace).collect();
        let names: Vec<_> = tools.iter().map(|t| t.id().strip_prefix(&prefix).unwrap_or(t.id())).collect();
        let examples: Vec<_> = tools.iter().take(2).map(|t| format!("{:?}", t.id())).collect();
        let note = format!(
            "// {} tools, called as tools.{}.<name>(args). Signatures, several names at once: api({}); \
             search: api({{ query: \"what you want to do\", namespace: {:?} }}).",
            tools.len(),
            namespace.id,
            examples.join(", "),
            namespace.id
        );
        let block = [head, note, names.join(", ")].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>();
        self.push(block.join("\n"));
    }

    /// Adds the namespace's tools at `detail` when they fit the budget; whether they did.
    fn fitting(&mut self, namespace: &Namespace, detail: Detail) -> bool {
        let mut headers = self.headers.clone();
        let mut parts = vec![header(self.catalog, &mut headers, &namespace.id)];
        let mut size = 0;
        for tool in self.catalog.tools_under(namespace) {
            if (self.stop)() {
                self.stopped = true;
                return false;
            }
            let text = all_signatures(tool, detail, self.stop);
            size += units(&text) + 1;
            if size > NAMESPACE_BUDGET {
                return false;
            }
            parts.push(text);
        }
        self.headers = headers;
        self.push(parts.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n"));
        true
    }

    /// The best matches: the first few as signatures, the rest one line each. Within a
    /// namespace small enough to show whole, the namespace with its whole documentation instead:
    /// as cheap, and a first sentence can leave out what a call must get right.
    fn search(&mut self, query: &str, namespace: Option<&str>, limit: usize) {
        let within = namespace.map(|n| self.catalog.find_namespaces(n));
        if let Some(within) = within.as_ref().filter(|w| !w.is_empty()) {
            let mut probe = Answer::new(self.catalog, self.stop);
            if within.iter().all(|n| probe.fitting(n, Detail::Full)) {
                for n in within {
                    self.fitting(n, Detail::Full);
                }
                return;
            }
        }
        let place = namespace.map_or(String::new(), |n| format!(" in {n}"));
        let found = match &within {
            Some(w) if w.is_empty() => Vec::new(),
            _ => match self.rank(query, within.as_deref(), limit) {
                Some(found) => found,
                None => {
                    self.stopped = true;
                    return;
                }
            },
        };
        if found.is_empty() {
            self.push(match &within {
                Some(w) if w.is_empty() => {
                    format!("// no namespace named {:?}", namespace.unwrap_or_default())
                }
                _ => format!("// nothing matches {query:?}{place}"),
            });
            return;
        }
        let mut lines = vec![format!("// best matches for {query:?}{place}")];
        for (index, tool) in found.iter().enumerate() {
            if index < FULL_SEARCH_HITS {
                let head = header(self.catalog, &mut self.headers, tool.namespace_id());
                if !head.is_empty() {
                    lines.push(head);
                }
                lines.push(all_signatures(tool, Detail::Hit, self.stop));
            } else {
                let Some(line) = brief(tool, self.stop) else {
                    self.stopped = true;
                    return;
                };
                lines.push(line);
            }
        }
        if found.len() > FULL_SEARCH_HITS {
            lines.push("// full signatures: api(\"<name>\")".into());
        }
        self.push(lines.join("\n"));
    }

    /// BM25 over names, descriptions, parameters and namespace text. Within namespaces their own
    /// text is left out: every candidate shares it, so its words would match every tool.
    fn rank(&self, query: &str, within: Option<&[&Namespace]>, limit: usize) -> Option<Vec<&'a ToolEntry>> {
        let catalog: &'a ToolCatalog = self.catalog;
        let pool: Vec<&ToolEntry> = match within {
            None => catalog.entries().iter().collect(),
            Some(namespaces) => {
                let mut ids = BTreeSet::new();
                for namespace in namespaces {
                    ids.extend(catalog.tools_under(namespace).map(ToolEntry::id));
                }
                catalog.entries().iter().filter(|e| ids.contains(e.id())).collect()
            }
        };
        // Each namespace's text is built once and shared by its tools.
        let by_id: BTreeMap<&str, &Namespace> =
            catalog.namespaces().iter().map(|n| (n.id.as_str(), n)).collect();
        let mut texts: BTreeMap<&str, Option<Arc<str>>> = BTreeMap::new();
        let mut documents = Vec::with_capacity(pool.len());
        for tool in &pool {
            if (self.stop)() {
                return None;
            }
            let mut text = String::new();
            for sig in tool.signatures() {
                if text.len() > MAX_TEXT_BYTES {
                    break;
                }
                let part = tool_search_text_until(sig.description, sig.input_schema, self.stop).ok()?;
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&part);
            }
            let namespace_text = match within {
                None => texts
                    .entry(tool.namespace_id())
                    .or_insert_with(|| {
                        by_id.get(tool.namespace_id()).map(|n| {
                            Arc::from(format!("{} {} {}", n.id, n.info.description, n.info.instructions))
                        })
                    })
                    .clone(),
                Some(_) => None,
            };
            documents.push(SearchDocument { name: tool.id().replace('.', "__"), text, namespace_text });
        }
        let ranked = rank_indices(query, &documents, limit, self.stop).ok()?;
        Some(ranked.into_iter().map(|i| pool[i]).collect())
    }
}

/// A search hit past the first few: `name(a, b?) — summary`. Parameters are read only as far as
/// the search's node budget goes, polling `stop`; `None` once it fired.
fn brief(tool: &ToolEntry, stop: &dyn Fn() -> bool) -> Option<String> {
    let schema = &tool.input_schema;
    // One budget for every element visited, in `required` and in `properties`, skipped ones
    // included; the stop signal is polled as it is spent, before anything is filtered.
    let mut visited = 0usize;
    let mut required = BTreeSet::new();
    for item in schema["required"].as_array().into_iter().flatten().take(MAX_TEXT_NODES) {
        visited += 1;
        if visited.is_multiple_of(POLL_EVERY) && stop() {
            return None;
        }
        if let Some(name) = item.as_str() {
            required.insert(name);
        }
    }
    let mut names: Vec<&String> = Vec::new();
    let room = MAX_TEXT_NODES - visited;
    for name in schema["properties"].as_object().into_iter().flat_map(|p| p.keys()).take(room) {
        visited += 1;
        if visited.is_multiple_of(POLL_EVERY) && stop() {
            return None;
        }
        names.push(name);
    }
    names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    let params: Vec<_> = names
        .into_iter()
        .map(|n| if required.contains(n.as_str()) { n.clone() } else { format!("{n}?") })
        .collect();
    Some(format!("{}({}) — {}", tool.id(), params.join(", "), first_sentence(tool.description.trim())))
}

#[cfg(test)]
mod tests {
    use ader_hooks::Redactor;

    use super::*;

    #[test]
    fn blocks_that_fill_the_limit_exactly_never_overflow_the_size() {
        let catalog = ToolCatalog::builtin();
        let stop = || false;
        let mut answer = Answer::new(&catalog, &stop);
        // Exactly the limit, then more of the same: the old size accounting went past the limit
        // by the separator and the next subtraction overflowed.
        for _ in 0..32 {
            answer.push("a".repeat(MAX_ANSWER_UNITS));
            assert!(answer.size <= MAX_ANSWER_UNITS);
        }
        assert!(answer.truncated);
        let text = fit_answer(&answer.blocks.join("\n\n"), answer.truncated);
        assert!(units(&text) <= MAX_ANSWER_UNITS, "{} units", units(&text));
        assert!(text.ends_with(TRUNCATED));
    }

    #[test]
    fn separators_count_before_a_block_is_added() {
        let catalog = ToolCatalog::builtin();
        let stop = || false;
        let mut answer = Answer::new(&catalog, &stop);
        answer.push("a".repeat(MAX_ANSWER_UNITS - 1));
        // One unit of room left, and the separator alone takes two.
        answer.push("b".to_owned());
        assert!(answer.truncated);
        let joined = answer.blocks.join("\n\n");
        assert!(units(&joined) <= MAX_ANSWER_UNITS, "{} units", units(&joined));
    }

    #[test]
    fn the_final_step_redacts_then_cuts_and_adds_the_marker_unredacted() {
        // A secret that spells part of the marker must not mangle it (redaction can only shorten
        // the text now: a secret has at least 16 bytes and its marker 10).
        let redactor = Redactor::new(["reached its size limit".to_owned()]);
        let body = "reached its size limit ".repeat(MAX_ANSWER_UNITS / 20);
        let redacted = redactor.redact_str(&body).into_owned();
        assert!(!redacted.contains("reached its size limit"));
        let answer = fit_answer(&redacted, true);
        assert!(units(&answer) <= MAX_ANSWER_UNITS, "{} units", units(&answer));
        assert!(answer.ends_with(TRUNCATED), "the marker is intact");
    }

    #[test]
    fn a_small_answer_is_left_alone() {
        assert_eq!(fit_answer("short", false), "short");
    }
}
