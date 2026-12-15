//! `tools.code.*`: questions about the project's code graph as typed host functions
//! (draht-dev/ader#22). The first backend is the `graph.json` that `draht-tools kg build` writes; a
//! language server can later answer the same three functions.
//!
//! The graph is read, never built: ader does not start `draht-tools`. Each call checks that no
//! file the graph describes has changed since the graph was written and fails with a typed error
//! when one has. What the graph cannot say is derived here from the source (see [`script`]) or
//! reported, never guessed: a result is complete, or the call fails, or the part that is in doubt is
//! listed under `uncertain` or `skipped`.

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
use ader_hooks::{open_regular, TruncateField, Violation, ViolationKind};
use ignore::WalkBuilder;
use serde_json::{json, Value};

use self::graph::{address, FileEdgeKind, Graph, Reference, Symbol};
use self::script::{file_key, is_script, module_key, Source as Script};
use crate::args::{log_args, Args, Spec};
use crate::fs::ignore_files_are_safe;
use crate::paths::Sandbox;
use crate::{CatalogBuilder, CatalogError, NamespaceInfo, Source, ToolCatalog, ToolEntry, ToolProvider};

/// Where `draht-tools kg build` writes the graph.
pub const DEFAULT_GRAPH: &str = ".planning/codebase/graph.json";
/// A graph file larger than this is refused instead of read.
const MAX_GRAPH_BYTES: u64 = 256 * 1024 * 1024;
/// Extensions `draht-tools kg build` indexes, for noticing files added since the graph was made.
const INDEXED: [&str; 11] = ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "go", "rs", "py"];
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
pub fn available(project_root: &Path, config: &Config) -> bool {
    fs::metadata(project_root.join(graph_path(config))).is_ok_and(|m| m.is_file())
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
                "reasons": { "type": "array", "items": { "enum": ["dynamic_import", "namespace_import"] } },
                "symbols": { "type": "number" }
            },
            "required": ["file", "reasons", "symbols"]
        }
    });
    builder.add_namespace(NamespaceInfo::new(&["code"]).description("Code-graph questions.").instructions(
        "Answers come from the project's code graph (`draht-tools kg build`), one call per whole list. \
         Symbols are addressed `file:name`, never by a bare name. TypeScript and JavaScript only for \
         `exported`. A failed call throws CodeError with `code` (`graph_missing`, `graph_stale`, `graph_invalid`, \
         `unknown_file`, `unknown_symbol`, `bad_symbol`, `ambiguous_symbol`, `unsupported`, \
         `source_unreadable`) and `hint`; a list too large for hooks.truncate_kb throws a Violation: \
         pass `file` (a file or a directory) to narrow it.",
    ));
    builder.add_tool(
        ToolEntry::new(&["code"], "exports", Source::Code)
            .description(
                "Exported symbols of TS/JS files with whether another file uses them. unused: true lists \
                 only those no other file imports, calls or re-exports; false only the used ones. \
                 `uncertain` names files imported as a whole module (`import * as`, require, import()): \
                 their unreferenced exports are not listed as unused. `skipped` counts files whose \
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
                 module and so may use it unseen.",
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
                    "uncertain": {
                        "type": "array",
                        "items": {
                            "properties": { "file": { "type": "string" }, "reason": { "type": "string" } },
                            "required": ["file", "reason"]
                        }
                    }
                },
                "required": ["symbol", "kind", "line", "references", "uncertain"]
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

/// A parsed graph with the sources read so far. The sources are as old as the graph: the
/// freshness check fails the call before they would be used otherwise.
struct Loaded {
    stamp: (u64, SystemTime),
    graph: Graph,
    sources: Mutex<HashMap<String, Arc<Script>>>,
}

pub struct CodeProvider {
    sandbox: Sandbox,
    graph_path: String,
    /// `hooks.truncate_kb` in bytes: a result above it is refused, not cut.
    max_result_bytes: usize,
    max_file_bytes: u64,
    loaded: Mutex<Option<Arc<Loaded>>>,
}

impl CodeProvider {
    pub fn new(project_root: &Path, config: &Config) -> std::io::Result<Self> {
        Ok(Self {
            sandbox: Sandbox::new(project_root, &config.allow)?,
            graph_path: graph_path(config).to_owned(),
            max_result_bytes: usize::try_from(config.hooks.truncate_kb.saturating_mul(1024))
                .unwrap_or(usize::MAX),
            max_file_bytes: config.budget.max_file_kb.saturating_mul(1024),
            loaded: Mutex::new(None),
        })
    }

    fn read_bounded(&self, rel: &str, limit: u64, what: &str) -> Result<(Vec<u8>, SystemTime), HostError> {
        let unreadable = |e: &dyn std::fmt::Display| {
            error(
                "source_unreadable",
                format!("cannot read {what} `{rel}`: {e}"),
                "Check that it exists and is readable, or rebuild the graph.",
            )
        };
        let path = self.sandbox.check_read(rel)?;
        let file = open_regular(OpenOptions::new().read(true), &path).map_err(|e| unreadable(&e))?;
        let modified = file.metadata().and_then(|m| m.modified()).map_err(|e| unreadable(&e))?;
        let mut bytes = Vec::new();
        file.take(limit + 1).read_to_end(&mut bytes).map_err(|e| unreadable(&e))?;
        if bytes.len() as u64 > limit {
            return Err(unreadable(&format!("it is over the limit of {limit} bytes")));
        }
        Ok((bytes, modified))
    }

    fn load(&self) -> Result<Arc<Loaded>, HostError> {
        let missing = || {
            error(
                "graph_missing",
                format!("there is no code graph at `{}`", self.graph_path),
                "Run `draht-tools kg build` in the project root, then call again.",
            )
        };
        if fs::metadata(self.sandbox.root().join(&self.graph_path)).is_err() {
            return Err(missing());
        }
        let path = self.sandbox.check_read(&self.graph_path)?;
        let meta = fs::metadata(&path).map_err(|_| missing())?;
        let stamp = (meta.len(), meta.modified().map_err(|_| missing())?);
        let mut slot = self.loaded.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(loaded) = slot.as_ref().filter(|l| l.stamp == stamp) {
            return Ok(Arc::clone(loaded));
        }
        if meta.len() > MAX_GRAPH_BYTES {
            return Err(error(
                "graph_invalid",
                format!("`{}` is {} bytes, over the limit of {MAX_GRAPH_BYTES}", self.graph_path, meta.len()),
                "Build the graph for a smaller part of the project.",
            ));
        }
        let (bytes, modified) = self.read_bounded(&self.graph_path, MAX_GRAPH_BYTES, "the code graph")?;
        let graph = Graph::parse(&bytes).map_err(|e| {
            error(
                "graph_invalid",
                format!("`{}` is not a code graph: {e}", self.graph_path),
                "Rebuild it with `draht-tools kg build`.",
            )
        })?;
        let loaded =
            Arc::new(Loaded { stamp: (bytes.len() as u64, modified), graph, sources: Mutex::default() });
        // The stamp of the bytes that were parsed, not of the earlier stat: the file may have changed between.
        *slot = Some(Arc::clone(&loaded));
        Ok(loaded)
    }

    /// Fails when a file the graph describes is gone or changed after the graph was written, or a
    /// source file of a kind the graph indexes was added after it.
    fn check_fresh(&self, loaded: &Loaded, ctx: &CallContext<'_>) -> Result<(), HostError> {
        let written = loaded.stamp.1;
        let root = self.sandbox.root();
        let mut stale: Vec<String> = Vec::new();
        let alive = |n: usize| -> Result<(), HostError> {
            if n.is_multiple_of(256) && (ctx.cancel.load(Ordering::Relaxed) || Instant::now() >= ctx.deadline)
            {
                return Err(HostError::new("code: stopped at the script's time limit or cancelled"));
            }
            Ok(())
        };
        for (n, file) in loaded.graph.files.iter().enumerate() {
            alive(n)?;
            match fs::metadata(root.join(file)).and_then(|m| m.modified()) {
                Ok(modified) if modified <= written => {}
                Ok(_) => stale.push(format!("`{file}` changed")),
                Err(_) => stale.push(format!("`{file}` is gone")),
            }
        }
        let walker = WalkBuilder::new(root)
            .parents(false)
            .git_global(false)
            .require_git(false)
            .filter_entry(|e| {
                e.depth() == 0
                    || e.file_name() != "node_modules"
                        && !(e.file_type().is_some_and(|t| t.is_dir()) && !ignore_files_are_safe(e.path()))
            })
            .build();
        for (n, entry) in walker.flatten().enumerate() {
            alive(n)?;
            let path = entry.path();
            let indexed = path.extension().and_then(|e| e.to_str()).is_some_and(|e| INDEXED.contains(&e));
            if !indexed || !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let Ok(rel) = path.strip_prefix(root) else { continue };
            let rel = rel.to_string_lossy();
            if !loaded.graph.files.contains(&*rel)
                && entry.metadata().ok().and_then(|m| m.modified().ok()).is_some_and(|m| m > written)
            {
                stale.push(format!("`{rel}` was added"));
            }
        }
        if stale.is_empty() {
            return Ok(());
        }
        Err(error(
            "graph_stale",
            format!(
                "the code graph `{}` is out of date: {}",
                self.graph_path,
                listed(&stale.iter().map(|s| s.to_owned()).collect::<Vec<_>>())
            ),
            "Run `draht-tools kg build` in the project root (exec, if it is allowed), then call again; \
             or read the files directly.",
        ))
    }

    fn source(&self, loaded: &Loaded, file: &str) -> Result<Arc<Script>, HostError> {
        if let Some(found) = loaded.sources.lock().unwrap_or_else(PoisonError::into_inner).get(file) {
            return Ok(Arc::clone(found));
        }
        let (bytes, _) = self.read_bounded(file, self.max_file_bytes, "the source file")?;
        let parsed = Arc::new(Script::parse(&String::from_utf8_lossy(&bytes)));
        loaded
            .sources
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(file.to_owned(), Arc::clone(&parsed));
        Ok(parsed)
    }

    /// Importers of `file` that may use any of its exports without a trace in the graph, with why.
    fn opaque_importers(
        &self,
        loaded: &Loaded,
        file: &str,
    ) -> Result<BTreeMap<String, BTreeSet<&'static str>>, HostError> {
        let mut found: BTreeMap<String, BTreeSet<&'static str>> = BTreeMap::new();
        let key = file_key(file);
        for edge in loaded.graph.file_in.get(file).into_iter().flatten().filter(|e| e.file != file) {
            if edge.kind == FileEdgeKind::DynamicImport {
                found.entry(edge.file.clone()).or_default().insert("dynamic_import");
            } else if is_script(&edge.file) {
                // The graph keeps one file edge per importer and target, so a second `import * as` of a
                // file that is also imported by name leaves no edge of its own; the source has it.
                let source = self.source(loaded, &edge.file)?;
                if source
                    .whole_module
                    .iter()
                    .any(|spec| module_key(&edge.file, spec).as_deref() == Some(&key))
                {
                    found.entry(edge.file.clone()).or_default().insert("namespace_import");
                }
            }
        }
        Ok(found)
    }

    /// The re-exports of `names` of `file`, followed through barrels.
    fn reexports(
        &self,
        loaded: &Loaded,
        file: &str,
        names: &BTreeSet<String>,
    ) -> Result<Vec<Reference>, HostError> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        let mut work = vec![(file.to_owned(), names.clone())];
        while let Some((current, names)) = work.pop() {
            for edge in loaded.graph.file_in.get(&current).into_iter().flatten() {
                if edge.kind != FileEdgeKind::ReExport
                    || edge.file == current
                    || !seen.insert((edge.file.clone(), edge.line, current.clone()))
                {
                    continue;
                }
                let source = self.source(loaded, &edge.file)?;
                let clause = source.clauses.iter().find(|c| c.line == edge.line && c.from.is_some());
                // A statement the scan cannot read is taken to re-export everything.
                let passed: Option<BTreeSet<String>> = match clause {
                    Some(c) if !c.star => {
                        let hit: BTreeSet<String> = c
                            .names
                            .iter()
                            .filter(|(imported, _)| names.contains(imported))
                            .map(|(_, exported)| exported.clone())
                            .collect();
                        (!hit.is_empty()).then_some(hit)
                    }
                    _ => Some(names.clone()),
                };
                if let Some(passed) = passed {
                    out.push(Reference {
                        file: edge.file.clone(),
                        line: edge.line,
                        kind: "re_export",
                        from: None,
                    });
                    work.push((edge.file.clone(), passed));
                }
            }
        }
        out.sort();
        Ok(out)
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

    fn exports(
        &self,
        loaded: &Loaded,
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
                let used_elsewhere = nodes.iter().any(|n| graph.incoming[*n].iter().any(|r| r.file != *file));
                let status = if used_elsewhere || !self.reexports(loaded, file, &names)?.is_empty() {
                    "used"
                } else {
                    if opaque.is_none() {
                        opaque = Some(self.opaque_importers(loaded, file)?);
                    }
                    let reasons: BTreeSet<&'static str> =
                        opaque.iter().flatten().flat_map(|(_, r)| r.iter().copied()).collect();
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

    fn references(&self, loaded: &Loaded, raw: &str) -> Result<Value, HostError> {
        let graph = &loaded.graph;
        let Some((file, name)) = raw.rsplit_once(':').filter(|(f, n)| !f.is_empty() && !n.is_empty()) else {
            let hint = match graph.named(raw).as_slice() {
                [] => "Pass `file:name`, e.g. `src/a.ts:parse`.".to_owned(),
                found => format!("Pass `file:name`; `{raw}` is declared as: {}.", listed(found)),
            };
            return Err(error("bad_symbol", format!("`{raw}` is not `file:name`"), &hint));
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
            references.extend(self.reexports(loaded, file, &names)?);
        }
        references.sort();
        references.dedup();
        let uncertain: Vec<Value> = if exported == Some(false) {
            Vec::new()
        } else {
            self.opaque_importers(loaded, file)?
                .into_iter()
                .flat_map(|(f, reasons)| reasons.into_iter().map(move |r| json!({ "file": f, "reason": r })))
                .collect()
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

    fn too_large(&self, used: usize) -> HostError {
        Violation {
            kind: ViolationKind::Budget,
            rule: "hooks.truncate_kb".into(),
            limit: Some((self.max_result_bytes / 1024) as u64),
            used: Some(used.div_ceil(1024) as u64),
            message: format!(
                "the result is {used} bytes, over the limit of {} KB, and a code result is never cut",
                self.max_result_bytes / 1024
            ),
            hint: "Narrow the query: pass `file` (one file or a directory) and call once per part.".into(),
        }
        .into()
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

    fn budget(&self, _tool: &ToolEntry, _args: &Value) -> Result<(), HostError> {
        Ok(())
    }

    fn log_args(&self, tool: &ToolEntry, args: &Value) -> Value {
        spec_of(tool).map_or(Value::Null, |spec| log_args(spec, args, &ader_hooks::Redactor::default()))
    }

    // A result that does not fit is an error, so no field is ever cut.
    fn truncate(&self, _tool: &ToolEntry) -> &'static [TruncateField<'static>] {
        &[]
    }

    fn call(&self, tool: &ToolEntry, args: &Value, ctx: &CallContext<'_>) -> Result<Value, HostError> {
        let spec =
            spec_of(tool).ok_or_else(|| HostError::new(format!("`{}` is not a code function", tool.id())))?;
        let a = Args::parse(spec, args)?;
        let loaded = self.load()?;
        self.check_fresh(&loaded, ctx)?;
        let result = match spec.function {
            "code.exports" => self.exports(&loaded, a.opt_bool("unused")?, a.opt_string("file")?)?,
            "code.references" => self.references(&loaded, &a.string("symbol")?)?,
            _ => self.importers(&loaded, &a.string("file")?)?,
        };
        let size = serde_json::to_vec(&result).map_or(usize::MAX, |b| b.len());
        if size > self.max_result_bytes {
            return Err(self.too_large(size));
        }
        Ok(result)
    }
}
