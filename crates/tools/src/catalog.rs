//! The task's tool catalog: the one source for the declarations in the cached prompt prefix,
//! for `api()` discovery and for host-call dispatch.
//!
//! A catalog is built once per task and never changes. Whatever order tools are registered in,
//! and whatever order the keys of their schemas have, it renders the same text. A later slice
//! adds a namespace (`tools.mcp.<server>.<tool>`, `tools.code.*`) by registering entries with
//! its own [`Source`] on a [`CatalogBuilder`] and handing the host a [`crate::ToolProvider`]
//! for that source; nothing in the agent loop changes.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, LazyLock};

use ader_config::Config;
use ader_hooks::Redactor;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::discovery::fit_answer;
use crate::names::to_identifier;

/// Most namespace segments above a tool. With [`MAX_SEGMENT_BYTES`] per identifier segment this keeps
/// every identifier within what `api()` accepts as a name.
pub const MAX_NAMESPACE_DEPTH: usize = 7;
/// The first names of the namespaces ader has itself, also of those that not every task gets (`net`, `code`).
pub const OWN_NAMESPACES: &[&str] = &["fs", "net", "code"];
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
    pub(crate) fn signatures(&self) -> impl Iterator<Item = SigRef<'_>> {
        let main = SigRef {
            description: &self.description,
            input_schema: &self.input_schema,
            output_schema: self.output_schema.as_ref(),
        };
        let overloads = self.overloads.iter().map(|s| SigRef {
            description: &s.description,
            input_schema: &s.input_schema,
            output_schema: s.output_schema.as_ref(),
        });
        std::iter::once(main).chain(overloads)
    }
}

/// A call form of a tool, borrowed.
#[derive(Clone, Copy)]
pub(crate) struct SigRef<'a> {
    pub description: &'a str,
    pub input_schema: &'a Value,
    pub output_schema: Option<&'a Value>,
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
    /// A name, namespace path, alias or the identifier made of them contains a known secret.
    /// Scripts, `api()` and the audit log all show identifiers, so there is no safe form of
    /// it; the name is not repeated here.
    Secret,
    /// The same namespace and name registered twice.
    Duplicate(String),
    /// `tools` is the root of every identifier (`api("tools.x")` means `x`), so no top-level
    /// namespace can have that name: its identifiers would not round-trip.
    Reserved,
    /// Two keys of a schema are the same once secrets are replaced (a property named after a secret
    /// and one named `[redacted]`). Which one would win depends on the secret, and so would the
    /// prefix hash; the catalog is refused instead. Neither key is repeated here.
    KeyCollision,
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyName => f.write_str("a tool or namespace has an empty name"),
            Self::Secret => f.write_str("a tool or namespace name contains a known secret"),
            Self::TooDeep(name) => {
                write!(f, "`{name}` is nested more than {MAX_NAMESPACE_DEPTH} namespaces deep")
            }
            Self::Duplicate(name) => write!(f, "tool `{name}` is registered twice"),
            Self::Reserved => f.write_str("`tools` is reserved and cannot name a top-level namespace"),
            Self::KeyCollision => f.write_str("two schema keys are equal once known secrets are redacted"),
        }
    }
}

impl std::error::Error for CatalogError {}

/// Containers nested deeper than this inside a schema are replaced by `{}` when a tool is
/// registered, so nothing downstream (redaction, cloning, dropping) meets an arbitrarily deep value.
pub const MAX_SCHEMA_DEPTH: usize = 64;

/// Replaces containers deeper than [`MAX_SCHEMA_DEPTH`] with `{}` and takes the removed subtrees
/// apart without recursion (the default drop of a deep value recurses).
fn bound_depth(root: &mut Value) {
    let mut removed = Vec::new();
    let mut stack: Vec<(&mut Value, usize)> = vec![(root, 0)];
    while let Some((node, depth)) = stack.pop() {
        let children: Box<dyn Iterator<Item = &mut Value> + '_> = match node {
            Value::Array(items) => Box::new(items.iter_mut()),
            Value::Object(map) => Box::new(map.values_mut()),
            _ => continue,
        };
        for child in children {
            if !matches!(child, Value::Array(_) | Value::Object(_)) {
                continue;
            }
            if depth + 1 > MAX_SCHEMA_DEPTH {
                removed.push(std::mem::replace(child, Value::Object(serde_json::Map::new())));
            } else {
                stack.push((child, depth + 1));
            }
        }
    }
    let mut pending = removed;
    while let Some(value) = pending.pop() {
        match value {
            Value::Array(items) => pending.extend(items),
            Value::Object(map) => pending.extend(map.into_iter().map(|(_, v)| v)),
            _ => {}
        }
    }
}

