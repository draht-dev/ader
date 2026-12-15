//! The task's tool catalog: the one source for the declarations in the cached prompt prefix,
//! for `api()` discovery and for host-call dispatch.
//!
//! A catalog is built once per task and never changes. Whatever order tools are registered in,
//! and whatever order the keys of their schemas have, it renders the same text. A later slice
//! adds a namespace (`tools.mcp.<server>.<tool>`, `tools.code.*`) by registering entries with
//! its own [`Source`] on a [`CatalogBuilder`] and handing the host a [`crate::ToolProvider`]
//! for that source; nothing in the agent loop changes.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, LazyLock};

use serde::Deserialize;
use serde_json::Value;

use crate::names::to_identifier;

/// Most namespace segments above a tool. With [`MAX_SEGMENT_BYTES`] per identifier segment this keeps
/// every identifier within what `api()` accepts as a name.
pub const MAX_NAMESPACE_DEPTH: usize = 7;
/// Identifier segments longer than this are cut (a clash is numbered like any other).
const MAX_SEGMENT_BYTES: usize = 100;
/// The longest identifier path the catalog can produce, and the longest name `api()` takes.
pub(crate) const MAX_ID_BYTES: usize = 1024;

/// Where a tool comes from; picks the [`crate::ToolProvider`] that runs it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Source {
    /// Implemented by `ader-tools` itself (`fs.*`, `exec`).
    Builtin,
    /// A tool of an MCP server.
    Mcp,
    /// A code-graph function.
    Code,
    Other(String),
}

/// One more call form of a tool, with its own description and types (e.g. `fs.read` of a whole
/// file and of a byte range). Order is significant: it is the order of the overloads.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Signature {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub input_schema: Value,
    #[serde(default)]
    pub output_schema: Option<Value>,
}

/// A callable function. `namespace` and `name` are what the source calls them; scripts see
/// them as identifiers (`my-tool` becomes `my_tool`, see [`ToolEntry::id`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ToolEntry {
    /// Path of the namespace, e.g. `["mcp", "github"]`; empty for a tool directly under `tools`.
    pub namespace: Vec<String>,
    pub name: String,
    pub source: Source,
    pub description: String,
    /// JSON Schema of the single argument; `Null` renders as `unknown`.
    pub input_schema: Value,
    /// JSON Schema of the result; `None` renders as `unknown`.
    pub output_schema: Option<Value>,
    /// Further call forms after the main one.
    pub overloads: Vec<Signature>,
    id: String,
}

impl ToolEntry {
    pub fn new(namespace: &[&str], name: &str, source: Source) -> Self {
        Self {
            namespace: namespace.iter().map(|s| (*s).to_owned()).collect(),
            name: name.to_owned(),
            source,
            description: String::new(),
            input_schema: Value::Null,
            output_schema: None,
            overloads: Vec::new(),
            id: String::new(),
        }
    }

    #[must_use]
    pub fn description(mut self, description: &str) -> Self {
        self.description = description.to_owned();
        self
    }

    #[must_use]
    pub fn input_schema(mut self, schema: Value) -> Self {
        self.input_schema = schema;
        self
    }

    #[must_use]
    pub fn output_schema(mut self, schema: Value) -> Self {
        self.output_schema = Some(schema);
        self
    }

    /// The dotted identifier path scripts call (`mcp.github.search` for `tools.mcp.github.search`)
    /// and the name the engine passes to the host. Set when the catalog is built.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The path the source gives the tool, dotted. Not an identifier: what built-in dispatch is keyed on.
    pub fn key(&self) -> String {
        raw_path(self)
    }

    /// The last segment of [`ToolEntry::id`].
    pub fn member(&self) -> &str {
        self.id.rsplit('.').next().unwrap_or(&self.id)
    }

    /// The namespace's identifier path, empty for a top-level tool.
    pub fn namespace_id(&self) -> &str {
        self.id.rsplit_once('.').map_or("", |(ns, _)| ns)
    }

    /// The main call form first, then the overloads.
    pub(crate) fn signatures(&self) -> impl Iterator<Item = Signature> + '_ {
        let main = Signature {
            description: self.description.clone(),
            input_schema: self.input_schema.clone(),
            output_schema: self.output_schema.clone(),
        };
        std::iter::once(main).chain(self.overloads.iter().cloned())
    }
}

/// Text about a namespace, shown in `api()` and used by search.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NamespaceInfo {
    pub path: Vec<String>,
    pub description: String,
    pub instructions: String,
    /// Other names a script may look the namespace up by.
    pub aliases: Vec<String>,
}

impl NamespaceInfo {
    pub fn new(path: &[&str]) -> Self {
        Self { path: path.iter().map(|s| (*s).to_owned()).collect(), ..Self::default() }
    }

