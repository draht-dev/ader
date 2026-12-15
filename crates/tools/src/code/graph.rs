//! The `graph.json` of `draht-tools kg build`, indexed by file and by `file:symbol`.
//!
//! Nodes carry a lower-cased id and a label (`name()` for a function), and edges carry the file and
//! line of the statement that made them. Two things are used here that the graph does not
//! promise elsewhere: a file node is the one whose label is the file's base name, and a symbol is
//! what a file node `defines` or `contains`.
//!
//! A graph that is not whole is refused, not answered from: a node without an id or a label, an id
//! twice, an edge to a node that is not there, an edge the answers rest on without a line. Files the
//! caller cannot see are left out while the graph is read, so nothing built from it can name them.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::Deserialize;

#[derive(Deserialize)]
struct Raw {
    nodes: Vec<RawNode>,
    edges: Vec<RawEdge>,
}

#[derive(Deserialize)]
struct RawNode {
    id: String,
    #[serde(default)]
    label: String,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    source_file: String,
    #[serde(default)]
    source_location: String,
}

#[derive(Deserialize)]
struct RawEdge {
    source: String,
    target: String,
    relation: String,
    #[serde(default)]
    source_file: String,
    #[serde(default)]
    source_location: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub file: String,
    pub name: String,
    pub kind: String,
    pub line: u32,
}

impl Symbol {
    pub fn address(&self) -> String {
        address(&self.file, &self.name)
    }
}

pub fn address(file: &str, name: &str) -> String {
    format!("{file}:{name}")
}

/// One use of a symbol, found by the graph.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Reference {
    pub file: String,
    pub line: u32,
    pub kind: &'static str,
    /// The symbol that contains the use (the caller), when the graph knows it.
    pub from: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FileEdgeKind {
    Import,
    ReExport,
    DynamicImport,
}

impl FileEdgeKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Import => "import",
            Self::ReExport => "re_export",
            Self::DynamicImport => "dynamic_import",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct FileEdge {
    pub file: String,
    pub line: u32,
    pub kind: FileEdgeKind,
}

#[derive(Debug, Default)]
pub struct Graph {
    pub files: BTreeSet<String>,
    pub symbols: Vec<Symbol>,
    /// Per symbol, same index: what refers to it.
    pub incoming: Vec<Vec<Reference>>,
    pub by_file: BTreeMap<String, Vec<usize>>,
    by_address: BTreeMap<String, Vec<usize>>,
    by_name: BTreeMap<String, Vec<usize>>,
    /// Per file: the files that import, re-export or dynamically import it.
    pub file_in: BTreeMap<String, Vec<FileEdge>>,
}

/// Relations that mean "this code uses that symbol".
fn use_kind(relation: &str) -> Option<&'static str> {
    Some(match relation {
        "imports" => "import",
        "calls" | "indirect_call" => "call",
        "instantiates" => "instantiate",
        "inherits" | "extends" => "extends",
        "implements" => "implements",
        _ => return None,
    })
}

fn file_edge_kind(relation: &str) -> Option<FileEdgeKind> {
    Some(match relation {
        "imports_from" => FileEdgeKind::Import,
        "re_exports" => FileEdgeKind::ReExport,
        "dynamic_import" => FileEdgeKind::DynamicImport,
        _ => return None,
    })
}

fn line_of(location: &str) -> Option<u32> {
    location.strip_prefix('L').and_then(|n| n.split(['-', ':']).next()?.parse().ok())
}