/// Longest description of a tool, of one of its overloads, of a schema node and of a namespace.
/// Longer text is cut (on a character boundary, with a marker) when the catalog is built.
pub const MAX_DESCRIPTION_BYTES: usize = 4 * 1024;
/// Longest instruction text of a namespace.
pub const MAX_INSTRUCTIONS_BYTES: usize = 16 * 1024;
/// All descriptions, schema descriptions and namespace texts of one catalog together; once spent,
/// the texts that come after are dropped. Entries are counted in identifier order.
pub const MAX_CATALOG_TEXT_BYTES: usize = 8 * 1024 * 1024;
const CUT_MARKER: &str = "… [truncated]";

/// What is left of the catalog's text budget while it is built.
struct TextBudget {
    left: usize,
    /// Off for a catalog built without the task's secrets: its texts are cut later, by
    /// [`ToolCatalog::sanitized`], after those secrets are replaced.
    enabled: bool,
}

impl TextBudget {
    /// Cuts `text` to `limit` bytes and to what the budget has left, and charges it. Applying it
    /// again to its own output changes nothing.
    fn bound(&mut self, text: &mut String, limit: usize) {
        if !self.enabled {
            return;
        }
        let allowed = limit.min(self.left);
        if text.len() <= allowed {
            self.left -= text.len();
            return;
        }
        let keep = allowed.saturating_sub(CUT_MARKER.len());
        // New, right-sized strings: truncating in place would keep the original allocation.
        *text = if keep == 0 {
            String::new()
        } else {
            let mut end = keep;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            let mut cut = String::with_capacity(end + CUT_MARKER.len());
            cut.push_str(&text[..end]);
            cut.push_str(CUT_MARKER);
            cut
        };
        self.left = self.left.saturating_sub(allowed);
    }
}

/// Bounds every string `description` of a schema (iterative, like [`bound_depth`]).
fn bound_schema_texts(root: &mut Value, budget: &mut TextBudget) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        match node {
            Value::Array(items) => stack.extend(items.iter_mut()),
            Value::Object(map) => {
                for (key, child) in map.iter_mut() {
                    match child {
                        Value::String(text) if key == "description" => {
                            budget.bound(text, MAX_DESCRIPTION_BYTES);
                        }
                        _ => stack.push(child),
                    }
                }
            }
            _ => {}
        }
    }
}

fn bound_entry(entry: &mut ToolEntry) {
    bound_depth(&mut entry.input_schema);
    if let Some(schema) = &mut entry.output_schema {
        bound_depth(schema);
    }
    for sig in &mut entry.overloads {
        bound_depth(&mut sig.input_schema);
        if let Some(schema) = &mut sig.output_schema {
            bound_depth(schema);
        }
    }
}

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

    /// Schemas nested deeper than [`MAX_SCHEMA_DEPTH`] are cut here, deterministically.
    pub fn add_tool(&mut self, mut entry: ToolEntry) -> &mut Self {
        bound_entry(&mut entry);
        self.entries.push(entry);
        self
    }

    /// Describes a namespace; text for a namespace registered twice, the later one wins.
    pub fn add_namespace(&mut self, info: NamespaceInfo) -> &mut Self {
        self.namespaces.push(info);
        self
    }

    /// Builds a catalog for a task without secrets (see [`CatalogBuilder::build_with`]). Not
    /// [`SanitizedCatalog`]: a host and a prefix only take one that was built for their redactor.
    pub fn build(self) -> Result<ToolCatalog, CatalogError> {
        self.build_inner(&Redactor::default(), false).map(SanitizedCatalog::into_inner)
    }

    /// Builds the catalog for a task that redacts `redactor`'s secrets. Everything the model or the
    /// audit log will see of a tool is sanitized: descriptions, schemas (strings, keys and
    /// numbers, so defaults, enums, titles and examples too) and namespace texts. A name or alias
    /// that contains a secret, and an identifier that does after normalization or numbering, is
    /// refused with [`CatalogError::Secret`].
    pub fn build_with(self, redactor: &Redactor) -> Result<SanitizedCatalog, CatalogError> {
        self.build_inner(redactor, true)
    }

    fn build_inner(self, redactor: &Redactor, bound: bool) -> Result<SanitizedCatalog, CatalogError> {
        let Self { mut entries, mut namespaces } = self;
        // Public fields let a caller put a deep schema in after `add_tool`; cut it before any
        // early return can drop it.
        entries.iter_mut().for_each(bound_entry);
        check_names(&entries, namespaces.iter(), redactor)?;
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
        let assign_work = identifiers.work;
        for entry in &mut entries {
            entry.id = identifiers.leaf[&(entry.namespace.clone(), entry.name.clone())].clone();
        }
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        let mut infos: BTreeMap<Vec<String>, NamespaceInfo> = BTreeMap::new();
        for info in namespaces.drain(..) {
            infos.insert(info.path.clone(), info);
        }
        let mut namespaces = identifiers
            .namespace
            .into_iter()
            .map(|(path, id)| {
                let info =
                    infos.remove(&path).unwrap_or_else(|| NamespaceInfo { path, ..NamespaceInfo::default() });
                Namespace { id, info }
            })
            .collect::<Vec<_>>();
        namespaces.sort_by(|a, b| a.id.cmp(&b.id));
        finish(entries, namespaces, redactor, assign_work, bound)
    }
}

