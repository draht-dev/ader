//! `api()`: what a script can ask the catalog. Follows draht/packages/codemode/src/discovery.ts
//! (`answerApi`): a namespace (signatures, or an index of its tool names when it is large), tools
//! by name (their whole documentation), `{ query, namespace?, limit? }` (a ranked search) and
//! `{ namespace }`. Names may be written in any spelling (see [`loose`]).

use std::collections::BTreeSet;

use ader_engine::HostError;
use serde_json::Value;

use crate::catalog::{Namespace, ToolCatalog, ToolEntry, MAX_ID_BYTES};
use crate::ranking::{rank_indices, tool_search_text, SearchDocument};
use crate::render::{comment, first_sentence, signature, Detail};

const MAX_ARGS: usize = 32;
const MAX_NAME_BYTES: usize = MAX_ID_BYTES;
/// Longest `query` of the object form.
const MAX_QUERY_BYTES: usize = 1024;
const DEFAULT_SEARCH_LIMIT: usize = 6;
const MAX_SEARCH_LIMIT: usize = 50;
/// Search results after this many are one line each.
const FULL_SEARCH_HITS: usize = 2;
/// A namespace whose signatures are longer than this many characters is shown as an index.
const NAMESPACE_BUDGET: usize = 6000;
/// Namespace instructions longer than this are cut in answers.
const INSTRUCTIONS_CHARS: usize = 400;
/// Tools a bare name may mean (`get_me` for `mcp.github.get_me`) are listed up to this many.
const MAX_NAME_MATCHES: usize = 5;
const HINT: &str = "// api() takes tool and namespace names, { query, namespace?, limit? } and { namespace }";

/// `name` as written, without a leading `tools.`: what an identifier is compared with.
fn literal(name: &str) -> &str {
    let name = name.trim();
    name.strip_prefix("tools.").unwrap_or(name)
}