    #[must_use]
    pub fn description(mut self, description: &str) -> Self {
        self.description = description.to_owned();
        self
    }

    #[must_use]
    pub fn instructions(mut self, instructions: &str) -> Self {
        self.instructions = instructions.to_owned();
        self
    }

    #[must_use]
    pub fn alias(mut self, alias: &str) -> Self {
        self.aliases.push(alias.to_owned());
        self
    }
}

/// A namespace of a built catalog.
#[derive(Debug, Clone, PartialEq)]
pub struct Namespace {
    /// Dotted identifier path, e.g. `mcp.github`.
    pub id: String,
    pub info: NamespaceInfo,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogError {
    /// A tool or namespace with an empty name or an empty path segment.
    EmptyName,
    /// A namespace path with more than [`MAX_NAMESPACE_DEPTH`] segments.
    TooDeep(String),
    /// The same namespace and name registered twice.
    Duplicate(String),
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyName => f.write_str("a tool or namespace has an empty name"),
            Self::TooDeep(name) => {
                write!(f, "`{name}` is nested more than {MAX_NAMESPACE_DEPTH} namespaces deep")
            }
            Self::Duplicate(name) => write!(f, "tool `{name}` is registered twice"),
        }
    }
}

impl std::error::Error for CatalogError {}

#[derive(Debug, Clone, Default)]
pub struct CatalogBuilder {
    entries: Vec<ToolEntry>,
    namespaces: Vec<NamespaceInfo>,
}

impl CatalogBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// A builder holding the built-in tools.
    pub fn with_builtins() -> Self {
        Self { entries: builtin_entries(), namespaces: Vec::new() }
    }

    pub fn add_tool(&mut self, entry: ToolEntry) -> &mut Self {
        self.entries.push(entry);
        self
    }

    /// Describes a namespace; text for a namespace registered twice, the later one wins.
    pub fn add_namespace(&mut self, info: NamespaceInfo) -> &mut Self {
        self.namespaces.push(info);
        self
    }

    pub fn build(self) -> Result<ToolCatalog, CatalogError> {
        let Self { mut entries, namespaces } = self;
        let named = |segments: &[String]| segments.iter().any(String::is_empty);
        if entries.iter().any(|e| e.name.is_empty() || named(&e.namespace))
            || namespaces.iter().any(|n| n.path.is_empty() || named(&n.path))
        {
            return Err(CatalogError::EmptyName);
        }
        if let Some(deep) = entries
            .iter()
            .map(|e| &e.namespace)
            .chain(namespaces.iter().map(|n| &n.path))
            .find(|p| p.len() > MAX_NAMESPACE_DEPTH)
        {
            return Err(CatalogError::TooDeep(deep.join(".")));
        }
        entries.sort_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));
        if let Some(pair) =
            entries.windows(2).find(|w| (&w[0].namespace, &w[0].name) == (&w[1].namespace, &w[1].name))
        {
            return Err(CatalogError::Duplicate(raw_path(&pair[0])));
        }

        let identifiers = Identifiers::assign(&entries, &namespaces);
        for entry in &mut entries {
            entry.id = identifiers.leaf[&(entry.namespace.clone(), entry.name.clone())].clone();
        }
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        let mut infos: BTreeMap<Vec<String>, NamespaceInfo> = BTreeMap::new();
        for info in namespaces {
            infos.insert(info.path.clone(), info);
        }
        let namespaces = identifiers
            .namespace
            .into_iter()
            .map(|(path, id)| {
                let info =
                    infos.remove(&path).unwrap_or_else(|| NamespaceInfo { path, ..NamespaceInfo::default() });
                Namespace { id, info }
            })
            .collect::<Vec<_>>();
        let mut namespaces = namespaces;
        namespaces.sort_by(|a, b| a.id.cmp(&b.id));
        let by_id = entries.iter().enumerate().map(|(i, e)| (e.id.clone(), i)).collect();
        Ok(ToolCatalog { entries, namespaces, by_id })
    }
}

fn raw_path(entry: &ToolEntry) -> String {
    entry.namespace.iter().map(String::as_str).chain([entry.name.as_str()]).collect::<Vec<_>>().join(".")
}

/// Identifier of every namespace and tool. Names that are already identifiers keep theirs;
/// others are normalized, and a clash gets `_2`, `_3`, ... in the order of the original names,
/// so the result does not depend on registration order or on which other tools exist.
struct Identifiers {
    namespace: BTreeMap<Vec<String>, String>,
    leaf: BTreeMap<(Vec<String>, String), String>,
}