/// The tools and namespaces of a built catalog, to add more to them.
impl From<&ToolCatalog> for CatalogBuilder {
    fn from(catalog: &ToolCatalog) -> Self {
        Self {
            entries: catalog.entries.clone(),
            namespaces: catalog.namespaces.iter().map(|n| n.info.clone()).collect(),
        }
    }
}

/// Raw names and aliases that contain a secret.
fn check_names<'a>(
    entries: &[ToolEntry],
    namespaces: impl Iterator<Item = &'a NamespaceInfo>,
    redactor: &Redactor,
) -> Result<(), CatalogError> {
    let secret = |s: &String| redactor.contains_secret(s);
    if entries.iter().any(|e| secret(&e.name) || e.namespace.iter().any(secret)) || { namespaces }
        .any(|n| n.path.iter().chain(&n.aliases).any(secret))
    {
        return Err(CatalogError::Secret);
    }
    Ok(())
}

/// The last checks and cleaning, shared by a fresh build and by [`ToolCatalog::sanitized`]: the
/// final identifiers (what scripts, `api()` and the audit log show) must not hold a secret nor
/// the reserved root, and everything else shown is cleaned.
fn finish(
    mut entries: Vec<ToolEntry>,
    mut namespaces: Vec<Namespace>,
    redactor: &Redactor,
    assign_work: usize,
    bound: bool,
) -> Result<SanitizedCatalog, CatalogError> {
    let ids = entries.iter().map(ToolEntry::id).chain(namespaces.iter().map(|n| n.id.as_str()));
    for id in ids {
        if redactor.contains_secret(id) {
            return Err(CatalogError::Secret);
        }
        // A tool may be called `tools`; a namespace may not, nor may any identifier run through one.
        if id.starts_with("tools.") {
            return Err(CatalogError::Reserved);
        }
    }
    if namespaces.iter().any(|n| n.id == RESERVED_ROOT) {
        return Err(CatalogError::Reserved);
    }
    // Redacted first, then bounded: a cut could leave the start of a secret that was not yet
    // replaced, and the limits then hold for the text that is shown. Entries are in identifier
    // order, so which texts the aggregate budget cuts does not depend on registration order.
    let mut budget = TextBudget { left: MAX_CATALOG_TEXT_BYTES, enabled: bound };
    let clean = |text: &mut String, limit: usize, budget: &mut TextBudget| {
        if let Cow::Owned(redacted) = redactor.redact_str(text) {
            *text = redacted;
        }
        budget.bound(text, limit);
    };
    let schema = |value: &mut Value, budget: &mut TextBudget| {
        bound_depth(value);
        let checked = redactor.redact_value_checked(value).map_err(|_| CatalogError::KeyCollision);
        bound_schema_texts(value, budget);
        checked
    };
    for entry in &mut entries {
        clean(&mut entry.description, MAX_DESCRIPTION_BYTES, &mut budget);
        schema(&mut entry.input_schema, &mut budget)?;
        if let Some(s) = &mut entry.output_schema {
            schema(s, &mut budget)?;
        }
        for sig in &mut entry.overloads {
            clean(&mut sig.description, MAX_DESCRIPTION_BYTES, &mut budget);
            schema(&mut sig.input_schema, &mut budget)?;
            if let Some(s) = &mut sig.output_schema {
                schema(s, &mut budget)?;
            }
        }
    }
    for namespace in &mut namespaces {
        clean(&mut namespace.info.description, MAX_DESCRIPTION_BYTES, &mut budget);
        clean(&mut namespace.info.instructions, MAX_INSTRUCTIONS_BYTES, &mut budget);
    }
    let by_id = entries.iter().enumerate().map(|(i, e)| (e.id.clone(), i)).collect();
    Ok(SanitizedCatalog {
        catalog: ToolCatalog { entries, namespaces, by_id, assign_work },
        redactor: redactor.clone(),
    })
}