/// A name as models write it: lowercase, `/` and `__` as `.`, characters invalid in
/// identifiers as `_`, without a leading `tools.`. `GitHub/get_me` is `github.get_me`.
fn loose(name: &str) -> String {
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

impl ToolCatalog {
    /// Answers one `api(...)` call. Looking things up does not run them or grant permission.
    pub fn api(&self, args: &[Value]) -> Result<String, HostError> {
        self.api_until(args, &|| false)
    }

    /// Like [`ToolCatalog::api`], but gives up with an error once `stop` returns true (the task's
    /// deadline passed or it was cancelled). Checked between arguments and while ranking and
    /// rendering.
    pub fn api_until(&self, args: &[Value], stop: &dyn Fn() -> bool) -> Result<String, HostError> {
        if args.len() > MAX_ARGS {
            return Err(HostError::new(format!("api() accepts at most {MAX_ARGS} arguments")));
        }
        let mut answer = Answer::new(self, stop);
        for arg in args {
            if stop() {
                break;
            }
            match arg {
                Value::Object(object) => {
                    let raw_query = object.get("query").and_then(Value::as_str).unwrap_or_default();
                    let query = raw_query.trim();
                    let namespace = object.get("namespace").and_then(Value::as_str);
                    if raw_query.len() > MAX_QUERY_BYTES
                        || namespace.is_some_and(|n| n.len() > MAX_NAME_BYTES)
                    {
                        return Err(HostError::new(format!(
                            "api() query must be at most {MAX_QUERY_BYTES} bytes and namespace at most {MAX_NAME_BYTES}"
                        )));
                    }
                    let limit = object
                        .get("limit")
                        .and_then(Value::as_f64)
                        .filter(|n| *n > 0.0)
                        .map_or(DEFAULT_SEARCH_LIMIT, |n| (n.ceil() as usize).min(MAX_SEARCH_LIMIT));
                    match (query, namespace) {
                        ("", None) => answer.blocks.push(HINT.to_owned()),
                        ("", Some(namespace)) => answer.namespace(namespace),
                        (query, namespace) => answer.search(query, namespace, limit),
                    }
                }
                Value::String(name) if !name.trim().is_empty() && name.len() <= MAX_NAME_BYTES => {
                    answer.name(name);
                }
                _ => {
                    return Err(HostError::new(format!(
                        "api() expects tool or namespace names (1–{MAX_NAME_BYTES} bytes) or \
                         {{ query, namespace?, limit? }}"
                    )))
                }
            }
        }
        if answer.stopped || stop() {
            return Err(HostError::new(
                "api() stopped: the script deadline passed or the task was cancelled",
            ));
        }
        Ok(answer.blocks.join("\n\n"))
    }

    /// The namespace whose identifier `name` is; else every namespace it names in any spelling.
    fn find_namespaces(&self, name: &str) -> Vec<&Namespace> {
        let exact: Vec<_> = self.namespaces().iter().filter(|n| n.id == literal(name)).collect();
        if !exact.is_empty() {
            return exact;
        }
        let wanted = loose(name);
        self.namespaces().iter().filter(|n| namespace_spellings(n).contains(&wanted)).collect()
    }

    /// The tool `name` names by its full path; else every tool whose path ends in it
    /// (`list` for `notes.list`, `github.get_me` for `mcp.github.get_me`).
    fn find_tools(&self, name: &str) -> Vec<&ToolEntry> {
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

    fn namespace_of(&self, entry: &ToolEntry) -> Option<&Namespace> {
        self.namespaces().iter().find(|n| n.id == entry.namespace_id())
    }
}

/// One `api()` answer: its blocks and the namespace headers already shown.
struct Answer<'a> {
    catalog: &'a ToolCatalog,
    blocks: Vec<String>,
    headers: BTreeSet<String>,
    stop: &'a dyn Fn() -> bool,
    stopped: bool,
}

fn all_signatures(entry: &ToolEntry, detail: Detail, stop: &dyn Fn() -> bool) -> String {
    let name = format!("tools.{}", entry.id());
    entry.signatures().map(|sig| signature(sig, &name, detail, stop)).collect::<Vec<_>>().join("\n")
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
    let shown = if instructions.chars().count() > INSTRUCTIONS_CHARS {
        format!("{}…", instructions.chars().take(INSTRUCTIONS_CHARS).collect::<String>().trim_end())
    } else {
        instructions
    };
    format!("{title}\n// {}", comment(&shown))
}

impl<'a> Answer<'a> {
    fn new(catalog: &'a ToolCatalog, stop: &'a dyn Fn() -> bool) -> Self {
        Self { catalog, blocks: Vec::new(), headers: BTreeSet::new(), stop, stopped: false }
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
                self.namespace_view(namespace);
            }
            return;
        }
        let tools = self.catalog.find_tools(name);
        if tools.is_empty() {
            self.blocks.push(format!("// no namespace or tool named {name:?}; searching instead"));
            self.search(name, None, DEFAULT_SEARCH_LIMIT);
        } else {
            self.tools(&tools);
        }
    }

    /// Tools asked for by name, with their whole documentation, under their namespaces' headers.
    fn tools(&mut self, tools: &[&ToolEntry]) {
        let text: Vec<_> = tools
            .iter()
            .map(|tool| {
                let head = header(self.catalog, &mut self.headers, tool.namespace_id());
                [head, all_signatures(tool, Detail::Full, self.stop)]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect();
        self.blocks.push(text.join("\n"));
    }

    fn namespace(&mut self, name: &str) {
        let namespaces = self.catalog.find_namespaces(name);
        if namespaces.is_empty() {
            self.blocks.push(format!("// no namespace named {name:?}"));
        }
        for namespace in namespaces {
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
        self.blocks.push(block.join("\n"));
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
            size += text.chars().count() + 1;
            if size > NAMESPACE_BUDGET {
                return false;
            }
            parts.push(text);
        }
        self.headers = headers;
        self.blocks.push(parts.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n"));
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
            self.blocks.push(match &within {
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
                lines.push(brief(tool));
            }
        }
        if found.len() > FULL_SEARCH_HITS {
            lines.push("// full signatures: api(\"<name>\")".into());
        }
        self.blocks.push(lines.join("\n"));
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
        let mut documents = Vec::with_capacity(pool.len());
        for tool in &pool {
            if (self.stop)() {
                return None;
            }
            documents.push({
                let text: Vec<_> = tool
                    .signatures()
                    .map(|sig| tool_search_text(sig.description, sig.input_schema))
                    .collect();
                let namespace_text = match within {
                    None => catalog
                        .namespace_of(tool)
                        .map(|n| format!("{} {} {}", n.id, n.info.description, n.info.instructions)),
                    Some(_) => None,
                };
                SearchDocument { name: tool.id().replace('.', "__"), text: text.join(" "), namespace_text }
            });
        }
        let ranked = rank_indices(query, &documents, limit, self.stop).ok()?;
        Some(ranked.into_iter().map(|i| pool[i]).collect())
    }
}

/// A search hit past the first few: `name(a, b?) — summary`.
fn brief(tool: &ToolEntry) -> String {
    let schema = &tool.input_schema;
    let required: BTreeSet<_> =
        schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let mut names: Vec<_> = schema["properties"].as_object().into_iter().flat_map(|p| p.keys()).collect();
    names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    let params: Vec<_> = names
        .into_iter()
        .map(|n| if required.contains(n.as_str()) { n.clone() } else { format!("{n}?") })
        .collect();
    format!("{}({}) — {}", tool.id(), params.join(", "), first_sentence(tool.description.trim()))
}
