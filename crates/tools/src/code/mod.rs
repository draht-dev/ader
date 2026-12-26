//! `tools.code.*`: questions about the project's code graph as typed host functions
//! (draht-dev/ader#22). The first backend is the `graph.json` that `draht-tools kg build` writes; a
//! language server can later answer the same three functions.
//!
//! The graph is read, never built: ader does not start `draht-tools`. Each call checks that the files
//! the graph describes, the set of files `draht-tools kg build` would index now, and the files that decide
//! how modules resolve (package manifests, tsconfig, ignore files) are what they were when the graph was
//! written, and fails with a typed error when not. What the graph cannot say is derived here from the
//! source (see [`script`]) or reported. The aim is that a call either fails with a typed error or says where
//! it is in doubt (`uncertain`, `skipped`, `incomplete`, `coverage`); the sources are read by a parser, and the graph
//! is lossy, so it is not a guarantee that no doubt goes unseen.
//!
//! `unreferenced` is evidence, not proof: no reference to the export was found in the graph and the
//! sources that were analysed. A static analysis of JavaScript and TypeScript cannot say more. It does not
//! follow tsconfig `paths` aliases, symlinked or workspace packages, a `require` or `import()` whose
//! specifier is not a literal, files that are not JavaScript or TypeScript (Vue, Svelte), escaped
//! identifiers, a package `main` or `exports`, or code outside `allow.read`; and it does not resolve what a
//! language server would: a package or unreadable `extends` (`moduleSuffixes` unknown), a `.d` specifier with
//! suffixed declarations, a JSDoc import (a multi-line `import(`, `@import`). The answer tells the
//! model to confirm with `exec` of a permitted grep or rg, else `fs.read`, before it deletes anything. Two cheap checks make the verdict less
//! wrong; they are not to grow into a proof. The coverage gate: `unreferenced` is only given when every
//! script file of the project is read and in the graph (`coverage.complete`, which also counts the files
//! of the graph that the caller may not read); otherwise a would-be unreferenced export is `uncertain`.
//! The name guard: even then an export is `unreferenced` only if its name is spelled in no other readable
//! script file that may reach it and nowhere in its own file but at its declaration, and, for a default
//! export, no file imports the file. The guard runs under the script's deadline: a call that cannot
//! finish it fails, it does not answer. Where the exports of a file are not known (a computed key in an exported
//! pattern, an export clause naming nothing the file declares) none of its
//! exports is `unreferenced`: they are `uncertain`, reason `unparsed_exports`, and so are the exports of a
//! file that does not parse, with the reason `parse_error`; both are said of the file even when all that is
//! known of it is used.
//!
//! Only files the project's `allow.read` covers exist here. The graph is cut down to them as it is
//! read, so no result, hint or error can name another path, and a symbol of such a file is unknown.
//! Files that are not readable are counted, never named, in `coverage`.
//! The limits are those of the other host functions: `budget.max_file_kb` for every file read, and
//! `hooks.truncate_kb` for the final, redacted result, which is refused, never cut.

mod graph;
mod script;
#[cfg(test)]
mod tests;
pub mod worker;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::hash::{DefaultHasher, Hasher};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use ader_config::Config;
use ader_engine::{CallContext, HostError};
use ader_hooks::{open_regular, state_dir, TruncateField};
use ignore::WalkBuilder;
use serde_json::{json, Map, Value};
use unicode_normalization::UnicodeNormalization;

use self::graph::{address, FileEdgeKind, Graph, Reference};
use self::script::{
    fold, is_script, resolve_with, DeclaredExport, Import, Probe, Reexport, Resolution, Source as Script,
};
use self::worker::{Cache, HoldAt, Pool};
use crate::args::{Args, Spec};
use crate::fs::{ignore_files_are_safe, FileLimit};
use crate::paths::Sandbox;
use crate::{
    CatalogBuilder, CatalogError, NamespaceInfo, ProjectAccess, Source, ToolCatalog, ToolEntry, ToolProvider,
};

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
/// Where ader keeps what its visits saw (see `Seen`), relative to the project root.
const SEEN: &str = ".ader/code-seen.json";
const STATE: &str = ".ader";
/// What kg writes beside the graph, after it.
const REPORT: &str = "KG_REPORT.md";
const SEEN_MAX: u64 = 64 << 20;
/// The most configs that the chains of `extends` of a project may reach: more fail the call.
const MAX_CHAIN: usize = 4096;
/// The most configs the value of `moduleSuffixes` is worked out of for one call, and how deep a chain is followed
/// for it: more is a value that is not known.
const MAX_STEPS: usize = 100_000;
const MAX_DEPTH: usize = 256;
/// `draht-tools kg build` leaves out, silently, a file of more characters than this.
const KG_MAX_CHARS: u64 = 2_000_000;
/// `draht-tools kg build` indexes at most this many files, the first in path order.
const KG_MAX_FILES: usize = 20_000;
/// Files whose content decides how modules resolve or which files kg indexes: a change of one is a change
/// of the graph's basis.
/// The inputs that say what a bare module name stands for.
const NAMING_INPUTS: [&str; 3] = ["package.json", "tsconfig.json", "jsconfig.json"];
const INPUTS: [&str; 5] = ["package.json", "tsconfig.json", "jsconfig.json", ".gitignore", ".ignore"];

const EXPORTS: Spec = Spec {
    function: "code.exports",
    shape: "{ unreferenced?: boolean, file?: string }",
    known: &["unreferenced", "file"],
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
                    "items": {
                        "enum": [
                            "dynamic_import",
                            "namespace_import",
                            "unresolved_import",
                            "ambiguous_import",
                            "importer_unparsed",
                            "graph_edge",
                            "name_mentioned",
                            "coverage_incomplete",
                            "unparsed_exports",
                            "parse_error"
                        ]
                    }
                },
                "symbols": { "type": "number" }
            },
            "required": ["file", "reasons", "symbols"]
        }
    });
    let coverage = json!({
        "properties": {
            "complete": { "type": "boolean" },
            "reasons": {
                "type": "array",
                "items": {
                    "properties": {
                        "reason": { "enum": ["unreadable_files", "unindexed_files"] },
                        "files": { "type": "number" }
                    },
                    "required": ["reason", "files"]
                }
            }
        },
        "required": ["complete"]
    });
    builder.add_namespace(NamespaceInfo::new(&["code"]).description("Code-graph questions.").instructions(
        "Answers come from the project's code graph (`draht-tools kg build`), one call per whole list. \
         `unreferenced` is evidence, not proof: no reference was found in the graph ader built (see \
         `code.exports` for what it misses), so check with `exec` (grep or rg, if allowed) or `fs.read` before \
         you delete. Symbols are addressed `file:name`, never by a bare name. TypeScript and JavaScript only for \
         `exported`. Answers cover the readable files only; `coverage.complete: false` says script files \
         are unread or not in the graph, and `unreferenced` is then withheld. A failed call throws \
         CodeError with `code` (`graph_missing`, `graph_stale`, `graph_invalid`, `unknown_file`, \
         `unknown_symbol`, `bad_symbol`, `ambiguous_symbol`, `unsupported`, `source_unreadable`, `parser_failed`, `parser_unavailable`, `config_chain_too_large`) and `hint`. \
         A result over hooks.truncate_kb or a file over budget.max_file_kb throws a Violation (see its hint).",
    ));
    builder.add_tool(
        ToolEntry::new(&["code"], "exports", Source::Code)
            .description(
                "Exported TS/JS symbols and whether another file references them. `unreferenced` is \
                 evidence, not proof: no reference was found in the graph ader built. Not covered: path aliases, \
                 symlinked/workspace packages, package entry points (main/exports), non-literal specifiers, \
                 Vue/Svelte, package or unreadable `extends`, `.d` specifiers with suffixed declarations, JSDoc \
                 imports (multi-line `import(`, `@import`), code outside allow.read. unreferenced: true \
                 lists only those; false only the used ones. `uncertain` (`reason`, `at`) when the file is \
                 imported as a whole or through an import the scan cannot resolve, its exports are not all known \
                 (`unparsed_exports`, `parse_error`), or `coverage.complete` is false. `skipped`: files whose exports cannot be derived (other languages, CommonJS).",
            )
            .input_schema(json!({
                "properties": {
                    "unreferenced": { "type": "boolean" },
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
                                "kind": { "type": "string", "description": "declaring keyword: const, function, class, type, ..." },
                                "line": { "type": "number" },
                                "status": { "enum": ["used", "unreferenced", "uncertain"] },
                                "reason": { "type": "string", "description": "why it is uncertain" },
                                "at": { "type": "string", "description": "file:line of the mention" }
                            },
                            "required": ["symbol", "kind", "line", "status"]
                        }
                    },
                    "uncertain": uncertain,
                    "coverage": coverage,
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
                "required": ["exports", "uncertain", "skipped", "coverage"]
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
                    "exported": { "type": "boolean", "description": "absent for CommonJS files and files whose exports are not all known" },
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
                    },
                    "coverage": coverage
                },
                "required": ["symbol", "kind", "line", "references", "incomplete", "uncertain", "coverage"]
            })),
    );
    builder.add_tool(
        ToolEntry::new(&["code"], "importers", Source::Code)
            .description(
                "The files that import, re-export or dynamically import one file (aliases are not followed).",
            )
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
                    },
                    "coverage": coverage
                },
                "required": ["file", "importers", "coverage"]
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

/// The configs that tsconfig and jsconfig files extend, found once for a whole call.
struct Chain<'a> {
    ctx: &'a CallContext<'a>,
    /// Each file that was read, once, by its path: what it parsed to, or `None` when it is not JSON.
    files: HashMap<String, Option<Value>>,
    /// Each path that was looked for, found or not: an input of the graph's basis (see `ctime_rule`).
    looked: BTreeSet<String>,
    /// The `moduleSuffixes` a config gave, by its path. Only answers are kept: a failure may be that of the path
    /// that led to the file (a cycle through it, a chain too deep to follow), and not of the file.
    memo: HashMap<String, Option<Vec<String>>>,
    /// The configs the value was worked out of, which is bounded.
    steps: usize,
}

impl<'a> Chain<'a> {
    fn new(ctx: &'a CallContext<'a>) -> Self {
        Self { ctx, files: HashMap::new(), looked: BTreeSet::new(), memo: HashMap::new(), steps: 0 }
    }
}

/// How a file imports another that the graph does not record, found in the sources.
enum Use {
    Import(Import),
    Reexport(Reexport),
    /// `import * as`, `require()`, `export * as`: any export may be used.
    Whole(u32, bool),
    /// `import("spec")`.
    Dynamic(u32),
}

/// Which bare module names may be a file of this project: the package names of its manifests, and any
/// name at all when a tsconfig maps or roots names (`paths`, `baseUrl`, `extends`) or a manifest cannot
/// be read.
#[derive(Default)]
struct Aliases {
    names: BTreeSet<String>,
    any: bool,
    /// A package name that is only punctuation, which no word of a text spells: any text may name it.
    wordless: bool,
    /// A manifest that could not be read (a syntax error, over the file budget, not readable by the caller): it may
    /// have named the project by any package name.
    unreadable: bool,
    /// The `moduleSuffixes` of a tsconfig or jsconfig, folded: `Button.ios.ts` may be imported as `./Button`.
    suffixes: Vec<String>,
    /// The same as written: a file system tells `Button.iOS.ts` from `Button.ios.ts`, so a probe is made with the case
    /// the project gave, and only the words of a name are folded.
    spelled_suffixes: Vec<String>,
}

