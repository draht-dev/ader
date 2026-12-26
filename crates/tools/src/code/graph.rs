//! The `graph.json` of `draht-tools kg build`, indexed by file and by `file:symbol`.
//!
//! Nodes carry a lower-cased id and a label (`name()` for a function), and edges carry the file and
//! line of the statement that made them. Two things are used here that the graph does not
//! promise elsewhere: a file node is the one whose label is the file's base name, and a symbol is
//! what a file node `defines` or `contains`.
//!
//! A graph that is not whole is refused, not answered from: a node without an id or a label, an id
//! twice, an edge to a node that is not there, a definition without a source file, an edge the answers
//! rest on without a line. These checks run over the whole
//! graph whatever the caller may read, and their messages never carry a node id or a path (they say which
//! node or edge, by position), so a refusal cannot name what the caller may not see. Files the caller
//! cannot see are left out while the graph is read, so nothing built from it can name them.
//!
//! kg merges nodes by id across files. The file of a statement is still on its edge, even if the
//! surviving node is in another file. Keep every source for freshness and defer assigning file
//! edges to paths until the project walk and the source scan have supplied the missing files.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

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
    pub id: String,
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
    /// The ids of all nodes, readable or not: a file whose id is that of another file or of a symbol is
    /// missing from the graph. Only ever compared, never shown.
    pub ids: HashSet<String>,
    /// A node's actual id takes precedence over deriving it from the path.
    pub file_ids: HashMap<String, String>,
    /// A declaration of another file was merged into the node at this id.
    pub merged: HashSet<String>,
    /// Sources that the caller may not read. Count them and account for id collisions, never show them.
    pub hidden: BTreeSet<String>,
    pub symbols: Vec<Symbol>,
    /// Per symbol, same index: what refers to it.
    pub incoming: Vec<Vec<Reference>>,
    pub by_file: BTreeMap<String, Vec<usize>>,
    by_address: BTreeMap<String, Vec<usize>>,
    by_name: BTreeMap<String, Vec<usize>>,
    /// Per target id, including ids whose surviving node is a symbol.
    pub file_edges: BTreeMap<String, Vec<FileEdge>>,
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
            if let Some(first) = index.insert(n.id.as_str(), i) {
                return Err(format!("nodes {first} and {i} have one id"));
            }
        }
        let is_file = |n: &RawNode| {
            !n.source_file.is_empty() && n.source_file.rsplit('/').next() == Some(n.label.as_str())
        };
        for (i, e) in raw.edges.iter().enumerate() {
            let (Some(_), Some(to)) = (index.get(e.source.as_str()), index.get(e.target.as_str())) else {
                return Err(format!("the `{}` edge {i} joins a node that is not there", e.relation));
            };
            if matches!(e.relation.as_str(), "defines" | "contains") && raw.nodes[*to].source_file.is_empty()
            {
                return Err(format!("the `{}` edge {i} defines a node with no source file", e.relation));
            }
        }
        let node = |id: &str| index.get(id).map(|i| &raw.nodes[*i]);
        let mut graph = Graph { ids: raw.nodes.iter().map(|n| n.id.clone()).collect(), ..Graph::default() };
        for n in raw.nodes.iter().filter(|n| is_file(n)) {
            graph.file_ids.insert(n.source_file.clone(), n.id.clone());
        }
        let sources =
            raw.nodes.iter().map(|n| &n.source_file).chain(raw.edges.iter().map(|e| &e.source_file));
        for file in sources {
            if file.is_empty() || graph.files.contains(file) || graph.hidden.contains(file) {
                continue;
            }
            if visible(file) {
                graph.files.insert(file.clone());
            } else {
                graph.hidden.insert(file.clone());
            }
        }
        let mut symbol_of: HashMap<&str, usize> = HashMap::new();
        let defines = |relation: &str| relation == "defines" || relation == "contains";
        for edge in raw.edges.iter().filter(|e| defines(&e.relation)) {
            let (Some(owner), Some(target)) = (node(&edge.source), node(&edge.target)) else { continue };
            let file = if edge.source_file.is_empty() { &owner.source_file } else { &edge.source_file };
            if file != &target.source_file {
                graph.merged.insert(edge.target.clone());
                continue;
            }
            if !graph.files.contains(file) || is_file(target) {
                continue;
            }
            let line = line_of(&target.source_location).ok_or_else(|| "a symbol has no line".to_owned())?;
            let name = target.label.strip_suffix("()").unwrap_or(&target.label).to_owned();
            let kind =
                target.kind.clone().filter(|k| k != "module").unwrap_or_else(|| {
                    if target.label.ends_with("()") { "function" } else { "symbol" }.into()
                });
            let at = graph.symbols.len();
            graph.by_file.entry(target.source_file.clone()).or_default().push(at);
            graph.by_name.entry(name.clone()).or_default().push(at);
            graph.by_address.entry(address(&target.source_file, &name)).or_default().push(at);
            graph.symbols.push(Symbol { id: target.id.clone(), file: file.clone(), name, kind, line });
            symbol_of.insert(&target.id, at);
        }
        graph.incoming = vec![Vec::new(); graph.symbols.len()];
        for edge in &raw.edges {
            let Some(from) = node(&edge.source) else { continue };
            let file = if edge.source_file.is_empty() { &from.source_file } else { &edge.source_file };
            let uses = use_kind(&edge.relation).filter(|_| symbol_of.contains_key(edge.target.as_str()));
            let file_kind = file_edge_kind(&edge.relation);
            if (uses.is_none() && file_kind.is_none()) || !graph.files.contains(file) {
                continue;
            }
            let line = line_of(&edge.source_location)
                .ok_or_else(|| format!("a `{}` edge has no line", edge.relation))?;
            if let (Some(kind), Some(at)) = (uses, symbol_of.get(edge.target.as_str())) {
                let from = symbol_of
                    .get(edge.source.as_str())
                    .map(|i| &graph.symbols[*i])
                    .filter(|s| s.file == *file)
                    .map(Symbol::address);
                graph.incoming[*at].push(Reference { file: file.clone(), line, kind, from });
            } else if let Some(kind) = file_kind {
                graph.file_edges.entry(edge.target.clone()).or_default().push(FileEdge {
                    file: file.clone(),
                    line,
                    kind,
                });
            }
        }
        for refs in &mut graph.incoming {
            refs.sort();
            refs.dedup();
        }
        for edges in graph.file_edges.values_mut() {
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
