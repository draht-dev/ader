//! `tools.code.*`: questions about the project's code graph as typed host functions
//! (draht-dev/ader#22). The first backend is the `graph.json` that `draht-tools kg build` writes; a
//! language server can later answer the same three functions.
//!
//! The graph is read, never built: ader does not start `draht-tools`. Each call checks the graph's
//! sources and walks the project for additions. Configuration is read on each call. The index of
//! imports can be reused while the values read and the paths probed by the resolver still agree.
//! The sources (see [`script`]) supply what the graph omits. A call either fails with a typed error or says where
//! it is in doubt (`uncertain`, `skipped`, `incomplete`, `coverage`); the sources are read by a parser, and the graph
//! is lossy, so it is not a guarantee that no doubt goes unseen.
//!
//! `unreferenced` is evidence, not proof: no reference to the export was found in the graph and the
//! sources that were analysed. A static analysis of JavaScript and TypeScript cannot say more. It does not
//! follow tsconfig `paths` aliases, symlinked or workspace packages, a `require` or `import()` whose
//! specifier is not a literal, files that are not JavaScript or TypeScript (Vue, Svelte, Astro), escaped
//! identifiers, a package `main` or `exports`, files that Git ignores, or code outside `allow.read`. Other
//! gaps include package or unreadable `extends` (`moduleSuffixes` unknown), a `.d` specifier with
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
//! `hooks.truncate_kb` limits the final, redacted result, which is refused, never cut. What ader reads for itself
//! has limits of its own ([`SOURCE_MAX`], [`GRAPH_MAX`]).

mod graph;
mod script;
mod shared;
#[cfg(test)]
mod tests;
pub mod worker;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::hash::{DefaultHasher, Hasher};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use ader_config::Config;
use ader_engine::{CallContext, HostError};
use ader_hooks::{open_regular, state_dir, TruncateField};
use ignore::WalkBuilder;
use serde_json::{json, Map, Value};
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

