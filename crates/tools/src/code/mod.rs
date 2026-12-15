//! `tools.code.*`: questions about the project's code graph as typed host functions
//! (draht-dev/ader#22). The first backend is the `graph.json` that `draht-tools kg build` writes; a
//! language server can later answer the same three functions.
//!
//! The graph is read, never built: ader does not start `draht-tools`. Each call checks that no
//! file the graph describes has changed since the graph was written and fails with a typed error
//! when one has. What the graph cannot say is derived here from the source (see [`script`]) or
//! reported, never guessed: a result is complete, or the call fails, or the part that is in doubt is
//! listed under `uncertain`, `skipped` or `incomplete`.
//!
//! Only files the project's `allow.read` covers exist here. The graph is cut down to them as it is
//! read, so no result, hint or error can name another path, and a symbol of such a file is unknown.
//! The limits are those of the other host functions: `budget.max_file_kb` for every file read, and
//! `hooks.truncate_kb` for the final, redacted result, which is refused, never cut.

mod graph;
mod script;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Instant, SystemTime};

use ader_config::Config;
use ader_engine::{CallContext, HostError};
use ader_hooks::{open_regular, TruncateField};
use ignore::WalkBuilder;
use serde_json::{json, Map, Value};

use self::graph::{address, FileEdgeKind, Graph, Reference, Symbol};
use self::script::{file_key, is_script, module_key, Import, Reexport, Source as Script};
use crate::args::{Args, Spec};
use crate::fs::{ignore_files_are_safe, FileLimit};
use crate::paths::Sandbox;
use crate::{CatalogBuilder, CatalogError, NamespaceInfo, Source, ToolCatalog, ToolEntry, ToolProvider};

/// Where `draht-tools kg build` writes the graph.
pub const DEFAULT_GRAPH: &str = ".planning/codebase/graph.json";
/// Extensions `draht-tools kg build` indexes (lower case: kg compares the lower-cased extension), for
/// noticing files added since the graph was made.
const INDEXED: [&str; 11] = ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "go", "rs", "py"];
/// Names `draht-tools kg build` skips, at any depth, when the project is not a git checkout (its
/// `KG_IGNORES`; in a checkout git decides instead). Hidden directories are skipped too.
const KG_IGNORES: [&str; 25] = [
    "node_modules",
    ".git",
    "dist",
    "build",
    "out",
    "target",
    ".next",
    ".turbo",
    ".cache",
    "coverage",
    ".nyc_output",
    ".planning",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".idea",
    ".vscode",
    ".DS_Store",
    ".sst",
    ".astro",
    ".svelte-kit",
    "vendor",
    "tmp",
    ".tmp",
];
const MAX_LISTED: usize = 20;

const EXPORTS: Spec = Spec {
    function: "code.exports",
    shape: "{ unused?: boolean, file?: string }",
    known: &["unused", "file"],
};
const REFERENCES: Spec =
    Spec { function: "code.references", shape: "{ symbol: \"file:name\" }", known: &["symbol"] };
const IMPORTERS: Spec = Spec { function: "code.importers", shape: "{ file: string }", known: &["file"] };

fn spec_of(tool: &ToolEntry) -> Option<&'static Spec> {
    match tool.key().as_str() {
        "code.exports" => Some(&EXPORTS),
        "code.references" => Some(&REFERENCES),
        "code.importers" => Some(&IMPORTERS),
        _ => None,
    }
}

/// The graph file of `config`, relative to the project root.
pub fn graph_path(config: &Config) -> &str {
    config.code.graph.as_deref().unwrap_or(DEFAULT_GRAPH)
}

/// Whether there is a graph to answer from. `code.*` is registered only then, so a project
/// without one gets exactly the prompt it would get without this feature.
/// The graph must also be readable under `allow.read`: it holds the paths of the whole project.
pub fn available(project_root: &Path, config: &Config) -> bool {
    let Ok(sandbox) = Sandbox::new(project_root, &config.allow) else { return false };
    let graph = graph_path(config);
    fs::metadata(project_root.join(graph)).is_ok_and(|m| m.is_file()) && sandbox.check_read(graph).is_ok()
}

/// The built-in tools, plus `code.*` when [`available`].
pub fn catalog(project_root: &Path, config: &Config) -> Result<Arc<ToolCatalog>, CatalogError> {
    if !available(project_root, config) {
        return Ok(ToolCatalog::builtin());
    }
    let mut builder = CatalogBuilder::with_builtins();
    register(&mut builder);
    builder.build().map(Arc::new)
}