/// The root of every identifier in scripts: `tools.mcp.x` is `mcp.x`.
const RESERVED_ROOT: &str = "tools";

fn raw_path(entry: &ToolEntry) -> String {
    entry.namespace.iter().map(String::as_str).chain([entry.name.as_str()]).collect::<Vec<_>>().join(".")
}

/// Identifier of every namespace and tool. Names that are already identifiers keep theirs;
/// others are normalized, and a clash gets `_2`, `_3`, ... in the order of the original names,
/// so the result does not depend on registration order or on which other tools exist.
struct Identifiers {
    namespace: BTreeMap<Vec<String>, String>,
    leaf: BTreeMap<(Vec<String>, String), String>,
    /// Names looked at and identifiers tried; linear in the number of names.
    work: usize,
}

impl Identifiers {
    fn assign(entries: &[ToolEntry], infos: &[NamespaceInfo]) -> Self {
        let mut work = 0usize;
        let mut paths: BTreeSet<Vec<String>> = BTreeSet::new();
        for path in entries.iter().map(|e| &e.namespace).chain(infos.iter().map(|i| &i.path)) {
            for end in 1..=path.len() {
                work += 1;
                paths.insert(path[..end].to_vec());
            }
        }
        // Built-in tools and the namespaces holding them keep their names whatever else is
        // registered: the host dispatches them by that name.
        let mut builtin_paths: BTreeSet<&[String]> = BTreeSet::new();
        let mut leaves: BTreeMap<&[String], Vec<(&str, bool)>> = BTreeMap::new();
        for entry in entries {
            work += 1;
            let builtin = entry.source == Source::Builtin;
            if builtin {
                for end in 1..=entry.namespace.len() {
                    builtin_paths.insert(&entry.namespace[..end]);
                }
            }
            leaves.entry(&entry.namespace).or_default().push((&entry.name, builtin));
        }
        // Each namespace under its parent, grouped once.
        let mut children: BTreeMap<&[String], Vec<(&str, bool)>> = BTreeMap::new();
        for path in &paths {
            work += 1;
            if let Some((last, parent)) = path.split_last() {
                children.entry(parent).or_default().push((last, builtin_paths.contains(path.as_slice())));
            }
        }
        let mut out = Self { namespace: BTreeMap::new(), leaf: BTreeMap::new(), work: 0 };
        let root: Vec<String> = Vec::new();
        // A path sorts after its parent, so a parent's identifier exists when its children come.
        for parent in std::iter::once(&root).chain(paths.iter()) {
            let prefix = out.namespace.get(parent).map_or(String::new(), |id| format!("{id}."));
            // (identifier base, original name, is a tool, is built in)
            let mut candidates: Vec<(String, &str, bool, bool)> = Vec::new();
            for (raw, builtin) in children.get(parent.as_slice()).into_iter().flatten() {
                candidates.push((segment(raw), raw, false, *builtin));
            }
            for (raw, builtin) in leaves.get(parent.as_slice()).into_iter().flatten() {
                candidates.push((segment(raw), raw, true, *builtin));
            }
            work += candidates.len();
            candidates.sort_by_cached_key(|c| (!c.3, changes(c.1, &c.0), c.2, c.1));
            let mut names = Names::default();
            for (base, raw, leaf, _) in candidates {
                let id = format!("{prefix}{}", names.give(base));
                let mut key = parent.clone();
                if leaf {
                    out.leaf.insert((key, raw.to_owned()), id);
                } else {
                    key.push(raw.to_owned());
                    out.namespace.insert(key, id);
                }
            }
            work += names.work;
        }
        out.work = work;
        out
    }
}

/// Members that JavaScript reads by itself: `then` makes a value a promise, `toJSON` says how it is
/// printed. A namespace with one of them could not be awaited or shown, so nothing is called that.
const READ_BY_JAVASCRIPT: [&str; 2] = ["then", "toJSON"];