use self::graph::{address, FileEdge, FileEdgeKind, Graph, Reference};
use self::script::{
    fold, is_script, resolve_with, DeclaredExport, Import, Probe, Reexport, Resolution, Source as Script,
};
use self::shared::Beside;
use self::worker::{Cache, HoldAt, Pool};
use crate::args::{Args, Spec};
use crate::fs::ignore_files_are_safe;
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
const SEEN_MAX: u64 = 64 << 20;
/// The most configs that the chains of `extends` of a project may reach: more fail the call.
const MAX_CHAIN: usize = 4096;
/// The most configs the value of `moduleSuffixes` is worked out of for one call, and how deep a chain is followed
/// for it: more is a value that is not known.
const MAX_STEPS: usize = 100_000;
const MAX_DEPTH: usize = 256;
/// The JavaScript builder skips a file of more than this many UTF-16 code units.
const KG_MAX_CHARS: u64 = 2_000_000;
/// ader reads the sources and the graph for itself and shows none of their text, so what limits the reads of a
/// script (`budget.max_file_kb`) does not hold here. A character has at most four bytes.
const SOURCE_MAX: u64 = 4 * KG_MAX_CHARS;
/// The graph of 4,400 sources has 80 MB.
const GRAPH_MAX: u64 = 256 << 20;
/// `draht-tools kg build` indexes at most this many files, the first in path order.
const KG_MAX_FILES: usize = 20_000;
/// The inputs that say what a bare module name stands for.
const NAMING_INPUTS: [&str; 3] = ["package.json", "tsconfig.json", "jsconfig.json"];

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
                        "reason": { "enum": ["unreadable_files", "unindexed_files", "unreadable_directories", "shared_id"] },
                        "files": { "type": "number" }
                    },
                    "required": ["reason", "files"]
                }
            }
        },
        "required": ["complete"]
    });
    builder.add_namespace(NamespaceInfo::new(&["code"]).description("Code-graph questions.").instructions(
        "The graph comes from `draht-tools kg build`. Use `file:name`. Check `unreferenced` with \
         `exec` (rg or grep) or `fs.read` before deleting. CodeError has a `hint` and a `code` \
         (`graph_missing`, `graph_stale`, `graph_invalid`, `unknown_file`, `unknown_symbol`, `bad_symbol`, \
         `ambiguous_symbol`, `unsupported`, `source_unreadable`, `parser_failed`, `parser_unavailable`, \
         `config_chain_too_large`).",
    ));
    builder.add_tool(
        ToolEntry::new(&["code"], "exports", Source::Code)
            .description(
                "TS/JS exports. `unreferenced` is evidence only. No reference was found. Verify with `exec` \
                 (rg or grep) or `fs.read` before deleting. The scan can miss path aliases, symlinked/workspace \
                 packages, main/exports, non-literal imports, Vue/Svelte/Astro, package or unreadable `extends`, \
                 suffixed declarations, JSDoc, Git-ignored files and code outside allow.read. Filter with \
                 `unreferenced` true for unreferenced or false for used. Gaps in coverage, imports or exports \
                 can make the status `uncertain`. `skipped` counts CommonJS and other languages.",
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
                "Uses of file:name through barrels. `uncertain` lists possible uses. In `incomplete`, `calls` \
                 means the symbol has no graph node and `repeated_calls` means only one call per caller is kept.",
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
                        "items": { "enum": ["repeated_calls", "calls"] }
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
                "Imports, re-exports and dynamic imports of one file. Coverage counts importers with an \
                 ambiguous target under `shared_id`.",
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
    /// Each candidate is read at most once per call, even when missing.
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
#[derive(Default, PartialEq, Eq)]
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
    /// File edges assigned to their targets after the source scan.
    file_in: BTreeMap<String, Vec<FileEdge>>,
    /// For each possible target, importers that may have meant a different file of its id.
    shared_importers: BTreeMap<String, Arc<BTreeSet<String>>>,
    /// Symbol nodes that need an import path from the caller to confirm a use.
    guarded: HashSet<usize>,
    /// The statements that resolve to one file: `(target, importer, line)`.
    placed: BTreeSet<(String, String, u32)>,
    /// The importers of each file by an edge of the graph that no statement here explains: it says a statement at a
    /// line imports the file, and the only statement at that line names a package that nothing here answers to.
    graph_edges: BTreeMap<String, BTreeSet<String>>,
    /// Every answer to a resolver query, including paths that did not exist.
    probed: BTreeMap<String, Probe>,
    /// Specifiers that name no file the scan can find: `(importer, specifier)`. Each may name a file by its
    /// words (see `unresolved_words`).
    unresolved_paths: Vec<(String, String, u32)>,
    /// For each folded word of those specifiers, the places in `unresolved_paths` of those that spell it, and the
    /// words of each.
    unresolved_words: HashMap<String, Vec<u32>>,
    unresolved_spelled: Vec<HashSet<String>>,
    /// What manifests and configs said about names when this index was built.
    aliases: Aliases,
    beside: Beside,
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

/// Identity of a source seen by this process. A different inode can arrive through a directory
/// rename or a retargeted link without any change to the file's times.
#[derive(PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: SystemTime,
    changed: Option<SystemTime>,
    device: u64,
    inode: u64,
}

struct Baseline {
    walked: BTreeSet<String>,
    files: BTreeMap<String, Stamp>,
}

/// Keep the original mtime in the on-disk format. Only length and hash decide content equality.
#[derive(Clone, Copy)]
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

    fn matches(&self, bytes: &[u8]) -> bool {
        self.len == bytes.len() as u64 && self.hash == hash_of(bytes)
    }
}

/// A checkout, touch or editor save may change the times without changing a source. The seals in
/// `.ader/code-seen.json` let later calls and processes compare its bytes to the first read.
#[derive(Default)]
struct Seen {
    files: BTreeMap<String, Seal>,
    dirty: bool,
}

impl Seen {
    /// An existing seal always wins, even if a different file has the same size and times.
    fn record(&mut self, rel: &str, bytes: &[u8], modified: SystemTime) -> bool {
        match self.files.get(rel) {
            Some(known) => known.matches(bytes),
            None => {
                self.files.insert(rel.to_owned(), Seal::new(bytes.len() as u64, modified, hash_of(bytes)));
                self.dirty = true;
                true
            }
        }
    }
}