/// Adds the namespace and the three functions with [`Source::Code`].
pub fn register(builder: &mut CatalogBuilder) {
    let symbol = json!({ "type": "string", "description": "`file:name`, e.g. `src/a.ts:parse`" });
    let reference = json!({
        "properties": {
            "file": { "type": "string" },
            "line": { "type": "number" },
            "kind": { "enum": ["import", "call", "instantiate", "extends", "implements", "re_export"] },
            "from": { "type": "string", "description": "the symbol containing the use, if known" }
        },
        "required": ["file", "line", "kind"]
    });
    let uncertain = json!({
        "type": "array",
        "items": {
            "properties": {
                "file": { "type": "string" },
                "reasons": {
                    "type": "array",
                    "items": { "enum": ["dynamic_import", "namespace_import", "unresolved_import"] }
                },
                "symbols": { "type": "number" }
            },
            "required": ["file", "reasons", "symbols"]
        }
    });
    builder.add_namespace(NamespaceInfo::new(&["code"]).description("Code-graph questions.").instructions(
        "Answers come from the project's code graph (`draht-tools kg build`), one call per whole list. \
         Symbols are addressed `file:name`, never by a bare name. TypeScript and JavaScript only for \
         `exported`. Only files under the readable paths exist for these functions. A failed call throws \
         CodeError with `code` (`graph_missing`, `graph_stale`, `graph_invalid`, `unknown_file`, \
         `unknown_symbol`, `bad_symbol`, `ambiguous_symbol`, `unsupported`, `source_unreadable`) and `hint`. \
         A result over hooks.truncate_kb, or a file over budget.max_file_kb, throws a Violation; its hint says \
         how to ask for less.",
    ));
    builder.add_tool(
        ToolEntry::new(&["code"], "exports", Source::Code)
            .description(
                "Exported symbols of TS/JS files with whether another file uses them. unused: true lists \
                 only those no other file imports, calls or re-exports; false only the used ones. \
                 `uncertain` names files imported as a whole module (`import * as`, require, import()) or \
                 through an import the scan cannot resolve: their unreferenced exports are not listed as unused. `skipped` counts files whose \
                 exports cannot be derived (other languages, CommonJS).",
            )
            .input_schema(json!({
                "properties": {
                    "unused": { "type": "boolean" },
                    "file": { "type": "string", "description": "one file, or a directory" }
                }
            }))
            .output_schema(json!({
                "properties": {
                    "exports": {
                        "type": "array",
                        "items": {
                            "properties": {
                                "symbol": symbol,
                                "kind": { "type": "string" },
                                "line": { "type": "number" },
                                "status": { "enum": ["used", "unused", "uncertain"] }
                            },
                            "required": ["symbol", "kind", "line", "status"]
                        }
                    },
                    "uncertain": uncertain,
                    "skipped": {
                        "type": "array",
                        "items": {
                            "properties": {
                                "reason": { "enum": ["language", "commonjs"] },
                                "files": { "type": "number" },
                                "examples": { "type": "array", "items": { "type": "string" } }
                            },
                            "required": ["reason", "files", "examples"]
                        }
                    }
                },
                "required": ["exports", "uncertain", "skipped"]
            })),
    );
    builder.add_tool(
        ToolEntry::new(&["code"], "references", Source::Code)
            .description(
                "Every use of one symbol: imports, calls, instantiations, subclasses, and re-exports \
                 followed through barrels. `uncertain` lists files that import the symbol's file as a whole \
                 module and so may use it unseen. `incomplete` is not empty when the graph keeps one call per \
                 calling function, so `references` may lack further calls in the same function.",
            )
            .input_schema(json!({
                "properties": { "symbol": symbol },
                "required": ["symbol"]
            }))
            .output_schema(json!({
                "properties": {
                    "symbol": { "type": "string" },
                    "kind": { "type": "string" },
                    "line": { "type": "number" },
                    "exported": { "type": "boolean" },
                    "references": { "type": "array", "items": reference },
                    "incomplete": {
                        "type": "array",
                        "description": "why `references` may lack uses; empty when it is whole",
                        "items": { "enum": ["repeated_calls"] }
                    },
                    "uncertain": {
                        "type": "array",
                        "items": {
                            "properties": { "file": { "type": "string" }, "reason": { "type": "string" } },
                            "required": ["file", "reason"]
                        }
                    }
                },
                "required": ["symbol", "kind", "line", "references", "incomplete", "uncertain"]
            })),
    );
    builder.add_tool(
        ToolEntry::new(&["code"], "importers", Source::Code)
            .description("The files that import, re-export or dynamically import one file.")
            .input_schema(json!({
                "properties": { "file": { "type": "string" } },
                "required": ["file"]
            }))
            .output_schema(json!({
                "properties": {
                    "file": { "type": "string" },
                    "importers": {
                        "type": "array",
                        "items": {
                            "properties": {
                                "file": { "type": "string" },
                                "line": { "type": "number" },
                                "kind": { "enum": ["import", "re_export", "dynamic_import"] }
                            },
                            "required": ["file", "line", "kind"]
                        }
                    }
                },
                "required": ["file", "importers"]
            })),
    );
}