impl Identifiers {
    fn assign(entries: &[ToolEntry], infos: &[NamespaceInfo]) -> Self {
        let mut paths: BTreeSet<Vec<String>> = BTreeSet::new();
        for path in entries.iter().map(|e| &e.namespace).chain(infos.iter().map(|i| &i.path)) {
            for end in 1..=path.len() {
                paths.insert(path[..end].to_vec());
            }
        }
        // Built-in tools and the namespaces holding them keep their names whatever else is
        // registered: the host dispatches them by that name.
        let mut builtin_paths: BTreeSet<&[String]> = BTreeSet::new();
        let mut leaves: BTreeMap<&[String], Vec<(&str, bool)>> = BTreeMap::new();
        for entry in entries {
            let builtin = entry.source == Source::Builtin;
            if builtin {
                for end in 1..=entry.namespace.len() {
                    builtin_paths.insert(&entry.namespace[..end]);
                }
            }
            leaves.entry(&entry.namespace).or_default().push((&entry.name, builtin));
        }
        let mut out = Self { namespace: BTreeMap::new(), leaf: BTreeMap::new() };
        // A path sorts after its parent, so a parent's identifier exists when its children come.
        for parent in std::iter::once(Vec::new()).chain(paths.iter().cloned()) {
            let prefix = out.namespace.get(&parent).map_or(String::new(), |id| format!("{id}."));
            // (name, is a tool, is built in)
            let mut candidates: Vec<(&str, bool, bool)> = paths
                .iter()
                .filter(|p| p.len() == parent.len() + 1 && p.starts_with(&parent))
                .map(|p| (p[parent.len()].as_str(), false, builtin_paths.contains(p.as_slice())))
                .collect();
            candidates
                .extend(leaves.get(parent.as_slice()).into_iter().flatten().map(|(n, b)| (*n, true, *b)));
            candidates.sort_by_key(|(raw, leaf, builtin)| (!*builtin, segment(raw) != *raw, *leaf, *raw));
            let mut taken = BTreeSet::new();
            for (raw, leaf, _) in candidates {
                let base = segment(raw);
                let mut ident = base.clone();
                let mut n = 2;
                while !taken.insert(ident.clone()) {
                    ident = format!("{base}_{n}");
                    n += 1;
                }
                let id = format!("{prefix}{ident}");
                let mut key = parent.clone();
                if leaf {
                    out.leaf.insert((key, raw.to_owned()), id);
                } else {
                    key.push(raw.to_owned());
                    out.namespace.insert(key, id);
                }
            }
        }
        out
    }
}

/// One identifier segment: normalized and cut to [`MAX_SEGMENT_BYTES`] (identifiers are ASCII).
fn segment(raw: &str) -> String {
    let mut id = to_identifier(raw);
    id.truncate(MAX_SEGMENT_BYTES);
    id
}

/// The tools of one task, sorted by identifier. Immutable.
#[derive(Debug, Clone)]
pub struct ToolCatalog {
    entries: Vec<ToolEntry>,
    namespaces: Vec<Namespace>,
    by_id: BTreeMap<String, usize>,
}

static BUILTIN: LazyLock<Arc<ToolCatalog>> = LazyLock::new(|| {
    Arc::new(CatalogBuilder::with_builtins().build().expect("built-in tool names are unique"))
});

fn builtin_entries() -> Vec<ToolEntry> {
    let schemas: BTreeMap<String, Vec<Signature>> =
        serde_json::from_str(include_str!("builtins.json")).expect("built-in tool schemas");
    schemas
        .into_iter()
        .map(|(name, mut signatures)| {
            let main = signatures.remove(0);
            let (namespace, member) = name.rsplit_once('.').map_or((Vec::new(), name.as_str()), |(ns, m)| {
                (ns.split('.').map(str::to_owned).collect(), m)
            });
            ToolEntry {
                namespace,
                name: member.to_owned(),
                source: Source::Builtin,
                description: main.description,
                input_schema: main.input_schema,
                output_schema: main.output_schema,
                overloads: signatures,
                id: String::new(),
            }
        })
        .collect()
}

impl ToolCatalog {
    /// The catalog of the built-in tools.
    pub fn builtin() -> Arc<Self> {
        Arc::clone(&BUILTIN)
    }

    pub fn entries(&self) -> &[ToolEntry] {
        &self.entries
    }

    /// The tool a script calls as `tools.<id>`.
    pub fn get(&self, id: &str) -> Option<&ToolEntry> {
        self.by_id.get(id).map(|&i| &self.entries[i])
    }

    pub fn namespaces(&self) -> &[Namespace] {
        &self.namespaces
    }

    /// Identifiers of all tools, sorted.
    pub fn ids(&self) -> Vec<String> {
        self.by_id.keys().cloned().collect()
    }
}