/// Whether `raw`, whose segment is `base`, cannot be its own identifier.
fn changes(raw: &str, base: &str) -> bool {
    raw != base || READ_BY_JAVASCRIPT.contains(&base)
}

/// The identifiers given at one level, first come first served: a clash gets `_2`, `_3`, ...
///
/// The catalog names everything with it. Whoever needs an order of its own for some namespaces (those of the
/// user before those of a project) names them here first and registers them under the identifiers.
#[derive(Debug, Default)]
pub struct Names {
    taken: BTreeSet<String>,
    next: BTreeMap<String, usize>,
    work: usize,
}

impl Names {
    /// Nothing named later gets `identifier`.
    pub fn reserve(&mut self, identifier: &str) {
        self.taken.insert(identifier.to_owned());
    }

    /// Names all of `raw`, by the rule of the catalog: those that are identifiers first, then the others,
    /// each group in the order of the names.
    pub fn assign<'a>(&mut self, raw: impl IntoIterator<Item = &'a str>) -> Vec<(&'a str, String)> {
        let mut raw: Vec<_> = raw.into_iter().map(|name| (changes(name, &segment(name)), name)).collect();
        raw.sort_unstable();
        raw.into_iter().map(|(_, name)| (name, self.give(segment(name)))).collect()
    }

    fn give(&mut self, base: String) -> String {
        self.work += 1;
        if !READ_BY_JAVASCRIPT.contains(&base.as_str()) && self.taken.insert(base.clone()) {
            return base;
        }
        // Resume where the last clash of this base stopped: names that share a long prefix would
        // otherwise retry every number again and again.
        let n = self.next.entry(base.clone()).or_insert(2);
        loop {
            self.work += 1;
            let numbered = format!("{base}_{n}");
            *n += 1;
            if self.taken.insert(numbered.clone()) {
                return numbered;
            }
        }
    }
}

/// One identifier segment: normalized and cut to [`MAX_SEGMENT_BYTES`] (identifiers are ASCII).
fn segment(raw: &str) -> String {
    let mut id = to_identifier(raw);
    id.truncate(MAX_SEGMENT_BYTES);
    id
}

/// The tools of one task, sorted by identifier. Immutable. May hold secrets in what it shows;
/// what a prompt or a host takes is a [`SanitizedCatalog`].
#[derive(Debug, Clone)]
pub struct ToolCatalog {
    entries: Vec<ToolEntry>,
    namespaces: Vec<Namespace>,
    by_id: BTreeMap<String, usize>,
    assign_work: usize,
}

/// A catalog whose names, identifiers, texts and schemas were checked and cleaned for one set of
/// secrets. Only [`CatalogBuilder::build_with`] and [`ToolCatalog::sanitized`] make one, so
/// whatever renders the prompt prefix, answers `api()` or dispatches calls has been through
/// sanitization. Reads like a [`ToolCatalog`].
///
/// ```compile_fail
/// use ader_tools::{CatalogBuilder, SanitizedCatalog};
/// // `build` makes a plain catalog; a sanitized one cannot be made without a redactor.
/// let _: SanitizedCatalog = CatalogBuilder::new().build().unwrap();
/// ```
#[derive(Debug, Clone)]
pub struct SanitizedCatalog {
    catalog: ToolCatalog,
    redactor: Redactor,
}

static BUILTIN: LazyLock<Arc<ToolCatalog>> = LazyLock::new(|| {
    Arc::new(CatalogBuilder::with_builtins().build().expect("built-in tool names are unique"))
});

static BUILTIN_SANITIZED: LazyLock<Arc<SanitizedCatalog>> = LazyLock::new(|| {
    Arc::new(
        CatalogBuilder::with_builtins()
            .build_with(&Redactor::default())
            .expect("built-in tool names are unique"),
    )
});

fn builtin_entries() -> Vec<ToolEntry> {
    parse_builtins(include_str!("builtins.json"))
}