fn error(code: &str, message: String, hint: &str) -> HostError {
    let mut err = HostError::new(message);
    err.name = "CodeError".into();
    err.fields.insert("code".into(), code.into());
    err.fields.insert("hint".into(), hint.into());
    err
}

fn listed(items: &[String]) -> String {
    let shown: Vec<_> = items.iter().take(MAX_LISTED).map(String::as_str).collect();
    let more = if items.len() > MAX_LISTED { ", ..." } else { "" };
    format!("{}{more}", shown.join(", "))
}

/// How a file imports another that the graph does not record, found in the sources.
enum Use {
    Import(Import),
    Reexport(Reexport),
    /// `import * as`, `require()`, `export * as`: any export may be used.
    Whole,
}

/// What the sources of all files say about who imports whom, by the key of the imported module (see
/// [`module_key`]). The graph keeps one edge per pair of files and none for default bindings, so
/// this is where those are found.
#[derive(Default)]
struct Index {
    by_target: BTreeMap<String, Vec<(String, Use)>>,
    /// Files with a statement naming a package or alias, which cannot be tied to a file.
    unresolved: BTreeSet<String>,
}

impl Index {
    fn uses_of<'a>(&'a self, file: &'a str) -> impl Iterator<Item = &'a (String, Use)> {
        self.by_target
            .get(&file_key(file))
            .into_iter()
            .flatten()
            .filter(move |(importer, _)| importer != file)
    }

    /// Files that re-export something of `file`, directly or through other barrels.
    fn barrels(&self, file: &str) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        let mut work = vec![file.to_owned()];
        while let Some(current) = work.pop() {
            for (importer, usage) in self.uses_of(&current) {
                if matches!(usage, Use::Reexport(_)) && importer != file && found.insert(importer.clone()) {
                    work.push(importer.clone());
                }
            }
        }
        found
    }
}

/// A parsed graph with the sources read so far. The sources are as old as the graph: the
/// freshness check fails the call before they would be used otherwise.
struct Loaded {
    stamp: (u64, SystemTime),
    graph: Graph,
    sources: Mutex<HashMap<String, Arc<Script>>>,
    index: Mutex<Option<Arc<Index>>>,
}

pub struct CodeProvider {
    sandbox: Sandbox,
    graph_path: String,
    limit: FileLimit,
    loaded: Mutex<Option<Arc<Loaded>>>,
}

fn stopped() -> HostError {
    HostError::new("code: stopped at the script's time limit or cancelled")
}

fn alive(ctx: &CallContext<'_>, n: usize) -> Result<(), HostError> {
    if n.is_multiple_of(256) && (ctx.cancel.load(Ordering::Relaxed) || Instant::now() >= ctx.deadline) {
        return Err(stopped());
    }
    Ok(())
}

impl CodeProvider {
    pub fn new(project_root: &Path, config: &Config) -> std::io::Result<Self> {
        Ok(Self {
            sandbox: Sandbox::new(project_root, &config.allow)?,
            graph_path: graph_path(config).to_owned(),
            limit: FileLimit { kb: config.budget.max_file_kb },
            loaded: Mutex::new(None),
        })
    }

    /// The same violation `fs.read` raises for a file over `budget.max_file_kb`.
    fn too_big(&self, rel: &str, bytes: u64) -> HostError {
        self.limit.violation(
            bytes,
            format!("`{rel}` is {bytes} bytes, over the limit of {} KB per read", self.limit.kb),
            "Raise `budget.max_file_kb` in ader.toml, or read the file in parts with tools.fs.read."
                .to_owned(),
        )
    }

    /// The bytes and modification time of `rel`, which must be a readable regular file within the budget.
    /// `unreadable` makes the error for anything else.
    fn read_bounded(
        &self,
        rel: &str,
        unreadable: &dyn Fn(String) -> HostError,
    ) -> Result<(Vec<u8>, SystemTime), HostError> {
        let path = self.sandbox.check_read(rel)?;
        let file =
            open_regular(OpenOptions::new().read(true), &path).map_err(|e| unreadable(e.to_string()))?;
        let meta = file.metadata().map_err(|e| unreadable(e.to_string()))?;
        let modified = meta.modified().map_err(|e| unreadable(e.to_string()))?;
        if meta.len() > self.limit.bytes() {
            return Err(self.too_big(rel, meta.len()));
        }
        let mut bytes = Vec::new();
        file.take(self.limit.bytes() + 1).read_to_end(&mut bytes).map_err(|e| unreadable(e.to_string()))?;
        if bytes.len() as u64 > self.limit.bytes() {
            return Err(self.too_big(rel, bytes.len() as u64));
        }
        Ok((bytes, modified))
    }

    fn graph_missing(&self) -> HostError {
        error(
            "graph_missing",
            format!("there is no code graph at `{}`", self.graph_path),
            "Run `draht-tools kg build` in the project root, then call again.",
        )
    }