impl Graph {
    /// `visible` says whether the caller may know of a file; the rest of the graph is dropped.
    pub fn parse(bytes: &[u8], visible: &mut dyn FnMut(&str) -> bool) -> Result<Self, String> {
        let raw: Raw = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        let mut index: HashMap<&str, usize> = HashMap::with_capacity(raw.nodes.len());
        for (i, n) in raw.nodes.iter().enumerate() {
            if n.id.is_empty() || n.label.is_empty() {
                return Err(format!("node {i} has no {}", if n.id.is_empty() { "id" } else { "label" }));
            }
            if index.insert(n.id.as_str(), i).is_some() {
                return Err(format!("node id `{}` is there twice", n.id));
            }
        }
        for e in &raw.edges {
            for end in [&e.source, &e.target] {
                if !index.contains_key(end.as_str()) {
                    return Err(format!(
                        "the `{}` edge from `{}` to `{}` names `{end}`, which is not a node",
                        e.relation, e.source, e.target
                    ));
                }
            }
        }
        let mut seen: HashMap<String, bool> = HashMap::new();
        let mut visible = |file: &str| -> bool {
            if let Some(known) = seen.get(file) {
                return *known;
            }
            let known = !file.is_empty() && visible(file);
            seen.insert(file.to_owned(), known);
            known
        };
        let node = |id: &str| index.get(id).map(|i| &raw.nodes[*i]);
        let mut graph = Graph::default();
        for n in &raw.nodes {
            if visible(&n.source_file) && n.source_file.rsplit('/').next() == Some(n.label.as_str()) {
                graph.files.insert(n.source_file.clone());
            }
        }
        let mut symbol_of: HashMap<&str, usize> = HashMap::new();
        let defines = |relation: &str| relation == "defines" || relation == "contains";
        for edge in raw.edges.iter().filter(|e| defines(&e.relation)) {
            let (Some(owner), Some(target)) = (node(&edge.source), node(&edge.target)) else { continue };
            if !visible(&target.source_file) || owner.source_file != target.source_file {
                continue;
            }
            let line = line_of(&target.source_location).ok_or_else(|| {
                format!("symbol `{}` has no line (`{}`)", target.id, target.source_location)
            })?;
            graph.files.insert(owner.source_file.clone());
            let name = target.label.strip_suffix("()").unwrap_or(&target.label).to_owned();
            let kind =
                target.kind.clone().filter(|k| k != "module").unwrap_or_else(|| {
                    if target.label.ends_with("()") { "function" } else { "symbol" }.into()
                });
            let at = graph.symbols.len();
            graph.by_file.entry(target.source_file.clone()).or_default().push(at);
            graph.by_name.entry(name.clone()).or_default().push(at);
            graph.by_address.entry(address(&target.source_file, &name)).or_default().push(at);
            graph.symbols.push(Symbol { file: target.source_file.clone(), name, kind, line });
            symbol_of.insert(&target.id, at);
        }
        graph.incoming = vec![Vec::new(); graph.symbols.len()];
        for edge in &raw.edges {
            let (Some(from), Some(to)) = (node(&edge.source), node(&edge.target)) else { continue };
            let file = if edge.source_file.is_empty() { &from.source_file } else { &edge.source_file };
            let uses = use_kind(&edge.relation).filter(|_| symbol_of.contains_key(edge.target.as_str()));
            let file_kind = file_edge_kind(&edge.relation);
            if (uses.is_none() && file_kind.is_none()) || !visible(file) {
                continue;
            }
            let line = line_of(&edge.source_location).ok_or_else(|| {
                format!(
                    "the `{}` edge from `{}` to `{}` has no line (`{}`)",
                    edge.relation, edge.source, edge.target, edge.source_location
                )
            })?;
            if let (Some(kind), Some(at)) = (uses, symbol_of.get(edge.target.as_str())) {
                let from = symbol_of.get(edge.source.as_str()).map(|i| graph.symbols[*i].address());
                graph.incoming[*at].push(Reference { file: file.clone(), line, kind, from });
            } else if let Some(kind) = file_kind {
                if visible(&to.source_file) {
                    graph.files.insert(to.source_file.clone());
                    graph.file_in.entry(to.source_file.clone()).or_default().push(FileEdge {
                        file: file.clone(),
                        line,
                        kind,
                    });
                }
            }
        }
        for refs in &mut graph.incoming {
            refs.sort();
            refs.dedup();
        }
        for edges in graph.file_in.values_mut() {
            edges.sort();
            edges.dedup();
        }
        Ok(graph)
    }

    /// Every symbol node at `address`: more than one when a file declares a name twice
    /// (overloads, merged declarations).
    pub fn lookup(&self, address: &str) -> &[usize] {
        self.by_address.get(address).map_or(&[], Vec::as_slice)
    }

    /// The addresses of every symbol called `name`, sorted.
    pub fn named(&self, name: &str) -> Vec<String> {
        let mut found: Vec<String> =
            self.by_name.get(name).into_iter().flatten().map(|i| self.symbols[*i].address()).collect();
        found.sort();
        found.dedup();
        found
    }

    /// Files whose base name is `name`, sorted.
    pub fn files_named(&self, name: &str) -> Vec<&str> {
        self.files.iter().map(String::as_str).filter(|f| f.rsplit('/').next() == Some(name)).collect()
    }
}