fn parse_builtins(json: &str) -> Vec<ToolEntry> {
    let schemas: BTreeMap<String, Vec<Signature>> =
        serde_json::from_str(json).expect("built-in tool schemas");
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
    /// This catalog checked and cleaned for `redactor`'s secrets (see
    /// [`CatalogBuilder::build_with`]). Do this once per task, before the prefix is rendered. The
    /// identifiers already assigned are kept, not computed again.
    pub fn sanitized(&self, redactor: &Redactor) -> Result<SanitizedCatalog, CatalogError> {
        check_names(&self.entries, self.namespaces.iter().map(|n| &n.info), redactor)?;
        finish(self.entries.clone(), self.namespaces.clone(), redactor, 0, true)
    }

    /// The catalog of the built-in tools.
    pub fn builtin() -> Arc<Self> {
        Arc::clone(&BUILTIN)
    }

    /// The tools of a task with this configuration: these, and if `allow.net` lists a host, `net.fetch` and
    /// what `exec` then reports of the network.
    /// A function of the catalog and the configuration alone, so the prompt prefix stays one.
    pub fn for_config(self: &Arc<Self>, config: &Config) -> Result<Arc<Self>, CatalogError> {
        if config.allow.net.is_empty() || self.get("net.fetch").is_some() {
            return Ok(Arc::clone(self));
        }
        let mut entries = self.entries.clone();
        entries.extend(parse_builtins(include_str!("net.json")));
        for exec in entries.iter_mut().filter(|e| e.source == Source::Builtin && e.key() == "exec") {
            if let Some(properties) = exec.output_schema.as_mut().and_then(|s| s.get_mut("properties")) {
                properties["net_refused"] = json!({ "type": "array", "items": { "type": "string" } });
            }
        }
        let namespaces = self.namespaces.iter().map(|n| n.info.clone()).collect();
        CatalogBuilder { entries, namespaces }.build().map(Arc::new)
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

    /// Units of work assigning identifiers took when this catalog was built (0 for one made by
    /// [`ToolCatalog::sanitized`], which keeps them). For tests of its complexity.
    #[doc(hidden)]
    pub fn assignment_work(&self) -> usize {
        self.assign_work
    }
}

impl SanitizedCatalog {
    /// The built-in tools, for a task without secrets.
    pub fn builtin() -> Arc<Self> {
        Arc::clone(&BUILTIN_SANITIZED)
    }

    /// The same for a task with this configuration; see [`ToolCatalog::for_config`].
    pub fn builtin_for(config: &Config) -> Arc<Self> {
        if config.allow.net.is_empty() {
            return Self::builtin();
        }
        let catalog =
            ToolCatalog::builtin().for_config(config).and_then(|c| c.sanitized(&Redactor::default()));
        Arc::new(catalog.expect("built-in tool names are unique"))
    }

    /// This catalog with `tools` under `info.path`, in place of what it had there; made for the same
    /// secrets. The identifiers of all other tools stay, as long as the path is known already.
    pub(crate) fn extended(&self, info: NamespaceInfo, tools: Vec<ToolEntry>) -> Result<Self, CatalogError> {
        let mut builder = CatalogBuilder::from(&self.catalog);
        builder.entries.retain(|e| e.namespace != info.path);
        builder.add_namespace(info);
        for tool in tools {
            builder.add_tool(tool);
        }
        builder.build_with(&self.redactor)
    }

    /// Whether this catalog was sanitized for exactly `redactor`'s secrets.
    pub fn is_for(&self, redactor: &Redactor) -> bool {
        self.redactor == *redactor
    }

    /// The declarations of [`ToolCatalog::declarations`], with a last pass over the finished text:
    /// a secret that only appears where pieces meet (two numbers, a key and a value) is
    /// replaced too.
    pub fn declarations(&self, budget: usize) -> String {
        self.redactor.redact_str(&self.catalog.declarations(budget)).into_owned()
    }

    /// The plain catalog, for reading. It does not give back the right to hand it to a host.
    pub fn into_inner(self) -> ToolCatalog {
        self.catalog
    }
}

impl std::ops::Deref for SanitizedCatalog {
    type Target = ToolCatalog;

    fn deref(&self) -> &ToolCatalog {
        &self.catalog
    }
}

impl SanitizedCatalog {
    /// [`ToolCatalog::api`] with a last pass over the finished text, like
    /// [`SanitizedCatalog::declarations`]: redacted, then held to the size limit with the
    /// truncation marker added after, so the answer is at most 64 KiB whatever redaction did.
    pub fn api(&self, args: &[Value]) -> Result<String, ader_engine::HostError> {
        self.api_until(args, &|| false)
    }

    /// [`ToolCatalog::api_until`], finished the same way.
    pub fn api_until(
        &self,
        args: &[Value],
        stop: &dyn Fn() -> bool,
    ) -> Result<String, ader_engine::HostError> {
        let (body, truncated) = self.catalog.api_parts_until(args, stop)?;
        Ok(fit_answer(&self.redactor.redact_str(&body), truncated))
    }
}