/// The words of a name as a module specifier spells them, folded (see `script::fold`).
fn name_words(name: &str) -> Vec<String> {
    fold(name)
        .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The names by which `file` can be imported, as lists of folded words that a text spells all of: its name without
/// the extension; without the `.d` of a declaration file (`protocol.d.ts` is imported as `./protocol`, and
/// `styles.d.css.ts` as `./styles.css`); with each of the `suffixes` of `moduleSuffixes` taken off its end; and, for
/// an `index`, the name of its directory. A name of punctuation only has no words, and is spelled by every text.
fn import_names(file: &str, suffixes: &[String]) -> Vec<Vec<String>> {
    file_names(file, suffixes, true)
}

/// [`import_names`], with or without the name of the directory that an `index` is imported as.
fn file_names(file: &str, suffixes: &[String], by_directory: bool) -> Vec<Vec<String>> {
    let mut parts = file.rsplit('/');
    let base = parts.next().unwrap_or(file);
    let literal = fold(base.rsplit_once('.').map_or(base, |(stem, _)| stem));
    let mut stem = literal.clone();
    if stem.ends_with(".d") {
        stem.truncate(stem.len() - 2);
    } else if let Some(at) = stem.rfind(".d.") {
        stem.replace_range(at..at + 2, "");
    }
    let directory = parts.next();
    // The stem as it is and without its `.d`, each with a `moduleSuffixes` entry taken off its end: a suffix may itself
    // hold the `.d` (`foo.d.web.ts` for `./foo` with `.d.web`), which the stem without it no longer ends in.
    let mut stems: Vec<String> = Vec::new();
    for stem in [&literal, &stem] {
        stems.push(stem.clone());
        stems.extend(
            suffixes
                .iter()
                .filter(|s| !s.is_empty() && stem.ends_with(s.as_str()))
                .map(|s| stem[..stem.len() - s.len()].to_owned()),
        );
    }
    stems.dedup();
    let mut names = Vec::new();
    for stem in stems {
        if stem == "index" && by_directory {
            names.extend(directory.map(name_words));
        }
        names.push(name_words(&stem));
    }
    names
}

/// The scripts of one directory by the names that their words spell, to find the ones that are what a specifier's last
/// segment says.
#[derive(Default)]
struct DirNames {
    by_name: HashMap<String, Vec<String>>,
}

impl DirNames {
    fn add(&mut self, file: &str, names: Vec<Vec<String>>) {
        for name in names {
            let files = self.by_name.entry(name.join(" ")).or_default();
            if !files.iter().any(|f| f == file) {
                files.push(file.to_owned());
            }
        }
    }

    /// The files that can be imported by a name of `words`.
    fn matching(&self, words: &[String]) -> Vec<String> {
        self.by_name.get(&words.join(" ")).cloned().unwrap_or_default()
    }
}

/// JSON with comments and trailing commas, as a tsconfig is written, as plain JSON. Strings are left alone.
fn jsonc(text: &str) -> String {
    let chars: Vec<char> = text.trim_start_matches('\u{feff}').chars().collect();
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut at = 0;
    while at < chars.len() {
        let c = chars[at];
        match c {
            '"' => {
                out.push(c);
                at += 1;
                while at < chars.len() {
                    out.push(chars[at]);
                    if chars[at] == '\\' && at + 1 < chars.len() {
                        at += 1;
                        out.push(chars[at]);
                    } else if chars[at] == '"' {
                        break;
                    }
                    at += 1;
                }
            }
            '/' if chars.get(at + 1) == Some(&'/') => {
                while at < chars.len() && chars[at] != '\n' {
                    at += 1;
                }
                continue;
            }
            '/' if chars.get(at + 1) == Some(&'*') => {
                at += 2;
                while at < chars.len() && !(chars[at] == '*' && chars.get(at + 1) == Some(&'/')) {
                    at += 1;
                }
                at += 2;
                continue;
            }
            '}' | ']' => {
                let mut last = out.len();
                while last > 0 && out[last - 1].is_whitespace() {
                    last -= 1;
                }
                if last > 0 && out[last - 1] == ',' {
                    out.remove(last - 1);
                }
                out.push(c);
            }
            _ => out.push(c),
        }
        at += 1;
    }
    out.into_iter().collect()
}

impl Aliases {
    fn could_be_a_file(&self, spec: &str) -> bool {
        if self.any || spec.starts_with('#') {
            return true;
        }
        let mut parts = spec.split('/');
        let first = parts.next().unwrap_or(spec);
        let package = if first.starts_with('@') {
            format!("{first}/{}", parts.next().unwrap_or(""))
        } else {
            first.to_owned()
        };
        self.names.contains(&package)
    }
}

/// What the sources of all files say about who imports whom, by the file each statement resolves to
/// (see [`resolve`]). The graph keeps one edge per pair of files and none for default bindings, so
/// this is where those are found.
#[derive(Default)]
struct Index {
    by_target: BTreeMap<String, Vec<(String, Use)>>,
    /// Files with a default import, re-export or whole-module use of a package, alias or directory the scan
    /// cannot tie to a file, which kg may have.
    unresolved: BTreeSet<String>,
    /// Files that could not be read (a syntax error, nesting beyond what is read, a parser that died): the graph
    /// says what they import, and nothing they say is known, so they may use any of it.
    unparsed: BTreeSet<String>,
    /// Files among `unparsed` whose text spells a package name of the project: each may import any file.
    unparsed_anywhere: BTreeSet<String>,
    /// The files among `unparsed`, sorted, and for each lower-case word the places in that list of those that spell
    /// it: a name is looked for through its rarest word and confirmed.
    failed: Vec<String>,
    failed_words: HashMap<Box<str>, Vec<u32>>,
    /// The files among `unparsed` that may name any file: they spell a package name of the project, or a path
    /// that ends in dots.
    failed_always: Vec<String>,
    /// The files that an import of a file may be meant for, by importer: a specifier that can resolve to several files
    /// (or to one in a directory with a `package.json`) is the use of none of them, and a possible use of each.
    ambiguous: BTreeMap<String, BTreeSet<(String, u32)>>,
    /// The statements that resolve to one file: `(target, importer, line)`.
    placed: BTreeSet<(String, String, u32)>,
    /// The importers of each file by an edge of the graph that no statement here explains: it says a statement at a
    /// line imports the file, and the only statement at that line names a package that nothing here answers to.
    graph_edges: BTreeMap<String, BTreeSet<String>>,
    /// The paths the resolver looked at (see `Probes`), which the freshness rule holds to the graph's time on every
    /// call that the index serves.
    probed: BTreeSet<String>,
    /// Specifiers that name no file the scan can find: `(importer, specifier)`. Each may name a file by its
    /// words (see `unresolved_words`).
    unresolved_paths: Vec<(String, String, u32)>,
    /// For each folded word of those specifiers, the places in `unresolved_paths` of those that spell it, and the
    /// words of each.
    unresolved_words: HashMap<String, Vec<u32>>,
    unresolved_spelled: Vec<HashSet<String>>,
    /// The `moduleSuffixes` of the project (see `Aliases::suffixes`).
    suffixes: Vec<String>,
    /// Statements of a package or alias that could be a file of the project: `(file, line)`.
    maybe_project: Vec<(String, u32)>,
    /// Statements of a package that no manifest or config here names a file of the project by: `(file, line)`.
    external: BTreeSet<(String, u32)>,
    /// Files with a statement that names no file the scan can find (a package that could be a file of the
    /// project, a directory with a manifest, a path that is nowhere, several candidates): it may reach any file.
    linkable: BTreeSet<String>,
    /// The names each file exports of its own, which an `export *` of it does not override.
    explicit: BTreeMap<String, BTreeSet<String>>,
    /// Every readable script file of the graph, sorted: where a name is looked for.
    scripts: Vec<(String, Arc<Script>)>,
    /// The place of each file in `scripts`.
    by_file: HashMap<String, usize>,
    /// For each word that any script spells, the places in `scripts` of the files that do, ascending: the name
    /// guard looks a name up instead of reading every file for it.
    mentions: HashMap<Box<str>, Vec<usize>>,
    /// The places in `scripts` of the files in `linkable`, and of those with a string of dots and slashes only:
    /// who may reach any file.
    anywhere: Vec<usize>,
    /// `counting`, by name: worked out when a name is first looked for.
    counted: Mutex<HashMap<Box<str>, Arc<Vec<usize>>>>,
    /// What each module specifier of a directory resolves to, as the statements of its files used them.
    resolved: HashMap<(String, String), Resolution>,
}

impl Index {
    /// The places in `scripts`, ascending, of the files that spell `name` and that the name guard can count: not
    /// those that bind it themselves and say nothing else of it (no import or re-export names it), since for them
    /// `Reach::clears` is whether the graph defines the name there, whoever reaches them. Those are most of the
    /// files that spell a name that every module declares, and are never looked at.
    fn counting(&self, graph: &Graph, name: &str) -> Arc<Vec<usize>> {
        let mut counted = self.counted.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(found) = counted.get(name) {
            return Arc::clone(found);
        }
        let touched = |source: &Script| {
            source.imports.iter().any(|i| {
                i.default_local.as_deref() == Some(name)
                    || i.names.iter().any(|(imported, local)| imported == name || local == name)
            }) || source.reexports.iter().any(|r| r.names.iter().any(|(imported, _)| imported == name))
        };
        let found: Vec<usize> = self
            .mentions
            .get(name)
            .into_iter()
            .flatten()
            .copied()
            .filter(|at| {
                let (file, source) = &self.scripts[*at];
                touched(source) || graph.lookup(&address(file, name)).is_empty()
            })
            .collect();
        let found = Arc::new(found);
        counted.insert(name.into(), Arc::clone(&found));
        found
    }

    /// Builds what finds a script by its file and by the words it spells, once `scripts` and `linkable` are final.
    fn look_up(&mut self) {
        for (at, (file, source)) in self.scripts.iter().enumerate() {
            self.by_file.insert(file.clone(), at);
            if self.linkable.contains(file) || source.has_dotted_specifier() {
                self.anywhere.push(at);
            }
            for word in source.words() {
                self.mentions.entry(word.into()).or_default().push(at);
            }
        }
    }

    fn uses_of<'a>(&'a self, file: &'a str) -> impl Iterator<Item = &'a (String, Use)> {
        self.by_target.get(file).into_iter().flatten().filter(move |(importer, _)| importer != file)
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

/// The export that the name guard looks for.
#[derive(Clone, Copy)]
struct Export<'a> {
    file: &'a str,
    /// The name of the declaration in its file.
    local: &'a str,
    /// How many declarations of that name the graph has.
    declarations: usize,
    /// The names it is exported under.
    names: &'a BTreeSet<String>,
}

/// Who may reach a file (see `CodeProvider::reach`).
struct Reach {
    /// The file and the barrels that re-export it.
    files: BTreeSet<String>,
    /// Files that import, re-export or dynamically import the file or a barrel that re-exports it.
    importers: BTreeSet<String>,
    /// For the file and each such barrel, the words of its name (and of its directory, for an `index`), as
    /// they would be spelled in a module specifier.
    stems: Vec<Vec<String>>,
}

impl Reach {
    /// Whether every spelling of `name` in `file` is its own, not a use of the exports of the file this
    /// reach is of: `file` binds the name itself, by a declaration or by an import of a module outside the
    /// reach, and no statement of it takes the name from a module inside it or from one the scan cannot
    /// place. A name that `file` also uses as a property or a string is not told apart: this errs towards
    /// calling it a use of the file only where the scan sees nothing that clears it.
    fn clears(&self, graph: &Graph, index: &Index, file: &str, source: &Script, name: &str) -> bool {
        let dir = file.rsplit_once('/').map_or("", |(dir, _)| dir).to_owned();
        let elsewhere = |spec: &str| matches!(index.resolved.get(&(dir.clone(), spec.to_owned())), Some(Resolution::File(t)) if !self.files.contains(t));
        let mut bound = !graph.lookup(&address(file, name)).is_empty();
        for import in &source.imports {
            let named_here = import.names.iter().any(|(imported, _)| imported == name);
            if named_here && !elsewhere(&import.spec) {
                return false;
            }
            let binds = import.default_local.as_deref() == Some(name)
                || import.names.iter().any(|(_, local)| local == name);
            bound |= binds && elsewhere(&import.spec);
        }
        for reexport in &source.reexports {
            if reexport.names.iter().any(|(imported, _)| imported == name) && !elsewhere(&reexport.spec) {
                return false;
            }
        }
        bound
    }

    /// How many files [`Self::reaching`] can return at most, without finding them.
    fn reaching_at_most(&self, index: &Index) -> usize {
        let mut most = index.anywhere.len() + self.importers.len();
        for words in &self.stems {
            if words.is_empty() {
                return index.scripts.len();
            }
            let shortest = words.iter().map(|w| index.mentions.get(w.as_str()).map_or(0, Vec::len)).min();
            most += shortest.unwrap_or(0);
        }
        most.min(index.scripts.len())
    }

    /// The places in `index.scripts`, ascending, of every file that `may_be_reached_by` lets through. Found from
    /// what reaches, not by asking every file: the cost does not grow with the files that spell a name.
    fn reaching(&self, index: &Index) -> Vec<usize> {
        let mut found: Vec<usize> = index.anywhere.clone();
        found.extend(self.importers.iter().filter_map(|file| index.by_file.get(file)));
        for words in &self.stems {
            // A stem without words (`---.ts`) is spelled by every file, as the predicate has it.
            if words.is_empty() {
                return (0..index.scripts.len()).collect();
            }
            // Files that spell every word of the stem, starting from the word that fewest files spell.
            let lists: Option<Vec<&Vec<usize>>> =
                words.iter().map(|w| index.mentions.get(w.as_str())).collect();
            let Some(lists) = lists else { continue };
            let Some(shortest) = lists.iter().min_by_key(|l| l.len()) else { continue };
            found.extend(shortest.iter().copied().filter(|at| {
                let source = &index.scripts[*at].1;
                words.iter().all(|w| source.first_mention(w).is_some())
            }));
        }
        found.sort_unstable();
        found.dedup();
        found
    }

    /// Whether `other` could name the file: it is an importer, or has a statement that names no file the
    /// scan can find, or a string that is only dots and slashes, or spells the words of the file's name.
    fn may_be_reached_by(&self, index: &Index, other: &str, source: &Script) -> bool {
        self.importers.contains(other)
            || index.linkable.contains(other)
            || source.has_dotted_specifier()
            || self.stems.iter().any(|words| words.iter().all(|w| source.first_mention(w).is_some()))
    }
}

/// The words of the name of `file` without its extension, as a module specifier spells them: `lib.ts` is
/// `lib`, and `a/index.ts` is `index` and `a`.
fn stem_words(file: &str) -> Vec<Vec<String>> {
    let words = |text: &str| -> Vec<String> {
        text.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
            .filter(|w| !w.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let mut parts = file.rsplit('/');
    let base = parts.next().unwrap_or(file);
    let stem = base.rsplit_once('.').map_or(base, |(stem, _)| stem);
    let mut found = vec![words(stem)];
    if stem == "index" {
        if let Some(dir) = parts.next() {
            found.push(words(dir));
        }
    }
    found
}

/// A file or input as it was seen: for comparing one call with the next.
#[derive(Clone, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: SystemTime,
    /// A cheap hash of the content of an input file the caller may read; 0 for the others.
    hash: u64,
}

/// The project as the first call saw it. The graph was written before that, so this is not proof about the
/// graph, but a later call that sees something else knows the project moved under it.
struct Baseline {
    walked: BTreeSet<String>,
    files: BTreeMap<String, Stamp>,
}

/// A file that changed after the graph was written, by its inode and not by its mtime.
struct Suspect {
    rel: String,
    len: u64,
    modified: SystemTime,
}

/// What a file was when a visit saw it as the graph had seen it: its size, mtime and a hash of its content.
#[derive(Clone, PartialEq, Eq)]
struct Seal {
    len: u64,
    secs: u64,
    nanos: u32,
    hash: u64,
}

impl Seal {
    fn new(len: u64, modified: SystemTime, hash: u64) -> Self {
        let since = modified.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
        Self { len, secs: since.as_secs(), nanos: since.subsec_nanos(), hash }
    }

    fn is_of(&self, len: u64, modified: SystemTime) -> bool {
        Self::new(len, modified, self.hash) == *self
    }
}

/// The seals of the visits to one graph, kept in `.ader/code-seen.json` so that a change that only touches a
/// file's metadata (`chmod`, a copy that keeps the time) is told from one of its content, also by a later
/// process. A graph that kg leaves alone because nothing changed keeps its time, so its time cannot tell.
#[derive(Default)]
struct Seen {
    files: BTreeMap<String, Seal>,
    dirty: bool,
}

impl Seen {
    /// Seals `rel`; `false` when an earlier visit sealed it as something else, which stays as it was: a file that
    /// nothing touched since the graph was made is the one that was seen, or it was put in the place of that one.
    fn record(&mut self, rel: &str, len: u64, modified: SystemTime, hash: u64) -> bool {
        let seal = Seal::new(len, modified, hash);
        match self.files.get(rel) {
            Some(known) => *known == seal,
            None => {
                self.files.insert(rel.to_owned(), seal);
                self.dirty = true;
                true
            }
        }
    }
}

/// A parsed graph with the sources read so far. The sources are as old as the graph: the
/// freshness check fails the call before they would be used otherwise.
struct Loaded {
    stamp: (u64, SystemTime),
    /// What the file was when it was parsed, by the inode: size, mtime, change time, inode number. An edit that keeps
    /// the size and puts the mtime back changes the other two.
    key: (u64, SystemTime, Option<SystemTime>, u64),
    graph: Graph,
    sources: Mutex<HashMap<String, Arc<Script>>>,
    index: Mutex<Option<Arc<Index>>>,
    baseline: Mutex<Option<Baseline>>,
    seen: Mutex<Seen>,
    /// The graph files that the last check found as the graph saw them, which a read may seal.
    clean: Mutex<BTreeSet<String>>,
}

/// What is not covered by the answers of a call: script files it has not seen.
#[derive(Default, Clone)]
struct Coverage {
    /// Script files kg would index that the caller may not read.
    unreadable: usize,
    /// Readable script files kg would index that the graph lacks (it leaves out files over 2,000,000
    /// characters and files whose normalized path is that of another).
    unindexed: usize,
}

impl Coverage {
    fn complete(&self) -> bool {
        self.unreadable == 0 && self.unindexed == 0
    }

    fn json(&self) -> Value {
        let mut reasons = Vec::new();
        if self.unreadable > 0 {
            reasons.push(json!({ "reason": "unreadable_files", "files": self.unreadable }));
        }
        if self.unindexed > 0 {
            reasons.push(json!({ "reason": "unindexed_files", "files": self.unindexed }));
        }
        // The common answer stays short: reasons only say why it is not complete.
        if reasons.is_empty() {
            json!({ "complete": true })
        } else {
            json!({ "complete": false, "reasons": reasons })
        }
    }
}

/// What a freshness check saw.
struct Observed {
    coverage: Coverage,
    aliases: Aliases,
}

/// The most links followed on the way to one path.
const MAX_HOPS: usize = 40;

/// The freshness rule over paths (see `CodeProvider::ctime_rule`): what was looked at, once each.
struct Times<'a> {
    root: &'a Path,
    written: SystemTime,
    /// Paths of the project that are not judged.
    exempt: Vec<String>,
    /// Each entry that was looked at, by its path: whether it is a link, and whether it changed after `written`.
    seen: HashMap<String, Option<(bool, bool)>>,
    /// The entries that changed after `written`.
    after: BTreeSet<String>,
}

impl Times<'_> {
    /// The entry at `path` (by `lstat`: a link is looked at, not what it leads to); `None` when there is none, `Some(true)`
    /// for a link.
    fn entry(&mut self, path: &str) -> Option<bool> {
        if let Some(known) = self.seen.get(path) {
            return known.map(|k| k.0);
        }
        let at = if path.is_empty() { self.root.to_path_buf() } else { self.root.join(path) };
        let found = fs::symlink_metadata(at).ok().map(|m| (m.is_symlink(), after(&m, self.written)));
        self.seen.insert(path.to_owned(), found);
        // `.git` itself moves with every command of git; what is judged in it is named by path.
        if found.is_some_and(|f| f.1) && path != ".git" && !self.exempt.iter().any(|e| e == path) {
            self.after.insert(path.to_owned());
        }
        found.map(|f| f.0)
    }

    /// Every entry on the way to `path`, one name at a time from the root, and on the way to what a link leads to.
    fn path(&mut self, path: &str, hops: usize) {
        let joined = if path.starts_with('/') { PathBuf::from(path) } else { self.root.join(path) };
        let mut normal = PathBuf::new();
        for part in joined.components() {
            match part {
                Component::ParentDir => {
                    normal.pop();
                }
                Component::CurDir => {}
                other => normal.push(other),
            }
        }
        match normal.strip_prefix(self.root) {
            Ok(rel) => {
                let rel = rel.to_string_lossy().into_owned();
                self.inside(&rel, hops);
            }
            Err(_) => self.outside(&normal.to_string_lossy(), hops),
        }
    }

    fn inside(&mut self, rel: &str, hops: usize) {
        self.entry("");
        let names: Vec<&str> = rel.split('/').filter(|n| !n.is_empty()).collect();
        let mut here = String::new();
        for (n, name) in names.iter().enumerate() {
            let next = if here.is_empty() { (*name).to_owned() } else { format!("{here}/{name}") };
            match self.entry(&next) {
                None => return,
                Some(false) => here = next,
                Some(true) => {
                    let leads = self.root.join(&here);
                    self.follow(&next, &leads, &names[n + 1..], hops);
                    return;
                }
            }
        }
    }

    /// The link `link`, which lies in `base`, and then `rest`.
    fn follow(&mut self, link: &str, base: &Path, rest: &[&str], hops: usize) {
        let at = if link.starts_with('/') { PathBuf::from(link) } else { self.root.join(link) };
        let Ok(target) = fs::read_link(&at) else { return };
        if hops >= MAX_HOPS {
            self.after.insert(link.to_owned());
            return;
        }
        let mut leads = if target.is_absolute() { target } else { base.join(target) };
        leads.extend(rest);
        self.path(&leads.to_string_lossy(), hops + 1);
    }

    /// A path outside the project: itself, and the directory it would be in when it is not there.
    fn outside(&mut self, abs: &str, hops: usize) {
        match self.entry(abs) {
            Some(true) => {
                let base = Path::new(abs).parent().map(Path::to_path_buf).unwrap_or_default();
                self.follow(abs, &base, &[], hops);
            }
            Some(false) => {}
            None => {
                if let Some(parent) = Path::new(abs).parent() {
                    self.entry(&parent.to_string_lossy());
                }
            }
        }
    }
}

pub struct CodeProvider {
    sandbox: Sandbox,
    graph_path: String,
    limit: FileLimit,
    loaded: Mutex<Option<Arc<Loaded>>>,
    parser: Pool,
    guard: Selection,
}

/// Which of the two ways the name guard finds the files that spell a name it took, for the tests to force and
/// to see: by the files that spell the name, or by the files that may reach the export.
#[derive(Default)]
struct Selection {
    /// 0: by the sizes, 1: always by reach, 2: always by the files that spell the name.
    forced: AtomicU8,
    reaching: AtomicU64,
    counting: AtomicU64,
}

/// A way of finding the files that spell a name (see [`CodeProvider::force_name_guard`]).
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameGuard {
    /// The files that may reach the export, whatever their number.
    Reaching,
    /// The files that spell the name, whatever their number.
    Counting,
}

fn stopped() -> HostError {
    HostError::new("code: stopped at the script's time limit or cancelled")
}

fn alive(ctx: &CallContext<'_>, n: usize) -> Result<(), HostError> {
    if n.is_multiple_of(256) && (ctx.is_cancelled() || Instant::now() >= ctx.deadline) {
        return Err(stopped());
    }
    Ok(())
}

fn due(ctx: &CallContext<'_>) -> Result<(), HostError> {
    alive(ctx, 0)
}

/// The id `draht-tools kg build` gives the file node of `rel` (`makeId(fileStem(rel))` in `draht-kg.cjs`).
fn kg_id(rel: &str) -> String {
    let stem = match rel.rfind('.') {
        Some(dot) if !rel[dot..].contains('/') && dot + 1 < rel.len() => &rel[..dot],
        _ => rel,
    };
    let text: String = stem.trim_matches(|c| c == '_' || c == '.').nfkc().collect();
    let mut id = String::new();
    for c in text.chars() {
        let c = if c.is_alphanumeric() || c == '_' { c } else { '_' };
        if c != '_' || !id.ends_with('_') {
            id.push(c);
        }
    }
    id.trim_matches('_').to_lowercase()
}

/// When the inode of a file last changed, which putting an old mtime back does not hide.
fn changed(metadata: &fs::Metadata) -> Option<SystemTime> {
    let seconds = u64::try_from(metadata.ctime()).ok()?;
    let nanos = u32::try_from(metadata.ctime_nsec()).ok()?;
    Some(SystemTime::UNIX_EPOCH + Duration::new(seconds, nanos))
}

/// Whether the inode of `metadata` changed after `written`.
fn after(metadata: &fs::Metadata, written: SystemTime) -> bool {
    changed(metadata).is_none_or(|at| at > written)
}

/// The relative `extends` of a config.
fn extends_of(config: &Value) -> Vec<String> {
    match config.get("extends") {
        Some(Value::String(one)) => vec![one.clone()],
        Some(Value::Array(list)) => list.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
        _ => Vec::new(),
    }
}

/// The files that the `extends` `entry` of the config `from` may name, in the order they are looked for; `None` for
/// a package, or a path above the root.
fn candidates_of(from: &str, entry: &str) -> Option<[String; 2]> {
    if !(entry.starts_with("./") || entry.starts_with("../")) {
        return None;
    }
    let mut parts: Vec<&str> = from.split('/').collect();
    parts.pop();
    for part in entry.split('/') {
        match part {
            "." | "" => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    let path = parts.join("/");
    let with_json = if path.ends_with(".json") { path.clone() } else { format!("{path}.json") };
    Some([with_json, path])
}

fn hash_of(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    hasher.write(bytes);
    hasher.finish()
}

fn mention(file: &str, line: u32) -> String {
    format!("{file}:{line}")
}

impl CodeProvider {
    pub fn new(project_root: &Path, config: &Config) -> std::io::Result<Self> {
        Ok(Self {
            sandbox: Sandbox::new(project_root, &config.allow)?,
            graph_path: graph_path(config).to_owned(),
            limit: FileLimit { kb: config.budget.max_file_kb },
            loaded: Mutex::new(None),
            parser: Pool::new(std::env::current_exe()?),
            guard: Selection::default(),
        })
    }

    /// Starts the parser worker from `helper`, which must run `worker::dispatch` (the ader binary does).
    #[must_use]
    pub fn with_parse_helper(mut self, helper: PathBuf) -> Self {
        self.parser = Pool::new(helper);
        self
    }

    /// Parses in this process. For tests that are not the ader binary; a file that overflows the stack ends
    /// the process.
    #[must_use]
    pub fn parsing_in_process(mut self) -> Self {
        self.parser = Pool::in_process();
        self
    }

    /// The process id of the parser worker, while one runs. For tests that look at what it inherits.
    #[doc(hidden)]
    pub fn parser_pid(&self) -> Option<u32> {
        self.parser.pid()
    }

    /// The process id of the worker started last. For tests.
    #[doc(hidden)]
    pub fn last_parser_pid(&self) -> Option<u32> {
        self.parser.last_pid()
    }

    /// Files sent to a worker so far. For tests.
    #[doc(hidden)]
    pub fn parser_requests(&self) -> u64 {
        self.parser.requests()
    }

    /// Files a worker died on, or answered wrongly for, so far. For tests.
    #[doc(hidden)]
    pub fn parser_crashes(&self) -> u64 {
        self.parser.crashes()
    }

    /// Holds a call of this provider at `at` until the call is over. For tests.
    #[doc(hidden)]
    pub fn hold_call(&self, at: Option<HoldAt>) {
        self.parser.hold_call(at);
    }

    /// Whether a call is held (see [`CodeProvider::hold_call`]). For tests.
    #[doc(hidden)]
    pub fn call_is_held(&self) -> bool {
        self.parser.call_is_held()
    }

    /// Makes the name guard always find the files by `way` (`None`: by whichever is cheaper). For tests.
    #[doc(hidden)]
    pub fn force_name_guard(&self, way: Option<NameGuard>) {
        let code = match way {
            None => 0,
            Some(NameGuard::Reaching) => 1,
            Some(NameGuard::Counting) => 2,
        };
        self.guard.forced.store(code, Ordering::Relaxed);
    }

    /// How often the name guard found the files by reach and by the files that spell the name. For tests.
    #[doc(hidden)]
    pub fn name_guard_selections(&self) -> (u64, u64) {
        (self.guard.reaching.load(Ordering::Relaxed), self.guard.counting.load(Ordering::Relaxed))
    }

    /// Makes the next start of a worker fail as if its thread could not be created. For tests.
    #[doc(hidden)]
    pub fn fail_next_parser_thread(&self) {
        self.parser.fail_next_thread();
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
        let key =
            (meta.len(), meta.modified().map_err(|_| self.graph_missing())?, changed(&meta), meta.ino());
        let mut slot = self.loaded.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(loaded) = slot.as_ref().filter(|l| l.key == key) {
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
            key,
            graph,
            sources: Mutex::default(),
            index: Mutex::new(None),
            baseline: Mutex::new(None),
            seen: Mutex::new(self.read_seen((bytes.len() as u64, modified))),
            clean: Mutex::default(),
        });
        *slot = Some(Arc::clone(&loaded));
        Ok(loaded)
    }

    /// Whether `draht-tools kg build` would index `rel`, which is not in the graph. Its rules, from
    /// `draht-kg.cjs`: in a git checkout (a `.git` in the root) git's own list decides, so hidden
    /// directories and `dist` count, `.gitignore` files apply and `.ignore` files do not; elsewhere a
    /// directory walk skips hidden directories and the names in [`KG_IGNORES`] and honours no ignore file.
    /// Never `node_modules` or `.git`. A force-added file can be invisible to this walk (see `git_inputs`).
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

    /// The seals of an earlier visit to this graph, when the graph is the one they are of.
    fn read_seen(&self, graph: (u64, SystemTime)) -> Seen {
        let path = self.sandbox.root().join(SEEN);
        // The directory has to be the one ader keeps, not a link to another: nothing is read through one.
        if !fs::symlink_metadata(self.sandbox.root().join(STATE)).is_ok_and(|m| m.is_dir()) {
            return Seen::default();
        }
        let Ok(file) = open_regular(OpenOptions::new().read(true), &path) else { return Seen::default() };
        let mut bytes = Vec::new();
        if file.take(SEEN_MAX).read_to_end(&mut bytes).is_err() {
            return Seen::default();
        }
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else { return Seen::default() };
        let since = graph.1.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
        if value["graph"] != json!([graph.0, since.as_secs(), since.subsec_nanos()]) {
            return Seen::default();
        }
        let mut seen = Seen::default();
        for (rel, seal) in value["files"].as_object().into_iter().flatten() {
            let field = |n: usize| seal.get(n).and_then(Value::as_u64);
            if let (Some(len), Some(secs), Some(nanos), Some(hash)) = (field(0), field(1), field(2), field(3))
            {
                let nanos = u32::try_from(nanos).unwrap_or(0);
                seen.files.insert(rel.clone(), Seal { len, secs, nanos, hash });
            }
        }
        seen
    }

    /// Writes what the visits saw, if there is something new. A failure is not an error: without the file a
    /// change of metadata is stale, which is the cautious answer.
    fn persist(&self, loaded: &Loaded) {
        let mut seen = loaded.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if !seen.dirty {
            return;
        }
        let since = loaded.stamp.1.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
        let files: Map<String, Value> = seen
            .files
            .iter()
            .map(|(rel, s)| (rel.clone(), json!([s.len, s.secs, s.nanos, s.hash])))
            .collect();
        let document = json!({
            "graph": [loaded.stamp.0, since.as_secs(), since.subsec_nanos()],
            "files": files,
        });
        // `state_dir` refuses a link in place of the directory. The temporary file is made exclusively, and
        // `open_regular` does not follow a link either, so a name a script planted there is not written through;
        // a link at the final name is not replaced.
        // Nothing is made in the project's directory for this: a directory made after the graph is a change of it.
        if !fs::symlink_metadata(self.sandbox.root().join(STATE)).is_ok_and(|m| m.is_dir()) {
            return;
        }
        let Ok(dir) = state_dir(self.sandbox.root()) else { return };
        let temporary = dir.join(format!("code-seen.{}.tmp", std::process::id()));
        let finished = dir.join("code-seen.json");
        let Ok(mut file) =
            open_regular(OpenOptions::new().write(true).create_new(true).mode(0o600), &temporary)
        else {
            return;
        };
        let plain = || fs::symlink_metadata(&finished).map_or(true, |m| m.is_file());
        let written = serde_json::to_vec(&document).ok().is_some_and(|bytes| {
            file.write_all(&bytes).is_ok() && plain() && fs::rename(&temporary, &finished).is_ok()
        });
        if written {
            seen.dirty = false;
        } else {
            let _ = fs::remove_file(&temporary);
        }
    }

    /// Fails when the project is not what the graph was made from: a file it describes is gone or changed
    /// after the graph was written, a file kg would index now is not in it, or a file that decides how
    /// modules resolve or which files count (manifests, tsconfig, ignore files) changed. A file kg would
    /// index that the graph lacks, though it is older than the graph, is a left-out file when kg's own
    /// rules explain it (see [`Coverage`]) and a stale graph when they do not: a copy or a move keeps its
    /// mtime. Only files the call may read count, and none is named otherwise. The configs are judged by
    /// `ctime_rule`, which keeps no state between calls.
    fn check_fresh(&self, loaded: &Loaded, ctx: &CallContext<'_>) -> Result<Observed, HostError> {
        let written = loaded.stamp.1;
        let root = self.sandbox.root();
        let mut stale: Vec<String> = Vec::new();
        let mut files: BTreeMap<String, Stamp> = BTreeMap::new();
        // Files whose inode changed after the graph was written although their mtime did not: a copy that kept
        // its time, or a change of mode. Their content is compared with what an earlier visit saw.
        let mut suspects: Vec<Suspect> = Vec::new();
        let mut clean: BTreeSet<String> = BTreeSet::new();
        // The directories of the files kg indexed, and those the walk goes through: a change of one is a file
        // added, removed or put in the place of another.
        let mut dirs: BTreeSet<String> = BTreeSet::new();
        let mut inputs: BTreeSet<String> = BTreeSet::new();
        // Check the inputs beside the outputs, even where kg's ordinary walk skips the directory.
        let output = self.graph_path.rsplit_once('/').map_or("", |(dir, _)| dir);
        dirs.insert(output.to_owned());
        for (n, file) in loaded.graph.files.iter().enumerate() {
            alive(ctx, n)?;
            dirs.insert(file.rsplit_once('/').map_or("", |(dir, _)| dir).to_owned());
            // A file that is a link is held to the rule as its path is: the link may be set to another file.
            if fs::symlink_metadata(root.join(file)).is_ok_and(|m| m.is_symlink()) {
                inputs.insert(file.clone());
            }
            match fs::metadata(root.join(file)).and_then(|m| Ok((m.len(), m.modified()?, changed(&m)))) {
                Ok((len, modified, inode)) => {
                    if modified > written {
                        stale.push(format!("`{file}` changed"));
                    } else if inode.is_some_and(|c| c > written) {
                        suspects.push(Suspect { rel: file.clone(), len, modified });
                    } else {
                        clean.insert(file.clone());
                    }
                    files.insert(file.clone(), Stamp { len, modified, hash: 0 });
                }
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
            if name == "node_modules" || name == ".git" || (e.depth() == 1 && is_dir && name == STATE) {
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
        let mut coverage = Coverage::default();
        // Script files that kg indexed or would index and the caller may not read, by path and never shown: the
        // walk and the graph each know some that the other does not.
        let mut unreadable: BTreeSet<&str> =
            loaded.graph.hidden.iter().map(String::as_str).filter(|f| is_script(f)).collect();
        let mut walked_unreadable: Vec<String> = Vec::new();
        let mut walked_inputs = 0usize;
        let mut aliases = Aliases::default();
        let mut walked: BTreeSet<String> = BTreeSet::new();
        let mut chain = Chain::new(ctx);
        let mut missing: Vec<(String, u64, SystemTime)> = Vec::new();
        for (n, entry) in builder.build().flatten().enumerate() {
            alive(ctx, n)?;
            let path = entry.path();
            if entry.file_type().is_some_and(|t| t.is_dir()) {
                if let Ok(rel) = path.strip_prefix(root) {
                    dirs.insert(rel.to_string_lossy().into_owned());
                }
                continue;
            }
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
            let rel = rel.to_string_lossy().into_owned();
            if self.sandbox.check_read(&rel).is_err() {
                if is_script(&rel) {
                    walked_unreadable.push(rel);
                }
                continue;
            }
            let modified = metadata.modified().ok();
            if indexed {
                walked.insert(rel.clone());
                if !loaded.graph.files.contains(&rel) {
                    missing.push((rel, metadata.len(), modified.unwrap_or(SystemTime::UNIX_EPOCH)));
                }
            }
        }
        // The manifests, configs and ignore files of each directory are looked for by name where they may be, not
        // in what the walk lists: a link, or a file that git ignores and kg has indexed, is one too. A name that
        // is not there is the directory's (the rule judges it).
        for (n, dir) in dirs.iter().enumerate() {
            alive(ctx, n)?;
            for name in INPUTS {
                let rel = if dir.is_empty() { name.to_owned() } else { format!("{dir}/{name}") };
                if fs::symlink_metadata(root.join(&rel)).is_err() {
                    continue;
                }
                inputs.insert(rel.clone());
                if !NAMING_INPUTS.contains(&name) {
                    continue;
                }
                let Some(metadata) = fs::metadata(root.join(&rel)).ok().filter(|m| m.is_file()) else {
                    continue;
                };
                if self.sandbox.check_read(&rel).is_err() {
                    aliases.any = true;
                    aliases.unreadable = true;
                    // What it says about names is not covered by the answers, whichever way its path is told.
                    walked_inputs += 1;
                    continue;
                }
                let mut learned = false;
                if metadata.len() <= self.limit.bytes() {
                    if let Ok((bytes, _)) = self.read_bounded(&rel, &|why| HostError::new(why)) {
                        Self::learn(&mut aliases, name, &bytes);
                        if matches!(name, "tsconfig.json" | "jsconfig.json") {
                            self.learn_suffixes(&rel, &bytes, &mut aliases, &mut chain)?;
                        }
                        learned = true;
                    }
                }
                // An input that was not read says nothing, which is not the same as saying nothing is there.
                if !learned {
                    aliases.any = true;
                    aliases.unreadable = true;
                }
                if metadata.modified().is_ok_and(|m| m > written) {
                    stale.push(format!("`{rel}` changed"));
                }
            }
        }
        unreadable.extend(walked_unreadable.iter().map(String::as_str));
        coverage.unreadable = unreadable.len() + walked_inputs;
        if self.may_have_lost_config(output, written, &chain)? {
            stale.push(format!("an input may have been removed from `{}`", self.shown(output)));
        }
        inputs.extend(chain.looked.iter().cloned());
        inputs.extend(self.git_inputs());
        inputs.extend(dirs.iter().cloned());
        self.ctime_rule(written, &inputs, ctx, &mut stale)?;
        {
            let seen = loaded.seen.lock().unwrap_or_else(PoisonError::into_inner);
            for suspect in suspects {
                alive(ctx, 0)?;
                match seen.files.get(&suspect.rel) {
                    Some(seal) if seal.is_of(suspect.len, suspect.modified) => {
                        let hash = self
                            .read_bounded(&suspect.rel, &|why| HostError::new(why))
                            .ok()
                            .map(|(bytes, _)| hash_of(&bytes));
                        if hash != Some(seal.hash) {
                            stale.push(format!("`{}` changed", suspect.rel));
                        }
                    }
                    Some(_) => stale.push(format!("`{}` changed", suspect.rel)),
                    None => {
                        stale.push(format!(
                            "`{}` changed (only its metadata is newer than the graph, and its content cannot be compared with an earlier visit)",
                            suspect.rel
                        ));
                    }
                }
            }
        }
        *loaded.clean.lock().unwrap_or_else(PoisonError::into_inner) = clean;
        let mut baseline = loaded.baseline.lock().unwrap_or_else(PoisonError::into_inner);
        for (rel, len, modified) in missing {
            let new_to_the_call = baseline.as_ref().is_some_and(|b| !b.walked.contains(&rel));
            if modified > written || new_to_the_call {
                stale.push(format!("`{rel}` was added"));
            } else if len > KG_MAX_CHARS
                || loaded.graph.files.len() >= KG_MAX_FILES
                || !rel.is_ascii()
                || loaded.graph.file_ids.contains(&kg_id(&rel))
            {
                if is_script(&rel) {
                    coverage.unindexed += 1;
                }
            } else {
                stale.push(format!("`{rel}` is not in the graph"));
            }
        }
        match baseline.as_ref() {
            Some(before) => {
                for (rel, now) in &files {
                    if before.files.get(rel).is_some_and(|then| then != now) {
                        stale.push(format!("`{rel}` changed"));
                    }
                }
            }
            None => *baseline = Some(Baseline { walked, files }),
        }
        drop(baseline);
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
        stale.sort();
        stale.dedup();
        if stale.is_empty() {
            return Ok(Observed { coverage, aliases });
        }
        Err(self.stale(&stale))
    }

    /// The rule for what decides how modules resolve, which no state kept between calls is trusted for. The
    /// graph was built by the time `written` (the graph file's own modification time). Every path in
    /// `paths` (the configs and ignore files that exist, the directories the walk went through and those that hold
    /// the graph's files, each config an `extends` leads to, found or not, what git excludes by, and, after the
    /// index is built, what the resolver looked at) is followed from the project's root one name at a time, and
    /// each entry on the way (a directory, a link by itself, what a link leads to, up to the end) must have a
    /// change time not after `written`. Where a name is not there the entry before it is the nearest, and it
    /// counts: a link that dangles is that entry. The change time of an inode cannot be set from a program, and
    /// moves with a deletion, a rename, a replaced directory or link, a file put back with its old time. It also
    /// moves with a change that is none of these (a file added to a directory): then the graph is stale as well, and
    /// a rebuild settles it. The outputs and their directory are handled separately. A mount is no entry that
    /// a change time can show.
    fn ctime_rule<'a>(
        &self,
        written: SystemTime,
        paths: impl IntoIterator<Item = &'a String>,
        ctx: &CallContext<'_>,
        stale: &mut Vec<String>,
    ) -> Result<(), HostError> {
        let mut times = Times {
            root: self.sandbox.root(),
            written,
            exempt: self.kg_outputs(),
            seen: HashMap::new(),
            after: BTreeSet::new(),
        };
        for (n, path) in paths.into_iter().enumerate() {
            alive(ctx, n)?;
            times.path(path, 0);
        }
        for path in times.after {
            stale.push(format!("`{}` changed after the graph was made", self.shown(&path)));
        }
        Ok(())
    }

    /// kg publishes each output by rename. The directory's ctime can be later than both files.
    fn kg_outputs(&self) -> Vec<String> {
        let dir = self.graph_path.rsplit_once('/').map_or("", |(dir, _)| dir);
        let report = if dir.is_empty() { REPORT.to_owned() } else { format!("{dir}/{REPORT}") };
        vec![self.graph_path.clone(), report, dir.to_owned()]
    }

    /// The graph names sources, but not configs. Even on a first visit we must catch a config removed
    /// beside the graph. A directory edit newer than every remaining file can be such a removal.
    /// An addition or kg's final rename leaves a file with at least that change time. Subdirectories
    /// do not count here: e.g. writing the source cache updates `.ader` on a first visit.
    fn may_have_lost_config(
        &self,
        dir: &str,
        written: SystemTime,
        chain: &Chain<'_>,
    ) -> Result<bool, HostError> {
        let path = self.sandbox.root().join(dir);
        let Ok(meta) = fs::metadata(&path) else { return Ok(true) };
        let Ok(edit) = meta.modified() else { return Ok(true) };
        if edit <= written {
            return Ok(false);
        }
        // A later rename of the report cannot account for a missing input named by `extends`.
        for (n, base) in chain.looked.iter().enumerate() {
            alive(chain.ctx, n)?;
            if base.rsplit_once('/').map_or("", |(parent, _)| parent) == dir
                && !chain.files.contains_key(base)
                && !self.sandbox.root().join(base).exists()
            {
                return Ok(true);
            }
        }
        if changed(&meta) != Some(edit) {
            return Ok(false);
        }
        let Ok(entries) = fs::read_dir(path) else { return Ok(true) };
        for (n, entry) in entries.enumerate() {
            alive(chain.ctx, n)?;
            if entry.and_then(|e| e.metadata()).is_ok_and(|m| !m.is_dir() && changed(&m) >= Some(edit)) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// What the call tells the model when the project is not what the graph was made from.
    fn stale(&self, why: &[String]) -> HostError {
        error(
            "graph_stale",
            format!("the code graph `{}` is out of date: {}", self.graph_path, listed(why)),
            &self.rebuild_hint(),
        )
    }

    fn rebuild_hint(&self) -> String {
        format!(
            "The project is not what the graph was made from: rebuild with `draht-tools kg build`; if the graph did not change, `touch {}`; then call again, or read the files directly.",
            self.graph_path
        )
    }

    /// Inputs to the Git file list besides `.gitignore`. A force-add can put an ignored source in the
    /// project without touching its directory, contents or ignore rules. A newer index invalidates
    /// the graph conservatively, without running Git or decoding its index.
    fn git_inputs(&self) -> Vec<String> {
        let root = self.sandbox.root();
        let marker = root.join(".git");
        if !marker.exists() {
            return Vec::new();
        }
        let git_dir = if marker.is_file() {
            crate::gitconfig::gitdir_from_file(&marker).map(PathBuf::from)
        } else {
            None
        };
        let index = git_dir.unwrap_or_else(|| PathBuf::from(".git")).join("index");
        let mut found = vec![".git/info/exclude".to_owned(), index.to_string_lossy().into_owned()];
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let configs = [
            root.join(".git/config"),
            home.as_ref().map(|h| h.join(".gitconfig")).unwrap_or_default(),
            home.as_ref().map(|h| h.join(".config/git/config")).unwrap_or_default(),
        ];
        let mut named: Option<String> = None;
        for config in configs.iter().filter(|c| !c.as_os_str().is_empty()) {
            let Ok(file) = open_regular(OpenOptions::new().read(true), config) else { continue };
            let mut text = String::new();
            if file.take(1 << 20).read_to_string(&mut text).is_err() {
                continue;
            }
            for line in text.lines() {
                let line = line.trim();
                let Some((key, value)) = line.split_once('=') else { continue };
                if key.trim().eq_ignore_ascii_case("excludesfile") {
                    named = Some(value.trim().trim_matches('"').to_owned());
                }
            }
        }
        let place = match named {
            Some(path) => match path.strip_prefix("~/") {
                Some(rest) => home.as_ref().map(|h| h.join(rest)),
                None => Some(PathBuf::from(path)).filter(|p| p.is_absolute()),
            },
            None => std::env::var_os("XDG_CONFIG_HOME")
                .map(|x| PathBuf::from(x).join("git/ignore"))
                .or_else(|| home.as_ref().map(|h| h.join(".config/git/ignore"))),
        };
        found.extend(place.map(|p| p.to_string_lossy().into_owned()));
        found
    }

    /// What the resolver looked at to build `index`, held to the graph's time on every call that the index serves.
    fn check_probed(&self, loaded: &Loaded, index: &Index, ctx: &CallContext<'_>) -> Result<(), HostError> {
        let mut stale = Vec::new();
        self.ctime_rule(loaded.stamp.1, &index.probed, ctx, &mut stale)?;
        if stale.is_empty() {
            return Ok(());
        }
        Err(self.stale(&stale))
    }

    /// `rel` as an answer may show it: the root as `.`, and a path the caller may not read not at all.
    fn shown(&self, rel: &str) -> String {
        if rel.is_empty() {
            ".".to_owned()
        } else if self.sandbox.check_read(rel).is_ok() {
            rel.to_owned()
        } else {
            "a path this call may not read".to_owned()
        }
    }

    /// The `moduleSuffixes` of the config `rel`, its own or else the ones it inherits: a config that cannot be read, or
    /// that extends a package or something that cannot be followed, makes any name possible, as a broken one does.
    /// Every config its `extends` lead to is looked for first (see `collect`). Errors when the call is stopped or
    /// the chains are beyond the cap.
    fn learn_suffixes(
        &self,
        rel: &str,
        bytes: &[u8],
        aliases: &mut Aliases,
        chain: &mut Chain<'_>,
    ) -> Result<(), HostError> {
        let config = serde_json::from_str::<Value>(&jsonc(&String::from_utf8_lossy(bytes)));
        let Ok(config) = config else { return Ok(()) };
        self.collect(rel, &config, chain)?;
        let found = self.suffixes_of(&mut vec![rel.to_owned()], &config, chain);
        due(chain.ctx)?;
        match found {
            Ok(listed) => {
                let listed = listed.unwrap_or_default();
                aliases.suffixes.extend(listed.iter().map(|s| fold(s)));
                aliases.spelled_suffixes.extend(listed);
            }
            Err(()) => {
                aliases.any = true;
                aliases.unreadable = true;
            }
        }
        Ok(())
    }

    /// Looks for every config that the `extends` of `rel`, and of those, lead to, breadth first, each once whatever
    /// the number of ways to it and to no depth: each is an input of the graph's basis, whichever of them says the
    /// option. Only a relative `extends` is followed. `chain.looked` has the paths looked for, those that are not
    /// there too.
    fn collect(&self, rel: &str, config: &Value, chain: &mut Chain<'_>) -> Result<(), HostError> {
        let mut queue: VecDeque<(String, Vec<String>)> = VecDeque::new();
        queue.push_back((rel.to_owned(), extends_of(config)));
        while let Some((from, entries)) = queue.pop_front() {
            for entry in entries {
                due(chain.ctx)?;
                let Some(candidates) = candidates_of(&from, &entry) else { continue };
                if candidates.iter().any(|c| chain.files.contains_key(c)) {
                    continue;
                }
                for candidate in candidates {
                    if !chain.looked.insert(candidate.clone()) {
                        continue;
                    }
                    let Ok((bytes, _)) = self.read_bounded(&candidate, &|why| HostError::new(why)) else {
                        continue;
                    };
                    let parsed = serde_json::from_str::<Value>(&jsonc(&String::from_utf8_lossy(&bytes))).ok();
                    if let Some(parsed) = &parsed {
                        queue.push_back((candidate.clone(), extends_of(parsed)));
                    }
                    chain.files.insert(candidate, parsed);
                    if chain.files.len() > MAX_CHAIN {
                        return Err(error(
                            "config_chain_too_large",
                            format!(
                                "the configs that `{}` extends are more than {MAX_CHAIN}",
                                self.shown(rel)
                            ),
                            "Shorten the chains of `extends`, or read the files directly.",
                        ));
                    }
                    break;
                }
            }
        }
        Ok(())
    }

    /// The `moduleSuffixes` of a config: its own, which replaces the ones it extends (as every compiler option does),
    /// or those of the last of its `extends` that has any; `None` when no config of the chain sets them. Only a
    /// relative `extends` is followed. `Err` when the answer could be in a file that is not followed or read.
    fn suffixes_of(
        &self,
        stack: &mut Vec<String>,
        config: &Value,
        chain: &mut Chain<'_>,
    ) -> Result<Option<Vec<String>>, ()> {
        let own = config
            .pointer("/compilerOptions/moduleSuffixes")
            .and_then(Value::as_array)
            .map(|own| own.iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>());
        let extends: Vec<&str> = match config.get("extends") {
            None => return Ok(own),
            Some(Value::String(one)) => vec![one.as_str()],
            Some(Value::Array(list)) => {
                list.iter().map(|e| e.as_str().ok_or(())).collect::<Result<_, _>>()?
            }
            Some(_) => return Err(()),
        };
        // The last of the `extends` that sets the option wins; one that cannot be read before it is found may have.
        let mut inherited: Option<Vec<String>> = None;
        let mut blocked = false;
        for entry in extends.iter().rev() {
            let found = self.extended(stack, entry, chain);
            match found {
                Ok(Some(listed)) if inherited.is_none() && !blocked => inherited = Some(listed),
                Ok(_) => {}
                Err(()) => blocked |= inherited.is_none(),
            }
        }
        match own.or(inherited) {
            Some(listed) => Ok(Some(listed)),
            None if blocked => Err(()),
            None => Ok(None),
        }
    }

    /// The `moduleSuffixes` of the config that `entry` (an `extends` of the top of `stack`) names, out of what
    /// `collect` found.
    fn extended(
        &self,
        stack: &mut Vec<String>,
        entry: &str,
        chain: &mut Chain<'_>,
    ) -> Result<Option<Vec<String>>, ()> {
        chain.steps += 1;
        if chain.steps > MAX_STEPS || stack.len() >= MAX_DEPTH {
            return Err(());
        }
        let candidates = candidates_of(stack.last().map_or("", String::as_str), entry).ok_or(())?;
        if candidates.iter().any(|c| stack.contains(c)) {
            return Err(());
        }
        if let Some(done) = candidates.iter().find_map(|c| chain.memo.get(c)) {
            return Ok(done.clone());
        }
        let (path, parsed) =
            candidates.iter().find_map(|c| chain.files.get(c).map(|p| (c.clone(), p.clone()))).ok_or(())?;
        stack.push(path.clone());
        let result = parsed.map_or(Err(()), |parsed| self.suffixes_of(stack, &parsed, chain));
        stack.pop();
        if let Ok(done) = &result {
            chain.memo.insert(path, done.clone());
        }
        result
    }

    /// What the manifests and tsconfigs say about names that are not paths.
    fn learn(aliases: &mut Aliases, name: &str, bytes: &[u8]) {
        match name {
            "package.json" => {
                match serde_json::from_slice::<Value>(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes)) {
                    Ok(manifest) => {
                        if let Some(package) = manifest.get("name").and_then(Value::as_str) {
                            aliases.wordless |= name_words(package).is_empty();
                            aliases.names.insert(package.to_owned());
                        }
                    }
                    Err(_) => {
                        aliases.any = true;
                        aliases.unreadable = true;
                    }
                }
            }
            "tsconfig.json" | "jsconfig.json" => {
                // JSON with comments and trailing commas: what it holds is read, and what cannot be read is not known.
                let text = String::from_utf8_lossy(bytes);
                match serde_json::from_str::<Value>(&jsonc(&text)) {
                    Ok(_) => {}
                    Err(_) => {
                        aliases.any = true;
                        aliases.unreadable = true;
                    }
                }
                if ["\"paths\"", "\"baseUrl\"", "\"extends\"", "\"rootDirs\""]
                    .iter()
                    .any(|k| text.contains(k))
                {
                    aliases.any = true;
                }
            }
            _ => {}
        }
    }

    fn source(&self, loaded: &Loaded, ctx: &CallContext<'_>, file: &str) -> Result<Arc<Script>, HostError> {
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
        let (bytes, modified) = self.read_bounded(file, &unreadable)?;
        if loaded.clean.lock().unwrap_or_else(PoisonError::into_inner).contains(file) {
            let mut seen = loaded.seen.lock().unwrap_or_else(PoisonError::into_inner);
            if !seen.record(file, bytes.len() as u64, modified, hash_of(&bytes)) {
                return Err(error(
                    "graph_stale",
                    format!(
                        "the code graph `{}` is out of date: `{file}` is not the file an earlier visit read",
                        self.graph_path
                    ),
                    &self.rebuild_hint(),
                ));
            }
        }
        let lookup = || loaded.sources.lock().unwrap_or_else(PoisonError::into_inner).get(file).cloned();
        let publish = |parsed: &Arc<Script>| {
            loaded
                .sources
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(file.to_owned(), Arc::clone(parsed));
        };
        self.parser.parse(
            file,
            &String::from_utf8_lossy(&bytes),
            ctx,
            &Cache { lookup: &lookup, publish: &publish },
        )
    }

    /// The index over every script file of the graph, built once per graph.
    fn index(
        &self,
        loaded: &Loaded,
        ctx: &CallContext<'_>,
        aliases: &Aliases,
    ) -> Result<Arc<Index>, HostError> {
        if let Some(index) = loaded.index.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            return Ok(Arc::clone(index));
        }
        let root = self.sandbox.root();
        let root_path = root.to_string_lossy().into_owned();
        // What the resolver looked at, as the paths the freshness rule needs: the directory of each path (where a
        // path that is not there would be), each directory found, each manifest or config found, and each link,
        // dangling or not.
        let mut probes: BTreeSet<String> = BTreeSet::new();
        let mut probe = |path: &str| {
            probes.insert(path.rsplit_once('/').map_or("", |(dir, _)| dir).to_owned());
            let name = path.rsplit('/').next().unwrap_or(path);
            let found = match fs::metadata(root.join(path)) {
                Ok(m) if m.is_file() => Probe::File,
                Ok(m) if m.is_dir() => Probe::Dir,
                _ => Probe::Missing,
            };
            if found == Probe::Dir
                || (found == Probe::File && INPUTS.contains(&name))
                || fs::symlink_metadata(root.join(path)).is_ok_and(|m| m.is_symlink())
            {
                probes.insert(path.to_owned());
            }
            found
        };
        let mut dirs: HashMap<String, DirNames> = HashMap::new();
        for file in loaded.graph.files.iter().filter(|f| is_script(f)) {
            let names: Vec<Vec<String>> =
                file_names(file, &aliases.suffixes, false).into_iter().filter(|n| !n.is_empty()).collect();
            if !names.is_empty() {
                let dir = file.rsplit_once('/').map_or("", |(dir, _)| dir);
                dirs.entry(dir.to_owned()).or_default().add(file, names);
            }
        }
        let siblings =
            |dir: &str, words: &[String]| dirs.get(dir).map_or_else(Vec::new, |d| d.matching(words));
        let mut resolved: HashMap<(String, String), Resolution> = HashMap::new();
        let mut index = Index::default();
        let mut transient = false;
        for file in loaded.graph.files.iter().filter(|f| is_script(f)) {
            due(ctx)?;
            let source = self.source(loaded, ctx, file)?;
            transient |= source.transient;
            let dir = file.rsplit_once('/').map_or("", |(dir, _)| dir).to_owned();
            if source.parse_error {
                index.unparsed.insert(file.clone());
                // A file that may name the project by its package: it may import anything in it.
                let spells = |name: &String| {
                    let words = name_words(name);
                    !words.is_empty() && source.spells_all_lower(&words)
                };
                if aliases.wordless || aliases.unreadable || aliases.names.iter().any(spells) {
                    index.unparsed_anywhere.insert(file.clone());
                }
            }
            // `opaque`: a statement that can take the default export or any export of a module.
            let mut add = |spec: &str, line: u32, usage: Use, opaque: bool| {
                let found = resolved
                    .entry((dir.clone(), spec.to_owned()))
                    .or_insert_with(|| {
                        resolve_with(file, spec, &root_path, &aliases.spelled_suffixes, &mut probe, &siblings)
                    })
                    .clone();
                match found {
                    Resolution::File(target) => {
                        index.placed.insert((target.clone(), file.clone(), line));
                        index.by_target.entry(target).or_default().push((file.clone(), usage))
                    }
                    Resolution::Ambiguous(targets) => {
                        index.linkable.insert(file.clone());
                        for target in targets {
                            index.ambiguous.entry(target).or_default().insert((file.clone(), line));
                        }
                    }
                    Resolution::Missing => {
                        index.linkable.insert(file.clone());
                        if opaque {
                            index.unresolved.insert(file.clone());
                        }
                        // A path that names nothing may still name a file by its words.
                        index.unresolved_paths.push((file.clone(), spec.to_owned(), line));
                    }
                    Resolution::Bare => {
                        if aliases.could_be_a_file(spec) {
                            index.linkable.insert(file.clone());
                            index.maybe_project.push((file.clone(), line));
                            if opaque {
                                index.unresolved.insert(file.clone());
                            }
                        } else {
                            index.external.insert((file.clone(), line));
                        }
                    }
                }
            };
            for import in &source.imports {
                add(&import.spec, import.line, Use::Import(import.clone()), import.imports_default());
            }
            for reexport in &source.reexports {
                add(&reexport.spec, reexport.line, Use::Reexport(reexport.clone()), true);
            }
            for (spec, line) in &source.whole_module {
                add(spec, *line, Use::Whole(*line, source.star_as.contains(&(spec.clone(), *line))), true);
            }
            for (spec, line) in &source.dynamic {
                add(spec, *line, Use::Dynamic(*line), true);
            }
            index.explicit.insert(file.clone(), source.explicit_exports());
            index.scripts.push((file.clone(), source));
        }
        index.resolved = resolved;
        index.look_up();
        index.suffixes = aliases.suffixes.clone();
        index.unresolved_paths.sort();
        index.unresolved_paths.dedup();
        for (n, (_, spec, _)) in index.unresolved_paths.iter().enumerate() {
            let words: HashSet<String> = name_words(spec).into_iter().collect();
            for word in &words {
                index.unresolved_words.entry(word.clone()).or_default().push(n as u32);
            }
            index.unresolved_spelled.push(words);
        }
        index.failed = index.unparsed.iter().cloned().collect();
        for (n, failed) in index.failed.iter().enumerate() {
            let Some(source) = index.by_file.get(failed).map(|at| &index.scripts[*at].1) else { continue };
            if index.unparsed_anywhere.contains(failed) || source.has_dotted_specifier() {
                index.failed_always.push(failed.clone());
            }
            for word in source.lower_words() {
                index.failed_words.entry(word.clone()).or_default().push(n as u32);
            }
        }
        // The graph says that a file imports another at a line, and the statement there names a package that no
        // manifest or config here answers to, and no statement of the importer places that file at the line. Whether
        // the project changed is the freshness rule's to say, so this is no staleness: it is a reference that this
        // resolver cannot explain, and the file's exports are then uncertain (`graph_edge`). A statement that resolves
        // to no one file (several may be meant, or none can be found) may be the one that made it: the same
        // statement, and the target among the files it may mean (the candidates, or the files whose name its words
        // spell).
        let explained = |target: &String, file: &String, line: u32| {
            index.ambiguous.get(target).is_some_and(|places| places.contains(&(file.clone(), line)))
                || index.unresolved_paths.iter().enumerate().any(|(n, (importer, _, at))| {
                    importer == file
                        && *at == line
                        && import_names(target, &index.suffixes)
                            .iter()
                            .any(|words| words.iter().all(|w| index.unresolved_spelled[n].contains(w)))
                })
        };
        let mut edges: Vec<(String, String)> = Vec::new();
        for (target, from) in &loaded.graph.file_in {
            for edge in from.iter().filter(|e| {
                e.file != *target
                    && index.external.contains(&(e.file.clone(), e.line))
                    && !index.placed.contains(&(target.clone(), e.file.clone(), e.line))
                    && !explained(target, &e.file, e.line)
            }) {
                edges.push((target.clone(), edge.file.clone()));
            }
        }
        for (target, importer) in edges {
            index.graph_edges.entry(target).or_default().insert(importer);
        }
        index.probed = probes;
        let index = Arc::new(index);
        // An index that holds what a worker that answered wrongly made of a file is this call's alone: another
        // call would take it for the file.
        if !transient {
            *loaded.index.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&index));
        }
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
            // Each reason that holds is reported: a file may be unreadable and also import dynamically.
            for edge in edges {
                if edge.kind == FileEdgeKind::DynamicImport {
                    found.entry(edge.file.clone()).or_default().insert("dynamic_import");
                }
                if index.unparsed.contains(&edge.file) {
                    // The graph says this file imports the target, and the file could not be read: any of its
                    // statements may be a use of any export.
                    found.entry(edge.file.clone()).or_default().insert("importer_unparsed");
                }
                if index.unresolved.contains(&edge.file) {
                    // The graph says this file imports the target. A statement of it that names a package,
                    // an alias or a directory the scan cannot read may be the one that does, whatever its
                    // other statements say.
                    found.entry(edge.file.clone()).or_default().insert("unresolved_import");
                }
            }
            // Files the parser rejected may name this one without the graph saying so: by the words of its name as a
            // specifier spells them (a stem that is only punctuation is spelled by every file), by a string of dots
            // and slashes, or by the project's package name. Found in the words of the raw text, which need no pairing
            // of quotes or lines and no length: a spelling that cannot be told from an import is one.
            for (importer, _) in
                index.ambiguous.get(target).into_iter().flatten().filter(|(i, _)| i != target)
            {
                found.entry(importer.clone()).or_default().insert("ambiguous_import");
            }
            for failed in index.failed_always.iter().filter(|failed| *failed != target) {
                found.entry(failed.clone()).or_default().insert("importer_unparsed");
            }
            for words in import_names(target, &index.suffixes) {
                // A relative specifier that names no file, and spells this one's name: it may be a way to it.
                let places: Vec<u32> = if words.is_empty() {
                    (0..index.unresolved_paths.len() as u32).collect()
                } else {
                    let lists: Option<Vec<&Vec<u32>>> =
                        words.iter().map(|w| index.unresolved_words.get(w.as_str())).collect();
                    lists.and_then(|l| l.into_iter().min_by_key(|l| l.len())).cloned().unwrap_or_default()
                };
                for n in places {
                    let (importer, _, _) = &index.unresolved_paths[n as usize];
                    if importer != target
                        && words.iter().all(|w| index.unresolved_spelled[n as usize].contains(w))
                    {
                        found.entry(importer.clone()).or_default().insert("unresolved_import");
                    }
                }
                // Looked for through the word that fewest of them spell; a name of no words is spelled by all.
                let candidates: Vec<u32> = if words.is_empty() {
                    (0..index.failed.len() as u32).collect()
                } else {
                    let lists: Option<Vec<&Vec<u32>>> =
                        words.iter().map(|w| index.failed_words.get(w.as_str())).collect();
                    let Some(rarest) = lists.and_then(|l| l.into_iter().min_by_key(|l| l.len())) else {
                        continue;
                    };
                    rarest.clone()
                };
                for n in candidates {
                    let failed = &index.failed[n as usize];
                    let spelled = index
                        .by_file
                        .get(failed)
                        .is_some_and(|at| index.scripts[*at].1.spells_all_lower(&words));
                    if failed != target && spelled {
                        found.entry(failed.clone()).or_default().insert("importer_unparsed");
                    }
                }
            }
            for importer in index.graph_edges.get(target).into_iter().flatten() {
                found.entry(importer.clone()).or_default().insert("graph_edge");
            }
            for (importer, usage) in index.uses_of(target) {
                match usage {
                    Use::Whole(..) => {
                        found.entry(importer.clone()).or_default().insert("namespace_import");
                    }
                    Use::Dynamic(_) => {
                        found.entry(importer.clone()).or_default().insert("dynamic_import");
                    }
                    _ => {}
                }
            }
        }
        found
    }

    /// Imports and re-exports of the exports `names` of `file`, followed through barrels, by the parsed
    /// statements: a default import, a named import under any local name, every statement on its own line.
    /// A barrel is followed once for each set of names it receives, so a cycle of aliases ends but each
    /// way round it is walked. `export *` passes named exports only, and not a name the barrel exports
    /// explicitly itself, which then comes from there.
    fn flow(index: &Index, file: &str, names: &BTreeSet<String>) -> Vec<Reference> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        let mut work = vec![(file.to_owned(), names.clone())];
        while let Some((current, names)) = work.pop() {
            if names.is_empty() || !seen.insert((current.clone(), names.clone())) {
                continue;
            }
            for (importer, usage) in index.uses_of(&current) {
                match usage {
                    Use::Import(import) => {
                        let default = import.has_default && names.contains("default");
                        if default || import.names.iter().any(|(imported, _)| names.contains(imported)) {
                            out.push(Reference {
                                file: importer.clone(),
                                line: import.line,
                                kind: "import",
                                from: None,
                            });
                        }
                    }
                    Use::Reexport(clause) => {
                        let passed: BTreeSet<String> = if clause.star {
                            let own = index.explicit.get(importer);
                            names
                                .iter()
                                .filter(|n| *n != "default" && !own.is_some_and(|own| own.contains(*n)))
                                .cloned()
                                .collect()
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
                                file: importer.clone(),
                                line: clause.line,
                                kind: "re_export",
                                from: None,
                            });
                            work.push((importer.clone(), passed));
                        }
                    }
                    Use::Whole(..) | Use::Dynamic(_) => {}
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// The names the top-level declaration `name` of `file` is exported under; empty when not exported.
    fn export_names(
        &self,
        loaded: &Loaded,
        ctx: &CallContext<'_>,
        file: &str,
        name: &str,
    ) -> Result<BTreeSet<String>, HostError> {
        Ok(self.source(loaded, ctx, file)?.exported_as(name))
    }

    /// Every use of the symbol at `nodes` that the graph and the sources show. The statements the sources
    /// show replace the graph's `imports` edges from the same file: kg keeps one edge per symbol and file
    /// however many statements there are, and misses some forms.
    fn uses(
        loaded: &Loaded,
        index: &Index,
        file: &str,
        nodes: &[usize],
        names: &BTreeSet<String>,
        own_file: bool,
    ) -> Vec<Reference> {
        let flowed = Self::flow(index, file, names);
        let parsed: BTreeSet<&str> =
            flowed.iter().filter(|r| r.kind == "import").map(|r| r.file.as_str()).collect();
        let mut found: Vec<Reference> = nodes
            .iter()
            .flat_map(|n| loaded.graph.incoming[*n].iter())
            .filter(|r| {
                (own_file || r.file != file) && !(r.kind == "import" && parsed.contains(r.file.as_str()))
            })
            .cloned()
            .collect();
        found.extend(flowed);
        found.sort();
        found.dedup();
        found
    }

    /// Who may reach `file`: the files that import it or a barrel of it, by the graph or by the sources, and
    /// the words that name it or a barrel in a module specifier.
    fn reach(loaded: &Loaded, index: &Index, file: &str) -> Reach {
        let mut files = BTreeSet::from([file.to_owned()]);
        let mut work = vec![file.to_owned()];
        while let Some(current) = work.pop() {
            let by_graph = loaded
                .graph
                .file_in
                .get(&current)
                .into_iter()
                .flatten()
                .filter(|e| e.kind == FileEdgeKind::ReExport)
                .map(|e| e.file.clone());
            let by_source = index
                .uses_of(&current)
                .filter(|(_, usage)| matches!(usage, Use::Reexport(_)))
                .map(|(barrel, _)| barrel.clone());
            for barrel in by_graph.chain(by_source) {
                if files.insert(barrel.clone()) {
                    work.push(barrel);
                }
            }
        }
        let mut importers = BTreeSet::new();
        let mut stems = Vec::new();
        for target in &files {
            let by_graph = loaded.graph.file_in.get(target).into_iter().flatten().map(|e| e.file.clone());
            importers.extend(by_graph.chain(index.uses_of(target).map(|(importer, _)| importer.clone())));
            stems.extend(stem_words(target));
        }
        importers.remove(file);
        Reach { files, importers, stems }
    }

    /// Why an export that nothing is seen to use may still be used: where its name is spelled, as
    /// `file:line`. The name guard (see the module docs). The readers above can be wrong; a spelling cannot
    /// be missed by them, since it is found in the raw text. Only a file that may reach `file` counts (see
    /// [`Reach`]): a name that generated or common code spells in a thousand modules would otherwise
    /// make every export uncertain.
    fn spelled(
        loaded: &Loaded,
        index: &Index,
        ctx: &CallContext<'_>,
        reach: &Reach,
        export: &Export<'_>,
        guard: &Selection,
    ) -> Result<Option<String>, HostError> {
        let Export { file, local, declarations, names } = *export;
        let graph = &loaded.graph;
        let mut checked: BTreeSet<&str> =
            names.iter().map(String::as_str).filter(|n| *n != "default").collect();
        if names.contains("default") {
            // A default export has no name of its own to look for; any import of its file may bind it.
            checked.insert(local);
            // An edge of kg that is only a re-export, from a file whose own statements about this one are all
            // `export *`, cannot bind a default: `export *` never passes it.
            let only_star = |importer: &str| {
                let mut uses = index.uses_of(file).filter(|(f, _)| f == importer).peekable();
                uses.peek().is_some() && uses.all(|(_, usage)| matches!(usage, Use::Reexport(c) if c.star))
            };
            let edges = graph
                .file_in
                .get(file)
                .into_iter()
                .flatten()
                .filter(|e| e.file != file && !(e.kind == FileEdgeKind::ReExport && only_star(&e.file)));
            if let Some(edge) = edges.min() {
                return Ok(Some(mention(&edge.file, edge.line)));
            }
            let binding = index.uses_of(file).find(|(_, usage)| !matches!(usage, Use::Reexport(c) if c.star));
            if let Some((importer, usage)) = binding {
                let line = match usage {
                    Use::Import(import) => import.line,
                    Use::Reexport(clause) => clause.line,
                    Use::Whole(line, _) | Use::Dynamic(line) => *line,
                };
                return Ok(Some(mention(importer, line)));
            }
            if let Some((other, line)) = index.maybe_project.iter().find(|(f, _)| f != file) {
                return Ok(Some(mention(other, *line)));
            }
        }
        // A call that cannot finish this loop fails: an export it has not checked is not `unreferenced`.
        // A name that many files spell is looked for among the files that may reach this one instead, which are
        // few: the same files are found, in the same order.
        let mut reaching: Option<Vec<usize>> = None;
        let reach_at_most = reach.reaching_at_most(index);
        for name in &checked {
            let counting = index.counting(graph, name);
            let by_reach = match guard.forced.load(Ordering::Relaxed) {
                1 => true,
                2 => false,
                _ => reach_at_most < counting.len(),
            };
            let counter = if by_reach { &guard.reaching } else { &guard.counting };
            counter.fetch_add(1, Ordering::Relaxed);
            let candidates: &[usize] =
                if by_reach { reaching.get_or_insert_with(|| reach.reaching(index)) } else { &counting };
            for (n, at) in candidates.iter().enumerate() {
                alive(ctx, n)?;
                let (other, source) = &index.scripts[*at];
                if other == file || !reach.may_be_reached_by(index, other, source) {
                    continue;
                }
                if let Some(line) = source.first_mention(name) {
                    if !reach.clears(graph, index, other, source, name) {
                        return Ok(Some(mention(other, line)));
                    }
                }
            }
        }
        let Some(own) = index.by_file.get(file).map(|at| &index.scripts[*at].1) else {
            return Ok(None);
        };
        checked.insert(local);
        for name in checked {
            let (count, in_clauses, declared) = own.own_mentions(name);
            // The declarations, and the export clauses, are the only places the name may be read.
            if count > (declarations as u32).max(declared) + in_clauses {
                return Ok(Some(mention(file, own.first_mention(name).unwrap_or(1))));
            }
        }
        Ok(None)
    }

    fn exports(
        &self,
        loaded: &Loaded,
        index: &Index,
        ctx: &CallContext<'_>,
        coverage: &Coverage,
        unreferenced: Option<bool>,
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
            } else if self.source(loaded, ctx, file)?.commonjs {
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
            let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
            for &at in graph.by_file.get(file).into_iter().flatten() {
                groups.entry(graph.symbols[at].name.clone()).or_default().push(at);
            }
            // The graph lacks declarations that kg skips (the later ones of a line, the later bindings of
            // `export const a = 1, b = 2`); the source has them, and they are listed rather than dropped.
            let mut derived: BTreeMap<String, DeclaredExport> = BTreeMap::new();
            let parsed = self.source(loaded, ctx, file)?;
            for (n, declared) in parsed.declared_exports().into_iter().enumerate() {
                alive(ctx, n)?;
                if !groups.contains_key(&declared.name) {
                    groups.insert(declared.name.clone(), Vec::new());
                    derived.insert(declared.name.clone(), declared);
                }
            }
            let mut opaque: Option<BTreeMap<String, BTreeSet<&'static str>>> = None;
            let mut reach: Option<Reach> = None;
            // A file that is not a program says nothing of what it exports: what the graph has of it is listed.
            let broken = parsed.parse_error;
            for (name, nodes) in groups {
                due(ctx)?;
                let names = self.export_names(loaded, ctx, file, &name)?;
                if names.is_empty() && !broken {
                    continue;
                }
                let (kind, line) = match (nodes.first(), derived.get(&name)) {
                    (Some(&first), _) => (
                        parsed
                            .kind_of(&name)
                            .map_or_else(|| graph.symbols[first].kind.clone(), str::to_owned),
                        nodes
                            .iter()
                            .map(|n| graph.symbols[*n].line)
                            .min()
                            .unwrap_or(graph.symbols[first].line),
                    ),
                    (None, Some(declared)) => (declared.kind.to_owned(), declared.line),
                    (None, None) => continue,
                };
                let mut why: Option<(&'static str, Option<String>)> = None;
                let status = if !broken && !Self::uses(loaded, index, file, &nodes, &names, false).is_empty()
                {
                    "used"
                } else {
                    let opaque = opaque.get_or_insert_with(|| self.opaque_importers(loaded, index, file));
                    let reasons: BTreeSet<&'static str> = opaque.values().flatten().copied().collect();
                    // The exports of the file are not all known, so none of them is called unreferenced.
                    if broken {
                        why = Some(("parse_error", None));
                    } else if parsed.unparsed {
                        why = Some(("unparsed_exports", None));
                    } else if let Some(reason) = reasons.iter().next() {
                        why = Some((*reason, None));
                    } else if !coverage.complete() {
                        why = Some(("coverage_incomplete", None));
                    } else if let Some(at) = {
                        let reach = reach.get_or_insert_with(|| Self::reach(loaded, index, file));
                        let export = Export { file, local: &name, declarations: nodes.len(), names: &names };
                        Self::spelled(loaded, index, ctx, reach, &export, &self.guard)?
                    } {
                        why = Some(("name_mentioned", Some(at)));
                    }
                    if let Some((reason, _)) = &why {
                        let slot = uncertain.entry(file.clone()).or_default();
                        slot.0.extend(reasons);
                        slot.0.insert(reason);
                        slot.1 += 1;
                        "uncertain"
                    } else {
                        "unreferenced"
                    }
                };
                let wanted = match unreferenced {
                    Some(true) => status == "unreferenced",
                    Some(false) => status == "used",
                    None => true,
                };
                if wanted {
                    let mut item = json!({ "symbol": address(file, &name), "kind": kind, "line": line, "status": status });
                    if let Some((reason, at)) = why {
                        item["reason"] = reason.into();
                        if let Some(at) = at {
                            item["at"] = at.into();
                        }
                    }
                    entries.push((file.clone(), line, item));
                }
            }
            // Even when every export that is known is used, the file says it may have more.
            if parsed.parse_error || parsed.unparsed {
                let reason = if parsed.parse_error { "parse_error" } else { "unparsed_exports" };
                uncertain.entry(file.clone()).or_default().0.insert(reason);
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
            "coverage": coverage.json(),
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

    fn references(
        &self,
        loaded: &Loaded,
        index: &Index,
        ctx: &CallContext<'_>,
        coverage: &Coverage,
        raw: &str,
    ) -> Result<Value, HostError> {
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
        // A declaration kg skipped (see `exports`) is still a symbol of the file.
        let derived = if nodes.is_empty() && graph.files.contains(file) && is_script(file) {
            self.source(loaded, ctx, file)?.declared_exports().into_iter().find(|d| d.name == name)
        } else {
            None
        };
        let Some((kind, line)) = nodes
            .first()
            .map(|&first| {
                let line =
                    nodes.iter().map(|n| graph.symbols[*n].line).min().unwrap_or(graph.symbols[first].line);
                (graph.symbols[first].kind.clone(), line)
            })
            .or_else(|| derived.map(|d| (d.kind.to_owned(), d.line)))
        else {
            let hint = match graph.named(name).as_slice() {
                [] => {
                    "Symbols are `file:name` of a top-level declaration; code.exports lists them.".to_owned()
                }
                found => format!("`{name}` is declared as: {}.", listed(found)),
            };
            return Err(error("unknown_symbol", format!("no symbol `{file}:{name}` in the graph"), &hint));
        };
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
        // Whether it is exported is known for a module file; CommonJS exports cannot be listed, so a
        // CommonJS file says nothing either way.
        let mut exported = None;
        let mut names = BTreeSet::new();
        let mut unparsed = None;
        let mut kind = kind;
        if is_script(file) && !self.source(loaded, ctx, file)?.commonjs {
            let parsed = self.source(loaded, ctx, file)?;
            names = self.export_names(loaded, ctx, file, name)?;
            // A file whose exports are not all known says nothing of them, this one included.
            unparsed = if parsed.parse_error {
                Some("parse_error")
            } else {
                parsed.unparsed.then_some("unparsed_exports")
            };
            exported = unparsed.is_none().then_some(!names.is_empty());
            if let Some(real) = parsed.kind_of(name) {
                kind = real.to_owned();
            }
        }
        let references = Self::uses(loaded, index, file, nodes, &names, true);
        let mut uncertain: Vec<Value> = if exported == Some(false) {
            Vec::new()
        } else {
            self.opaque_importers(loaded, index, file)
                .into_iter()
                .flat_map(|(f, reasons)| reasons.into_iter().map(move |r| json!({ "file": f, "reason": r })))
                .collect()
        };
        if let Some(reason) = unparsed {
            uncertain.push(json!({ "file": file, "reason": reason }));
        }
        // The graph keeps one call, and one instantiation, per calling function.
        let incomplete: &[&str] = if references.iter().any(|r| r.kind == "call" || r.kind == "instantiate") {
            &["repeated_calls"]
        } else {
            &[]
        };
        let mut result = json!({
            "symbol": address(file, name),
            "kind": kind,
            "line": line,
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
            "coverage": coverage.json(),
        });
        if let Some(exported) = exported {
            result["exported"] = exported.into();
        }
        Ok(result)
    }

    /// The statements of the sources that resolve to `file` (as `exports` resolves them) and the edges of the
    /// graph, each statement once.
    fn importers(
        &self,
        loaded: &Loaded,
        index: &Index,
        coverage: &Coverage,
        raw: &str,
    ) -> Result<Value, HostError> {
        let graph = &loaded.graph;
        let file = raw.trim_start_matches("./");
        if !graph.files.contains(file) {
            return Err(unknown_file(graph, raw));
        }
        let mut found: BTreeSet<(String, u32, FileEdgeKind)> = index
            .uses_of(file)
            .map(|(importer, usage)| match usage {
                Use::Import(import) => (importer.clone(), import.line, FileEdgeKind::Import),
                Use::Reexport(clause) => (importer.clone(), clause.line, FileEdgeKind::ReExport),
                Use::Whole(line, true) => (importer.clone(), *line, FileEdgeKind::ReExport),
                Use::Whole(line, false) => (importer.clone(), *line, FileEdgeKind::Import),
                Use::Dynamic(line) => (importer.clone(), *line, FileEdgeKind::DynamicImport),
            })
            .collect();
        // A statement is its file, line and kind: the graph's edge for it and the source's are one.
        let edges = graph.file_in.get(file).into_iter().flatten().filter(|e| e.file != file);
        found.extend(edges.map(|e| (e.file.clone(), e.line, e.kind)));
        let importers: Vec<Value> = found
            .into_iter()
            .map(|(importer, line, kind)| json!({ "file": importer, "line": line, "kind": kind.name() }))
            .collect();
        Ok(json!({ "file": file, "importers": importers, "coverage": coverage.json() }))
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
    fn project_access(&self, _tool: &ToolEntry) -> ProjectAccess {
        ProjectAccess::Read
    }

    fn policy(&self, tool: &ToolEntry, args: &Value) -> Result<(), HostError> {
        let spec =
            spec_of(tool).ok_or_else(|| HostError::new(format!("`{}` is not a code function", tool.id())))?;
        let a = Args::parse(spec, args)?;
        match spec.function {
            "code.exports" => {
                a.opt_bool("unreferenced")?;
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
        let _lease = self.parser.lease();
        let loaded = self.load()?;
        let result = self.answer(spec, &a, &loaded, ctx);
        self.persist(&loaded);
        result
    }
}

impl CodeProvider {
    fn answer(
        &self,
        spec: &Spec,
        a: &Args,
        loaded: &Arc<Loaded>,
        ctx: &CallContext<'_>,
    ) -> Result<Value, HostError> {
        let seen = self.check_fresh(loaded, ctx)?;
        let loaded = &**loaded;
        match spec.function {
            "code.exports" => {
                let index = self.index(loaded, ctx, &seen.aliases)?;
                self.check_probed(loaded, &index, ctx)?;
                self.exports(
                    loaded,
                    &index,
                    ctx,
                    &seen.coverage,
                    a.opt_bool("unreferenced")?,
                    a.opt_string("file")?,
                )
            }
            "code.references" => {
                let index = self.index(loaded, ctx, &seen.aliases)?;
                self.check_probed(loaded, &index, ctx)?;
                self.references(loaded, &index, ctx, &seen.coverage, &a.string("symbol")?)
            }
            _ => {
                let index = self.index(loaded, ctx, &seen.aliases)?;
                self.check_probed(loaded, &index, ctx)?;
                self.importers(loaded, &index, &seen.coverage, &a.string("file")?)
            }
        }
    }
}