    fn load(&self) -> Result<Arc<Loaded>, HostError> {
        if fs::metadata(self.sandbox.root().join(&self.graph_path)).is_err() {
            return Err(self.graph_missing());
        }
        let path = self.sandbox.check_read(&self.graph_path)?;
        let meta = fs::metadata(&path).map_err(|_| self.graph_missing())?;
        let stamp = (meta.len(), meta.modified().map_err(|_| self.graph_missing())?);
        let mut slot = self.loaded.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(loaded) = slot.as_ref().filter(|l| l.stamp == stamp) {
            return Ok(Arc::clone(loaded));
        }
        let invalid = |why: String| {
            error(
                "graph_invalid",
                format!("`{}` is not a usable code graph: {why}", self.graph_path),
                "Rebuild it with `draht-tools kg build`.",
            )
        };
        let (bytes, modified) = self.read_bounded(&self.graph_path, &invalid)?;
        let graph =
            Graph::parse(&bytes, &mut |file| self.sandbox.check_read(file).is_ok()).map_err(invalid)?;
        let loaded = Arc::new(Loaded {
            // The stamp of the bytes that were parsed, not of the earlier stat: the file may have changed between.
            stamp: (bytes.len() as u64, modified),
            graph,
            sources: Mutex::default(),
            index: Mutex::new(None),
        });
        *slot = Some(Arc::clone(&loaded));
        Ok(loaded)
    }

    /// Whether `draht-tools kg build` would index `rel`, which is not in the graph. Its rules, from
    /// `draht-kg.cjs`: in a git checkout (a `.git` in the root) git's own list decides, so hidden
    /// directories and `dist` count, `.gitignore` files apply and `.ignore` files do not; elsewhere a
    /// directory walk skips hidden directories and the names in [`KG_IGNORES`] and honours no ignore file.
    /// Never `node_modules` or `.git`. A file tracked by git although it is ignored is not seen.
    fn walker(&self) -> (WalkBuilder, bool) {
        let root = self.sandbox.root();
        let git = root.join(".git").exists();
        let mut builder = WalkBuilder::new(root);
        builder
            .hidden(false)
            .parents(false)
            .git_global(false)
            .require_git(false)
            .ignore(false)
            .git_ignore(git)
            .git_exclude(git);
        (builder, git)
    }