/// A parsed graph with its sources and the last reusable index of imports.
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
}

/// What is not covered by the answers of a call: script files it has not seen.
#[derive(Default, Clone)]
struct Coverage {
    /// Scripts and naming inputs that the caller may not read.
    unreadable: usize,
    /// Readable scripts skipped by the builder's length or file limit.
    unindexed: usize,
    unreadable_directories: usize,
    shared_id: usize,
}

impl Coverage {
    fn complete(&self) -> bool {
        self.unreadable == 0 && self.unindexed == 0 && self.unreadable_directories == 0 && self.shared_id == 0
    }

    fn json(&self) -> Value {
        let mut reasons = Vec::new();
        for (reason, files) in [
            ("unreadable_files", self.unreadable),
            ("unindexed_files", self.unindexed),
            ("unreadable_directories", self.unreadable_directories),
            ("shared_id", self.shared_id),
        ] {
            if files > 0 {
                reasons.push(json!({ "reason": reason, "files": files }));
            }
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
    beside: Beside,
}

pub struct CodeProvider {
    sandbox: Sandbox,
    graph_path: String,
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
    // The builder goes by category (`\p{L}`, `\p{N}`). To Rust, vowel signs and the circled and squared
    // letters that NFKC leaves alone are alphabetic too.
    let kept =
        |c: char| c.is_alphanumeric() && !is_combining_mark(c) && !('\u{1F150}'..='\u{1F189}').contains(&c);
    let mut id = String::new();
    for c in text.chars() {
        let c = if kept(c) { c } else { '_' };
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

/// The source and any links that select it. A link can change before we have a seal, leaving
/// the target's own times untouched. Only linked paths need the extra walk.
fn source_changed(mut path: PathBuf, resolved: &Path, meta: &fs::Metadata) -> Option<SystemTime> {
    let mut latest = changed(meta)?;
    // Bound the walk even if the links change while we follow them.
    for _ in 0..40 {
        if path == resolved {
            break;
        }
        let mut link = PathBuf::new();
        let mut parts = path.components();
        let Some(target) = parts.find_map(|part| {
            link.push(part);
            fs::read_link(&link).ok()
        }) else {
            break;
        };
        latest = latest.max(changed(&fs::symlink_metadata(&link).ok()?)?);
        link.pop();
        link.push(target);
        link.extend(parts);
        path = link;
    }
    Some(latest)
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

    /// The bytes and modification time of `rel`, which must be a readable regular file of at most `max` bytes.
    /// `unreadable` makes the error for anything else.
    fn read_bounded(
        &self,
        rel: &str,
        max: u64,
        unreadable: &dyn Fn(String) -> HostError,
    ) -> Result<(Vec<u8>, SystemTime), HostError> {
        let too_big =
            |bytes: u64| unreadable(format!("{bytes} bytes are more than the {max} that ader reads"));
        let path = self.sandbox.check_read(rel)?;
        let file =
            open_regular(OpenOptions::new().read(true), &path).map_err(|e| unreadable(e.to_string()))?;
        let meta = file.metadata().map_err(|e| unreadable(e.to_string()))?;
        let modified = meta.modified().map_err(|e| unreadable(e.to_string()))?;
        if meta.len() > max {
            return Err(too_big(meta.len()));
        }
        let mut bytes = Vec::new();
        file.take(max + 1).read_to_end(&mut bytes).map_err(|e| unreadable(e.to_string()))?;
        if bytes.len() as u64 > max {
            return Err(too_big(bytes.len() as u64));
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
        let (bytes, modified) = self.read_bounded(&self.graph_path, GRAPH_MAX, &invalid)?;
        let mut graph =
            Graph::parse(&bytes, &mut |file| self.sandbox.check_read(file).is_ok()).map_err(invalid)?;
        let seen = self.read_seen((bytes.len() as u64, modified));
        // A collision can erase every mention of a path. A previous read with this graph
        // still identifies the source if a later checkout or ignore rule hides it.
        for file in seen.files.keys() {
            if graph.files.contains(file)
                || graph.hidden.contains(file)
                || !is_script(file)
                || !graph.ids.contains(&kg_id(file))
            {
                continue;
            }
            if self.sandbox.check_read(file).is_ok() {
                graph.files.insert(file.clone());
            } else {
                graph.hidden.insert(file.clone());
            }
        }
        let loaded = Arc::new(Loaded {
            // The stamp of the bytes that were parsed, not of the earlier stat: the file may have changed between.
            stamp: (bytes.len() as u64, modified),
            key,
            graph,
            sources: Mutex::default(),
            index: Mutex::new(None),
            baseline: Mutex::new(None),
            seen: Mutex::new(seen),
        });
        *slot = Some(Arc::clone(&loaded));
        Ok(loaded)
    }

    /// Whether `draht-tools kg build` would index `rel`, which is not in the graph. Its rules, from
    /// `draht-kg.cjs`: in a git checkout (a `.git` in the root) git's own list decides, so hidden
    /// directories and `dist` count, `.gitignore` files apply and `.ignore` files do not; elsewhere a
    /// directory walk skips hidden directories and the names in [`KG_IGNORES`] and honours no ignore file.
    /// Never `node_modules` or `.git`. A force-added file can be invisible to this walk.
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
        // Only persist when the CLI has already created its state directory.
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

    /// Check graph membership and source identities. A newer source or a replacement must
    /// match a previous read of the same graph. Configs are read afresh for the import index.
    fn check_fresh(&self, loaded: &Loaded, ctx: &CallContext<'_>) -> Result<Observed, HostError> {
        let written = loaded.stamp.1;
        let root = self.sandbox.root();
        let mut stale = Vec::new();
        let mut files = BTreeMap::new();
        let mut dirs = BTreeSet::new();
        // Look for configs beside the graph and its sources even in directories the walk skips.
        dirs.insert(self.graph_path.rsplit_once('/').map_or("", |(dir, _)| dir).to_owned());
        for (n, file) in loaded.graph.files.iter().enumerate() {
            alive(ctx, n)?;
            dirs.insert(file.rsplit_once('/').map_or("", |(dir, _)| dir).to_owned());
            match self.stamp(file) {
                Ok(stamp) => drop(files.insert(file.clone(), stamp)),
                Err(why) => stale.push(why),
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
        // Count denied sources once, including those a walk will miss.
        let mut coverage = Coverage {
            unreadable: loaded.graph.hidden.iter().filter(|f| is_script(f)).count(),
            ..Coverage::default()
        };
        let mut aliases = Aliases::default();
        let mut walked: BTreeSet<String> = BTreeSet::new();
        let mut chain = Chain::new(ctx);
        let mut missing: Vec<(String, u64, SystemTime)> = Vec::new();
        let mut indexed_files = 0;
        let mut beside = Beside::default();
        for (n, entry) in builder.build().enumerate() {
            alive(ctx, n)?;
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    if !err.io_error().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
                        coverage.unreadable_directories += 1;
                    }
                    continue;
                }
            };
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
            let Ok(rel) = path.strip_prefix(root) else { continue };
            let rel = rel.to_string_lossy().into_owned();
            // Count paths before applying permissions or merging ids. Git also lists links to files.
            let regular = entry.file_type().is_some_and(|t| t.is_file());
            if !(regular || git && path.is_file()) {
                continue;
            }
            indexed_files += 1;
            if loaded.graph.files.contains(&rel) || loaded.graph.hidden.contains(&rel) {
                continue; // Already checked above.
            }
            if self.sandbox.check_read(&rel).is_err() {
                if loaded.graph.ids.contains(&kg_id(&rel)) {
                    beside.others.insert(rel.clone());
                }
                if is_script(&rel) {
                    coverage.unreadable += 1;
                }
                continue;
            }
            let Ok(metadata) = fs::metadata(path) else { continue };
            walked.insert(rel.clone());
            missing.push((rel, metadata.len(), metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH)));
        }
        // An ignored or linked config still names packages and suffixes.
        for (n, dir) in dirs.iter().enumerate() {
            alive(ctx, n)?;
            for name in NAMING_INPUTS {
                let rel = if dir.is_empty() { name.to_owned() } else { format!("{dir}/{name}") };
                let Some(metadata) = fs::metadata(root.join(&rel)).ok().filter(|m| m.is_file()) else {
                    continue;
                };
                if self.sandbox.check_read(&rel).is_err() {
                    aliases.any = true;
                    aliases.unreadable = true;
                    // What it says about names is not covered by the answers, whichever way its path is told.
                    coverage.unreadable += 1;
                    continue;
                }
                let mut learned = false;
                if metadata.len() <= SOURCE_MAX {
                    if let Ok((bytes, _)) = self.read_bounded(&rel, SOURCE_MAX, &|why| HostError::new(why)) {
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
            }
        }
        let mut baseline = loaded.baseline.lock().unwrap_or_else(PoisonError::into_inner);
        for (n, (rel, len, modified)) in missing.into_iter().enumerate() {
            alive(ctx, n)?;
            let left_out = loaded.graph.ids.contains(&kg_id(&rel));
            let new_to_the_call = baseline.as_ref().is_some_and(|b| !b.walked.contains(&rel));
            let too_much = (!left_out && indexed_files > KG_MAX_FILES) || self.over_kg_limit(&rel, len)?;
            if left_out && !too_much && is_script(&rel) {
                beside.scripts.insert(rel);
            } else if modified > written || new_to_the_call {
                stale.push(format!("`{rel}` was added"));
            } else if !left_out && !too_much {
                stale.push(format!("`{rel}` is not in the graph"));
            } else {
                if is_script(&rel) {
                    coverage.unindexed += 1;
                }
                if left_out {
                    beside.others.insert(rel);
                }
            }
        }
        // A later walk can miss a source whose path occurred only in a previous walk. Check it
        // directly, just as we do for sources named on a node or edge.
        if let Some(before) = baseline.as_ref() {
            beside.scripts.extend(before.files.keys().filter(|f| !loaded.graph.files.contains(*f)).cloned());
        }
        for file in &beside.scripts {
            match self.stamp(file) {
                Ok(stamp) => drop(files.insert(file.clone(), stamp)),
                Err(why) => stale.push(why),
            }
        }
        for (n, (file, now)) in files.iter().enumerate() {
            alive(ctx, n)?;
            let previous = baseline.as_ref().and_then(|b| b.files.get(file));
            let newer = now.modified > written || now.changed.is_none_or(|time| time > written);
            if previous.map_or(newer, |then| now != then) {
                due(ctx)?;
                let seal =
                    loaded.seen.lock().unwrap_or_else(PoisonError::into_inner).files.get(file).copied();
                let same = seal.is_some_and(|seal| {
                    seal.len == now.len
                        && self
                            .read_bounded(file, SOURCE_MAX, &|why| HostError::new(why))
                            .is_ok_and(|(bytes, _)| seal.matches(&bytes))
                });
                if !same {
                    stale.push(format!("`{file}` changed"));
                }
            }
        }
        let skipped = unsafe_dirs.lock().map(|d| d.clone()).unwrap_or_default();
        for dir in skipped {
            if let Err(e) = fs::read_dir(&dir) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    coverage.unreadable_directories += 1;
                }
                continue;
            }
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
            match baseline.as_mut() {
                Some(before) => before.files = files,
                None => *baseline = Some(Baseline { walked, files }),
            }
            return Ok(Observed { coverage, aliases, beside });
        }
        Err(self.stale(&stale))
    }

    /// kg checks JavaScript string length after decoding the file. Only a file between
    /// the two byte bounds needs decoding to decide whether it could have been indexed.
    fn over_kg_limit(&self, file: &str, len: u64) -> Result<bool, HostError> {
        if len <= KG_MAX_CHARS || len > SOURCE_MAX {
            return Ok(len > SOURCE_MAX);
        }
        let (bytes, _) = self.read_bounded(file, SOURCE_MAX, &|why| {
            error(
                "source_unreadable",
                format!("cannot read `{file}`: {why}"),
                "Check the source and rebuild the graph.",
            )
        })?;
        Ok(String::from_utf8_lossy(&bytes).encode_utf16().count() > KG_MAX_CHARS as usize)
    }

    /// What `file` is now, or why the graph is stale about it.
    fn stamp(&self, file: &str) -> Result<Stamp, String> {
        let path = self.sandbox.check_read(file).map_err(|_| "a source is no longer readable".to_owned())?;
        let meta = fs::metadata(&path).ok().filter(fs::Metadata::is_file);
        let meta = meta.ok_or_else(|| format!("`{file}` is gone"))?;
        Ok(Stamp {
            len: meta.len(),
            modified: meta.modified().map_err(|_| format!("`{file}` cannot be checked"))?,
            changed: source_changed(self.sandbox.root().join(file), &path, &meta),
            device: meta.dev(),
            inode: meta.ino(),
        })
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

    /// Show only paths the caller may read.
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

    /// Visit relative `extends` breadth first, once per candidate, before evaluating overrides.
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
                    let Ok((bytes, _)) =
                        self.read_bounded(&candidate, SOURCE_MAX, &|why| HostError::new(why))
                    else {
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
        let (bytes, modified) = self.read_bounded(file, SOURCE_MAX, &unreadable)?;
        if !loaded.seen.lock().unwrap_or_else(PoisonError::into_inner).record(file, &bytes, modified) {
            return Err(self.stale(&[format!("`{file}` is not the file an earlier visit read")]));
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

    fn probe(&self, path: &str) -> Probe {
        match fs::metadata(self.sandbox.root().join(path)) {
            Ok(m) if m.is_file() => Probe::File,
            Ok(m) if m.is_dir() => Probe::Dir,
            _ => Probe::Missing,
        }
    }

    /// The resolver only sees the kind of entry at each candidate path. Recheck misses too,
    /// since a new manifest or candidate can change an otherwise identical resolution.
    fn probes_match(&self, index: &Index, ctx: &CallContext<'_>) -> Result<bool, HostError> {
        for (n, (path, found)) in index.probed.iter().enumerate() {
            alive(ctx, n)?;
            if self.probe(path) != *found {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn index(
        &self,
        loaded: &Loaded,
        ctx: &CallContext<'_>,
        aliases: Aliases,
        beside: Beside,
    ) -> Result<Arc<Index>, HostError> {
        let cached = loaded.index.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(index) = cached {
            if index.aliases == aliases && index.beside == beside && self.probes_match(&index, ctx)? {
                return Ok(index);
            }
        }
        let root_path = self.sandbox.root().to_string_lossy().into_owned();
        let mut probes = BTreeMap::new();
        let mut probe = |path: &str| *probes.entry(path.to_owned()).or_insert_with(|| self.probe(path));
        let mut dirs: HashMap<String, DirNames> = HashMap::new();
        let scripts = || loaded.graph.files.iter().chain(&beside.scripts).filter(|f| is_script(f));
        for file in scripts() {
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
        for file in scripts() {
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
        index.aliases = aliases;
        index.beside = beside;
        index.assign_edges(&loaded.graph, ctx)?;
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
                        && import_names(target, &index.aliases.suffixes)
                            .iter()
                            .any(|words| words.iter().all(|w| index.unresolved_spelled[n].contains(w)))
                })
        };
        let mut edges: Vec<(String, String)> = Vec::new();
        for (target, from) in &index.file_in {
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
    fn opaque_importers(index: &Index, file: &str) -> BTreeMap<String, BTreeSet<&'static str>> {
        let mut found: BTreeMap<String, BTreeSet<&'static str>> = BTreeMap::new();
        let mut targets = index.barrels(file);
        targets.insert(file.to_owned());
        for target in &targets {
            let edges = index.file_in.get(target).into_iter().flatten().filter(|e| e.file != *target);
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
            for words in import_names(target, &index.aliases.suffixes) {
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
            if let Some(importers) = index.shared_importers.get(target) {
                for importer in importers.iter() {
                    found.entry(importer.clone()).or_default().insert("graph_edge");
                }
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
        reach: &mut Option<Reach>,
    ) -> Vec<Reference> {
        let flowed = Self::flow(index, file, names);
        let parsed: BTreeSet<&str> =
            flowed.iter().filter(|r| r.kind == "import").map(|r| r.file.as_str()).collect();
        let mut found: Vec<Reference> = nodes
            .iter()
            .flat_map(|n| loaded.graph.incoming[*n].iter().map(move |r| (*n, r)))
            .filter(|(n, r)| {
                if r.kind == "import" && parsed.contains(r.file.as_str()) {
                    return false;
                }
                if r.file == file {
                    return own_file;
                }
                !index.guarded.contains(n)
                    || reach.get_or_insert_with(|| Self::reach(index, file)).importers.contains(&r.file)
            })
            .map(|(_, r)| r.clone())
            .collect();
        found.extend(flowed);
        found.sort();
        found.dedup();
        found
    }

    /// Who may reach `file`: the files that import it or a barrel of it, by the graph or by the sources, and
    /// the words that name it or a barrel in a module specifier.
    fn reach(index: &Index, file: &str) -> Reach {
        let mut files = BTreeSet::from([file.to_owned()]);
        let mut work = vec![file.to_owned()];
        while let Some(current) = work.pop() {
            let by_graph = index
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
            let by_graph = index.file_in.get(target).into_iter().flatten().map(|e| e.file.clone());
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
            let edges = index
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
        let selected = Self::select_files(graph, index, file.as_deref())?;
        let single = file.as_deref().is_some_and(|f| f != "." && f != "./") && selected.len() == 1;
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
                let status = if !broken
                    && !Self::uses(loaded, index, file, &nodes, &names, false, &mut reach).is_empty()
                {
                    "used"
                } else {
                    let opaque = opaque.get_or_insert_with(|| Self::opaque_importers(index, file));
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
                        let reach = reach.get_or_insert_with(|| Self::reach(index, file));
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
    fn select_files(graph: &Graph, index: &Index, file: Option<&str>) -> Result<Vec<String>, HostError> {
        let all = || graph.files.union(&index.beside.scripts);
        let Some(raw) = file.filter(|f| !matches!(*f, "." | "./")) else {
            return Ok(all().cloned().collect());
        };
        let wanted = raw.trim_start_matches("./").trim_end_matches('/');
        if index.contains(graph, wanted) {
            return Ok(vec![wanted.to_owned()]);
        }
        let prefix = format!("{wanted}/");
        let under: Vec<String> = all().filter(|f| f.starts_with(&prefix)).cloned().collect();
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
        let derived = if nodes.is_empty() && index.contains(graph, file) && is_script(file) {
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
        let references = Self::uses(loaded, index, file, nodes, &names, true, &mut None);
        let mut uncertain: Vec<Value> = if exported == Some(false) {
            Vec::new()
        } else {
            Self::opaque_importers(index, file)
                .into_iter()
                .flat_map(|(f, reasons)| reasons.into_iter().map(move |r| json!({ "file": f, "reason": r })))
                .collect()
        };
        if let Some(reason) = unparsed {
            uncertain.push(json!({ "file": file, "reason": reason }));
        }
        // The graph keeps one call, and one instantiation, per calling function.
        let incomplete: &[&str] = if nodes.is_empty() {
            &["calls"]
        } else if references.iter().any(|r| r.kind == "call" || r.kind == "instantiate") {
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
        if !index.contains(graph, file) {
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
        let edges = index.file_in.get(file).into_iter().flatten().filter(|e| e.file != file);
        found.extend(edges.map(|e| (e.file.clone(), e.line, e.kind)));
        let importers: Vec<Value> = found
            .into_iter()
            .map(|(importer, line, kind)| json!({ "file": importer, "line": line, "kind": kind.name() }))
            .collect();
        let mut coverage = coverage.clone();
        if let Some(uncertain) = index.shared_importers.get(file) {
            coverage.shared_id = uncertain.len();
        }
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

    fn budget(&self, _tool: &ToolEntry, _args: &Value) -> Result<(), HostError> {
        Ok(())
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
        let Observed { coverage, aliases, beside } = self.check_fresh(loaded, ctx)?;
        let index = self.index(loaded, ctx, aliases, beside)?;
        match spec.function {
            "code.exports" => self.exports(
                loaded,
                &index,
                ctx,
                &coverage,
                a.opt_bool("unreferenced")?,
                a.opt_string("file")?,
            ),
            "code.references" => self.references(loaded, &index, ctx, &coverage, &a.string("symbol")?),
            _ => self.importers(loaded, &index, &coverage, &a.string("file")?),
        }
    }
}