    /// Fails when a file the graph describes is gone or changed after the graph was written, or a
    /// source file of a kind the graph indexes was added after it. Only files the call may see count.
    fn check_fresh(&self, loaded: &Loaded, ctx: &CallContext<'_>) -> Result<(), HostError> {
        let written = loaded.stamp.1;
        let root = self.sandbox.root();
        let mut stale: Vec<String> = Vec::new();
        for (n, file) in loaded.graph.files.iter().enumerate() {
            alive(ctx, n)?;
            match fs::metadata(root.join(file)).and_then(|m| m.modified()) {
                Ok(modified) if modified <= written => {}
                Ok(_) => stale.push(format!("`{file}` changed")),
                Err(_) => stale.push(format!("`{file}` is gone")),
            }
        }
        let (mut builder, git) = self.walker();
        let unsafe_dirs = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&unsafe_dirs);
        builder.filter_entry(move |e| {
            if e.depth() == 0 {
                return true;
            }
            let name = e.file_name().to_string_lossy();
            let is_dir = e.file_type().is_some_and(|t| t.is_dir());
            if name == "node_modules" || name == ".git" {
                return false;
            }
            if !git && (KG_IGNORES.contains(&&*name) || (is_dir && name.starts_with('.'))) {
                return false;
            }
            // The crate would read an ignore file that is a link, perhaps to a file outside the project.
            if git && is_dir && !ignore_files_are_safe(e.path()) {
                if let Ok(mut dirs) = record.lock() {
                    dirs.push(e.path().to_path_buf());
                }
                return false;
            }
            true
        });
        if git && !ignore_files_are_safe(root) {
            // The root's own ignore files cannot be applied safely, so none are: more files count as new.
            builder.git_ignore(false).git_exclude(false);
        }
        for (n, entry) in builder.build().flatten().enumerate() {
            alive(ctx, n)?;
            let path = entry.path();
            let indexed = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| INDEXED.contains(&e.to_ascii_lowercase().as_str()));
            if !indexed {
                continue;
            }
            // Git lists a link to a file as a file; the plain walk does not.
            let metadata = if git { fs::metadata(path).ok() } else { entry.metadata().ok() };
            let Some(metadata) = metadata.filter(|m| m.is_file()) else { continue };
            let Ok(rel) = path.strip_prefix(root) else { continue };
            let rel = rel.to_string_lossy();
            if !loaded.graph.files.contains(&*rel)
                && metadata.modified().is_ok_and(|m| m > written)
                && self.sandbox.check_read(&rel).is_ok()
            {
                stale.push(format!("`{rel}` was added"));
            }
        }
        let skipped = unsafe_dirs.lock().map(|d| d.clone()).unwrap_or_default();
        for dir in skipped {
            if let Some(rel) = dir.strip_prefix(root).ok().map(|r| r.to_string_lossy().into_owned()) {
                if self.sandbox.check_read(&rel).is_ok() {
                    stale.push(format!(
                        "`{rel}` cannot be checked: an ignore file in it is not a regular file"
                    ));
                }
            }
        }
        if stale.is_empty() {
            return Ok(());
        }
        Err(error(
            "graph_stale",
            format!("the code graph `{}` is out of date: {}", self.graph_path, listed(&stale)),
            "Run `draht-tools kg build` in the project root (exec, if it is allowed), then call again; \
             or read the files directly.",
        ))
    }

    fn source(&self, loaded: &Loaded, file: &str) -> Result<Arc<Script>, HostError> {
        if let Some(found) = loaded.sources.lock().unwrap_or_else(PoisonError::into_inner).get(file) {
            return Ok(Arc::clone(found));
        }
        let unreadable = |why: String| {
            error(
                "source_unreadable",
                format!("cannot read the source file `{file}`: {why}"),
                "Check that it exists and is readable, or rebuild the graph.",
            )
        };
        let (bytes, _) = self.read_bounded(file, &unreadable)?;
        let parsed = Arc::new(Script::parse(&String::from_utf8_lossy(&bytes)));
        loaded
            .sources
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(file.to_owned(), Arc::clone(&parsed));
        Ok(parsed)
    }

    /// The index over every script file of the graph, built once per graph.
    fn index(&self, loaded: &Loaded, ctx: &CallContext<'_>) -> Result<Arc<Index>, HostError> {
        if let Some(index) = loaded.index.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            return Ok(Arc::clone(index));
        }
        let mut index = Index::default();
        for (n, file) in loaded.graph.files.iter().filter(|f| is_script(f)).enumerate() {
            alive(ctx, n)?;
            let source = self.source(loaded, file)?;
            let mut add = |spec: &str, usage: Use| {
                if let Some(key) = module_key(file, spec) {
                    index.by_target.entry(key).or_default().push((file.clone(), usage));
                }
            };
            for import in &source.imports {
                add(&import.spec, Use::Import(import.clone()));
            }
            for reexport in &source.reexports {
                add(&reexport.spec, Use::Reexport(reexport.clone()));
            }
            for spec in &source.whole_module {
                add(spec, Use::Whole);
            }
            if source.unresolvable_specifiers() {
                index.unresolved.insert(file.clone());
            }
        }
        let index = Arc::new(index);
        *loaded.index.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&index));
        Ok(index)
    }

    /// Importers of `file`, or of a barrel that re-exports it, that may use any of its exports without a
    /// trace in the graph, with why.
    fn opaque_importers(
        &self,
        loaded: &Loaded,
        index: &Index,
        file: &str,
    ) -> BTreeMap<String, BTreeSet<&'static str>> {
        let mut found: BTreeMap<String, BTreeSet<&'static str>> = BTreeMap::new();
        let mut targets = index.barrels(file);
        targets.insert(file.to_owned());
        for target in &targets {
            let edges = loaded.graph.file_in.get(target).into_iter().flatten().filter(|e| e.file != *target);
            for edge in edges {
                if edge.kind == FileEdgeKind::DynamicImport {
                    found.entry(edge.file.clone()).or_default().insert("dynamic_import");
                } else if index.unresolved.contains(&edge.file)
                    && !index.uses_of(target).any(|(importer, _)| *importer == edge.file)
                {
                    // The graph says this file imports the target; no statement of it names the target
                    // by a path, so one that names a package or alias may be the one.
                    found.entry(edge.file.clone()).or_default().insert("unresolved_import");
                }
            }
            for (importer, usage) in index.uses_of(target) {
                if matches!(usage, Use::Whole) {
                    found.entry(importer.clone()).or_default().insert("namespace_import");
                }
            }
        }
        found
    }

    /// Imports of the default export of `file`: the graph has no edge for a default binding.
    fn default_imports(&self, index: &Index, file: &str) -> Vec<Reference> {
        index
            .uses_of(file)
            .filter_map(|(importer, usage)| match usage {
                Use::Import(import) if import.imports_default() => {
                    Some(Reference { file: importer.clone(), line: import.line, kind: "import", from: None })
                }
                _ => None,
            })
            .collect()
    }

    /// The re-exports of `names` of `file`, followed through barrels. A barrel is followed once for
    /// each set of names it receives, so a cycle of aliases ends but each way round it is walked.
    fn reexports(index: &Index, file: &str, names: &BTreeSet<String>) -> Vec<Reference> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        let mut work = vec![(file.to_owned(), names.clone())];
        while let Some((current, names)) = work.pop() {
            if names.is_empty() || !seen.insert((current.clone(), names.clone())) {
                continue;
            }
            for (barrel, usage) in index.uses_of(&current) {
                let Use::Reexport(clause) = usage else { continue };
                let passed: BTreeSet<String> = if clause.star {
                    // `export *` never passes the default export.
                    names.iter().filter(|n| *n != "default").cloned().collect()
                } else {
                    clause
                        .names
                        .iter()
                        .filter(|(imported, _)| names.contains(imported))
                        .map(|(_, exported)| exported.clone())
                        .collect()
                };
                if !passed.is_empty() {
                    out.push(Reference {
                        file: barrel.clone(),
                        line: clause.line,
                        kind: "re_export",
                        from: None,
                    });
                    work.push((barrel.clone(), passed));
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// The names the declarations of `nodes` are exported under; empty when not exported.
    fn export_names(&self, loaded: &Loaded, nodes: &[usize]) -> Result<BTreeSet<String>, HostError> {
        let mut names = BTreeSet::new();
        for &at in nodes {
            let symbol = &loaded.graph.symbols[at];
            let source = self.source(loaded, &symbol.file)?;
            if source.is_default_line(symbol.line) {
                names.insert("default".to_owned());
            } else if source.exports_line(symbol.line) {
                names.insert(symbol.name.clone());
            }
            names.extend(source.local_aliases(&symbol.name).map(str::to_owned));
        }
        Ok(names)
    }

    /// Every use of the symbol at `nodes` outside its file that the graph and the sources show.
    fn uses(
        &self,
        loaded: &Loaded,
        index: &Index,
        file: &str,
        nodes: &[usize],
        names: &BTreeSet<String>,
    ) -> Vec<Reference> {
        let mut found: Vec<Reference> = nodes
            .iter()
            .flat_map(|n| loaded.graph.incoming[*n].iter().filter(|r| r.file != file).cloned())
            .collect();
        if names.contains("default") {
            found.extend(self.default_imports(index, file));
        }
        found.extend(Self::reexports(index, file, names));
        found
    }

    fn exports(
        &self,
        loaded: &Loaded,
        index: &Index,
        unused: Option<bool>,
        file: Option<String>,
    ) -> Result<Value, HostError> {
        let graph = &loaded.graph;
        let selected = self.select_files(graph, file.as_deref())?;
        let single = file.is_some() && selected.len() == 1 && graph.files.contains(&selected[0]);
        let mut entries: Vec<(String, u32, Value)> = Vec::new();
        let mut uncertain: BTreeMap<String, (BTreeSet<&'static str>, usize)> = BTreeMap::new();
        let mut skipped: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for file in &selected {
            let reason = if !is_script(file) {
                Some("language")
            } else if self.source(loaded, file)?.commonjs {
                Some("commonjs")
            } else {
                None
            };
            if let Some(reason) = reason {
                if single {
                    return Err(error(
                        "unsupported",
                        format!(
                            "exports of `{file}` cannot be derived: {}",
                            if reason == "language" {
                                "only TypeScript and JavaScript files are supported"
                            } else {
                                "it uses CommonJS exports"
                            }
                        ),
                        "Use code.references for one symbol of it, or read the file.",
                    ));
                }
                skipped.entry(reason).or_default().push(file.clone());
                continue;
            }
            let mut groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
            for &at in graph.by_file.get(file).into_iter().flatten() {
                groups.entry(graph.symbols[at].name.as_str()).or_default().push(at);
            }
            let mut opaque: Option<BTreeMap<String, BTreeSet<&'static str>>> = None;
            for (name, nodes) in groups {
                let names = self.export_names(loaded, &nodes)?;
                if names.is_empty() {
                    continue;
                }
                let first = &graph.symbols[nodes[0]];
                let line = nodes.iter().map(|n| graph.symbols[*n].line).min().unwrap_or(first.line);
                let status = if !self.uses(loaded, index, file, &nodes, &names).is_empty() {
                    "used"
                } else {
                    let opaque = opaque.get_or_insert_with(|| self.opaque_importers(loaded, index, file));
                    let reasons: BTreeSet<&'static str> = opaque.values().flatten().copied().collect();
                    if reasons.is_empty() {
                        "unused"
                    } else {
                        let slot = uncertain.entry(file.clone()).or_default();
                        slot.0.extend(reasons);
                        slot.1 += 1;
                        "uncertain"
                    }
                };
                let wanted = match unused {
                    Some(true) => status == "unused",
                    Some(false) => status == "used",
                    None => true,
                };
                if wanted {
                    entries.push((
                        file.clone(),
                        line,
                        json!({ "symbol": address(file, name), "kind": first.kind, "line": line, "status": status }),
                    ));
                }
            }
        }
        entries.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        Ok(json!({
            "exports": entries.into_iter().map(|e| e.2).collect::<Vec<_>>(),
            "uncertain": uncertain
                .into_iter()
                .map(|(file, (reasons, symbols))| json!({ "file": file, "reasons": reasons, "symbols": symbols }))
                .collect::<Vec<_>>(),
            "skipped": skipped
                .into_iter()
                .map(|(reason, files)| json!({
                    "reason": reason,
                    "files": files.len(),
                    "examples": files.iter().take(3).collect::<Vec<_>>(),
                }))
                .collect::<Vec<_>>(),
        }))
    }

    /// `file` as one file, or as a directory; all files when absent.
    fn select_files(&self, graph: &Graph, file: Option<&str>) -> Result<Vec<String>, HostError> {
        let Some(raw) = file else { return Ok(graph.files.iter().cloned().collect()) };
        let wanted = raw.trim_start_matches("./").trim_end_matches('/');
        if graph.files.contains(wanted) {
            return Ok(vec![wanted.to_owned()]);
        }
        let prefix = format!("{wanted}/");
        let under: Vec<String> = graph.files.iter().filter(|f| f.starts_with(&prefix)).cloned().collect();
        if under.is_empty() {
            Err(unknown_file(graph, raw))
        } else {
            Ok(under)
        }
    }

    fn references(&self, loaded: &Loaded, index: &Index, raw: &str) -> Result<Value, HostError> {
        let graph = &loaded.graph;
        let Some((file, name)) = raw.rsplit_once(':').filter(|(f, n)| !f.is_empty() && !n.is_empty()) else {
            return Err(match graph.named(raw).as_slice() {
                [] => error(
                    "bad_symbol",
                    format!("`{raw}` is not `file:name`"),
                    "Pass `file:name`, e.g. `src/a.ts:parse`.",
                ),
                [one] => error(
                    "bad_symbol",
                    format!("`{raw}` is not `file:name`"),
                    &format!("Pass `file:name`; `{raw}` is declared as: {one}."),
                ),
                many => error(
                    "ambiguous_symbol",
                    format!("`{raw}` is declared in {} files: {}", many.len(), listed(many)),
                    &format!("Pass the one you mean as `file:name`: {}.", listed(many)),
                ),
            });
        };
        let file = file.trim_start_matches("./");
        let nodes = graph.lookup(&address(file, name));
        let Some(&first) = nodes.first() else {
            let hint = match graph.named(name).as_slice() {
                [] => {
                    "Symbols are `file:name` of a top-level declaration; code.exports lists them.".to_owned()
                }
                found => format!("`{name}` is declared as: {}.", listed(found)),
            };
            return Err(error("unknown_symbol", format!("no symbol `{file}:{name}` in the graph"), &hint));
        };
        let symbol: &Symbol = &graph.symbols[first];
        // One name declared twice in a script file is an overload or a merged declaration: one symbol.
        // Elsewhere (a Go method per receiver) the nodes are different things the address cannot tell apart.
        if nodes.len() > 1 && !is_script(file) {
            let lines: Vec<String> = nodes.iter().map(|n| graph.symbols[*n].line.to_string()).collect();
            return Err(error(
                "ambiguous_symbol",
                format!(
                    "`{file}:{name}` names {} different declarations (lines {})",
                    nodes.len(),
                    lines.join(", ")
                ),
                "The graph cannot tell them apart by address; read the file.",
            ));
        }
        let mut references: Vec<Reference> =
            nodes.iter().flat_map(|n| graph.incoming[*n].iter().cloned()).collect();
        let mut exported = None;
        if is_script(file) {
            let names = self.export_names(loaded, nodes)?;
            exported = Some(!names.is_empty());
            if names.contains("default") {
                references.extend(self.default_imports(index, file));
            }
            references.extend(Self::reexports(index, file, &names));
        }
        references.sort();
        references.dedup();
        let uncertain: Vec<Value> = if exported == Some(false) {
            Vec::new()
        } else {
            self.opaque_importers(loaded, index, file)
                .into_iter()
                .flat_map(|(f, reasons)| reasons.into_iter().map(move |r| json!({ "file": f, "reason": r })))
                .collect()
        };
        // The graph keeps one call, and one instantiation, per calling function.
        let incomplete: &[&str] = if references.iter().any(|r| r.kind == "call" || r.kind == "instantiate") {
            &["repeated_calls"]
        } else {
            &[]
        };
        let mut result = json!({
            "symbol": address(file, name),
            "kind": symbol.kind,
            "line": nodes.iter().map(|n| graph.symbols[*n].line).min().unwrap_or(symbol.line),
            "references": references
                .iter()
                .map(|r| {
                    let mut item = json!({ "file": r.file, "line": r.line, "kind": r.kind });
                    if let Some(from) = &r.from {
                        item["from"] = from.clone().into();
                    }
                    item
                })
                .collect::<Vec<_>>(),
            "incomplete": incomplete,
            "uncertain": uncertain,
        });
        if let Some(exported) = exported {
            result["exported"] = exported.into();
        }
        Ok(result)
    }

    fn importers(&self, loaded: &Loaded, raw: &str) -> Result<Value, HostError> {
        let graph = &loaded.graph;
        let file = raw.trim_start_matches("./");
        if !graph.files.contains(file) {
            return Err(unknown_file(graph, raw));
        }
        let importers: Vec<Value> = graph
            .file_in
            .get(file)
            .into_iter()
            .flatten()
            .filter(|e| e.file != file)
            .map(|e| json!({ "file": e.file, "line": e.line, "kind": e.kind.name() }))
            .collect();
        Ok(json!({ "file": file, "importers": importers }))
    }
}

fn unknown_file(graph: &Graph, raw: &str) -> HostError {
    let base = raw.trim_end_matches('/').rsplit('/').next().unwrap_or(raw);
    let similar: Vec<String> = graph.files_named(base).into_iter().map(str::to_owned).collect();
    let hint = if similar.is_empty() {
        "Files are project-relative paths as the graph has them, e.g. `src/a.ts`.".to_owned()
    } else {
        format!("Did you mean: {}?", listed(&similar))
    };
    error("unknown_file", format!("`{raw}` is not a file in the graph"), &hint)
}

/// The arguments the audit log keeps: the keys the function knows, a string cut to its byte count when
/// long. Nothing is cut in the middle, so the log's redaction sees every secret whole.
fn audit_args(spec: &Spec, args: &Value) -> Value {
    const MAX_CHARS: usize = 200;
    let Some(map) = args.as_object() else { return Value::Null };
    let mut out = Map::new();
    for key in spec.known {
        match map.get(*key) {
            Some(Value::String(s)) if s.chars().count() <= MAX_CHARS => {
                out.insert((*key).to_owned(), s.clone().into());
            }
            Some(Value::String(s)) => {
                out.insert(format!("{key}_bytes"), s.len().into());
            }
            Some(value @ (Value::Bool(_) | Value::Number(_))) => {
                out.insert((*key).to_owned(), value.clone());
            }
            _ => {}
        }
    }
    Value::Object(out)
}

impl ToolProvider for CodeProvider {
    fn policy(&self, tool: &ToolEntry, args: &Value) -> Result<(), HostError> {
        let spec =
            spec_of(tool).ok_or_else(|| HostError::new(format!("`{}` is not a code function", tool.id())))?;
        let a = Args::parse(spec, args)?;
        match spec.function {
            "code.exports" => {
                a.opt_bool("unused")?;
                a.opt_string("file")?;
            }
            "code.references" => {
                a.string("symbol")?;
            }
            _ => {
                a.string("file")?;
            }
        }
        Ok(())
    }

    /// The graph is a file read like any other: over `budget.max_file_kb` it is refused.
    fn budget(&self, _tool: &ToolEntry, _args: &Value) -> Result<(), HostError> {
        match fs::metadata(self.sandbox.root().join(&self.graph_path)) {
            Ok(meta) if meta.is_file() && meta.len() > self.limit.bytes() => {
                Err(self.too_big(&self.graph_path, meta.len()))
            }
            _ => Ok(()),
        }
    }

    fn log_args(&self, tool: &ToolEntry, args: &Value) -> Value {
        spec_of(tool).map_or(Value::Null, |spec| audit_args(spec, args))
    }

    // A result that does not fit is refused after redaction, so no field is ever cut.
    fn truncate(&self, _tool: &ToolEntry) -> &'static [TruncateField<'static>] {
        &[]
    }

    fn refuse_over_limit(&self, tool: &ToolEntry) -> Option<&'static str> {
        Some(match spec_of(tool)?.function {
            "code.exports" => {
                "Narrow the query: pass `file` (one file or a directory) and call once per part."
            }
            "code.references" => {
                "The symbol has more references than one result may hold; raise `hooks.truncate_kb`, or take \
                 the files from code.importers and read the ones you need."
            }
            _ => "The file has more importers than one result may hold; raise `hooks.truncate_kb`.",
        })
    }

    fn call(&self, tool: &ToolEntry, args: &Value, ctx: &CallContext<'_>) -> Result<Value, HostError> {
        let spec =
            spec_of(tool).ok_or_else(|| HostError::new(format!("`{}` is not a code function", tool.id())))?;
        let a = Args::parse(spec, args)?;
        let loaded = self.load()?;
        self.check_fresh(&loaded, ctx)?;
        match spec.function {
            "code.exports" => {
                let index = self.index(&loaded, ctx)?;
                self.exports(&loaded, &index, a.opt_bool("unused")?, a.opt_string("file")?)
            }
            "code.references" => {
                let index = self.index(&loaded, ctx)?;
                self.references(&loaded, &index, &a.string("symbol")?)
            }
            _ => self.importers(&loaded, &a.string("file")?),
        }
    }
}
