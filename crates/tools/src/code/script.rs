//! What the code graph does not say about TypeScript and JavaScript, read off the source: whether a
//! declaration is exported, which names a barrel re-exports, which files import another and how, and
//! which module a specifier names.
//!
//! The text is read by `oxc_parser`, and the file is judged by what the syntax tree says: nothing is
//! guessed from the look of a line. What the tree shows but cannot be put down as a name (a computed key
//! in an exported pattern, an export clause that names nothing the file declares) sets `unparsed`, and a
//! file that does not parse at all sets `parse_error`; the callers call neither unreferenced. The tree is
//! walked by recursion, which the shape of a hostile file could make as deep as its length; the
//! walk is capped, and the parser itself runs in a process of its own (see `worker`), so a file that nests
//! deeper than any stack is a parse error rather than an abort.
//!
//! The name guard of `mod.rs` does not trust the tree: it reads the raw words of the text, which this
//! module keeps independently of the parse.

use std::collections::{BTreeSet, HashMap, HashSet};

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    BindingPattern, CallExpression, Declaration, ExportDefaultDeclarationKind, Expression,
    ImportDeclarationSpecifier, ImportExpression, JSXElement, ModuleDeclaration, ModuleExportName, Statement,
    TSExternalModuleReference, TSType, TSTypeName, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_parser::config::TokensParserConfig;
use oxc_parser::{Kind, ParseOptions, Parser};
use oxc_semantic::SemanticBuilder;
use oxc_span::{GetSpan, SourceType};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

const EXTENSIONS: [&str; 8] = ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];
/// Words longer than this are not kept as mentions.
const MAX_WORD: usize = 128;
/// Brackets that may be open at once. Nothing written by hand nests this deep.
const MAX_BRACKETS: usize = 512;
/// How deep the walk of the tree may go (by expressions, statements, types and elements).
const MAX_WALK: u32 = 2500;

fn extension(path: &str) -> Option<String> {
    path.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase())
}

/// kg compares the lower-cased extension, so `A.TS` is a script too.
pub fn is_script(path: &str) -> bool {
    extension(path).is_some_and(|ext| EXTENSIONS.contains(&ext.as_str()))
}

/// `export { a as b } from "spec"` and `export * from "spec"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reexport {
    /// Line of the `export` keyword.
    pub line: u32,
    pub spec: String,
    /// `export * from`: every named export of the module, but not its default.
    pub star: bool,
    /// `(name in the source module, name exported)`, for `{ a, b as c }`.
    pub names: Vec<(String, String)>,
}

/// `import def, { a as b } from "spec"`, `import * as ns from "spec"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Import {
    pub line: u32,
    pub spec: String,
    /// `import def from` or `import def, {...} from`.
    pub has_default: bool,
    /// The local name of the default import.
    pub default_local: Option<String>,
    /// `(name in the module, local name)`; `default as x` is the default import.
    pub names: Vec<(String, String)>,
}

impl Import {
    /// Whether this statement binds the module's default export.
    pub fn imports_default(&self) -> bool {
        self.has_default || self.names.iter().any(|(imported, _)| imported == "default")
    }
}

/// A top-level declaration: `function f`, `const a, b`, `default class C`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Declared {
    name: String,
    default: bool,
    line: u32,
    /// `const`, `let`, `var`, `function`, `class`, `interface`, `type`, `enum`, `namespace`, `alias` (an
    /// `import a = b.c`) or `expression` (what `export default` holds when it is none of the others).
    kind: &'static str,
}

/// A [`Declared`] as it crosses a pipe: the kind is text there and comes back as the one word of the list it is.
#[derive(Serialize, Deserialize)]
struct DeclaredWire {
    name: String,
    default: bool,
    line: u32,
    kind: String,
}

const KINDS: [&str; 11] = [
    "const",
    "let",
    "var",
    "function",
    "class",
    "interface",
    "type",
    "enum",
    "namespace",
    "alias",
    "expression",
];

impl Serialize for Declared {
    fn serialize<S: Serializer>(&self, out: S) -> Result<S::Ok, S::Error> {
        DeclaredWire::from(self.clone()).serialize(out)
    }
}

impl<'de> Deserialize<'de> for Declared {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        Self::try_from(DeclaredWire::deserialize(from)?).map_err(serde::de::Error::custom)
    }
}

impl From<Declared> for DeclaredWire {
    fn from(d: Declared) -> Self {
        Self { name: d.name, default: d.default, line: d.line, kind: d.kind.to_owned() }
    }
}

impl TryFrom<DeclaredWire> for Declared {
    type Error = String;

    fn try_from(w: DeclaredWire) -> Result<Self, String> {
        let kind = KINDS.iter().find(|k| **k == w.kind).ok_or_else(|| format!("unknown kind {}", w.kind))?;
        Ok(Self { name: w.name, default: w.default, line: w.line, kind })
    }
}

/// A name an `export` declaration binds, as written in the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredExport {
    pub name: String,
    pub line: u32,
    pub kind: &'static str,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Source {
    declared: Vec<Declared>,
    /// Top-level declarations that are not exported by their own statement: what an export clause may name.
    locals: Vec<Declared>,
    /// Indexes of `declared`, `locals` and `local_exports` by name, so that a file of tens of thousands of
    /// declarators is not searched linearly for each of them.
    #[serde(skip)]
    declared_by: HashMap<String, Vec<usize>>,
    #[serde(skip)]
    local_by: HashMap<String, usize>,
    #[serde(skip)]
    clause_by: HashMap<String, Vec<usize>>,
    /// `export * as ns from "spec"`: the `(spec, line)` of the entries of `whole_module` that re-export.
    pub star_as: Vec<(String, u32)>,
    /// `export { local as name }` and `export default local`: `(local, exported)`.
    local_exports: Vec<(String, String)>,
    /// `export * as ns from`: the names it exports.
    namespaces: Vec<String>,
    pub reexports: Vec<Reexport>,
    pub imports: Vec<Import>,
    /// Specifiers used as a whole module, with the line: `import * as ns from "spec"`,
    /// `import def, * as ns`, `export * as ns from`, `require("spec")`, `import a = require("spec")`.
    pub whole_module: Vec<(String, u32)>,
    /// The local names of `import * as ns from`, which an export clause may name.
    namespace_locals: Vec<String>,
    /// `import("spec")` with a string, anywhere in the file.
    pub dynamic: Vec<(String, u32)>,
    /// `module.exports`, `exports.x` or `export =`, or any use of `module` or `exports` that no declaration
    /// of the file binds (an alias, a computed member, an argument of `Object.assign`): exports the scan
    /// cannot enumerate.
    pub commonjs: bool,
    /// The exports of the file could not all be named (a computed key in an exported pattern, an export clause
    /// that names nothing the file declares): none of them may be called unreferenced.
    pub unparsed: bool,
    /// The text is not a program the parser accepts, or is too deeply nested to be read safely: nothing
    /// is known of what the file exports or imports, and nothing of it is called unreferenced.
    pub parse_error: bool,
    /// The parser died on this file (see `worker`), which is a parse error with a cause.
    pub crashed: bool,
    /// Of a file that could not be read only: every string of its text that reads like a module specifier,
    /// found without the parser (see [`scan_specifiers`]). Filled by [`Source::complete`].
    #[serde(skip)]
    pub specifiers: Vec<Box<str>>,
    /// The scan could not see all the file may name: it kept as many specifiers as it takes, or met a string
    /// longer than a specifier may be. The file may import anything.
    #[serde(skip)]
    pub specifiers_incomplete: bool,
    /// The result of a worker that answered wrongly, which says nothing of the file: it is used by the call that
    /// got it and by no other.
    #[serde(skip)]
    pub transient: bool,
    /// A string made of dots and slashes only (`"."`, `"../.."`): a module named by no word, which is the
    /// `index` of a directory.
    dotted: bool,
    /// Every word of the text, comments, strings and JSX text included, and the contents of strings
    /// that are not words, with the line of its first use. Independent of the parse on purpose: the name
    /// guard must not lose a mention to a reader that is wrong.
    words: HashMap<Box<str>, u32>,
    /// How often an identifier or string token reads so.
    tokens: HashMap<Box<str>, u32>,
    /// Tokens that belong to an export clause (`export { a as b }`, `export default a`), not to a declaration.
    clause: HashMap<String, u32>,
}

/// Whether more brackets are open at once than anything written by hand has. The count is of raw bytes, strings
/// and comments included, and says nothing for the files it passes: the parser runs in a process of its own
/// (see `worker`), and this only spares it the files that are plainly absurd.
fn too_nested(text: &str) -> bool {
    let mut open = 0usize;
    for b in text.bytes() {
        match b {
            b'(' | b'[' | b'{' => {
                open += 1;
                if open > MAX_BRACKETS {
                    return true;
                }
            }
            b')' | b']' | b'}' => open = open.saturating_sub(1),
            _ => {}
        }
    }
    false
}

/// Offsets of the starts of the lines, to give an offset its line.
struct Lines(Vec<u32>);

impl Lines {
    fn new(text: &str) -> Self {
        let mut starts = vec![0];
        starts.extend(text.bytes().enumerate().filter(|(_, b)| *b == b'\n').map(|(i, _)| i as u32 + 1));
        Self(starts)
    }

    /// The 1-based line of the byte at `offset`.
    fn of(&self, offset: u32) -> u32 {
        self.0.partition_point(|start| *start <= offset) as u32
    }
}

/// How the parser reads the file of `path`: by its extension, as a module or a script, whichever its text is.
fn source_type(path: &str) -> SourceType {
    let ext = extension(path).unwrap_or_default();
    let found = SourceType::from_extension(&ext).unwrap_or_else(|_| SourceType::ts());
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    found.with_typescript_definition(name.contains(".d."))
}

/// What a walk of the tree collects that the top-level statements do not hold: the modules a call or an
/// `import()` names anywhere in the file, and how deep the tree goes.
struct Scan<'l> {
    lines: &'l Lines,
    depth: u32,
    deep: bool,
    required: Vec<(String, u32)>,
    dynamic: Vec<(String, u32)>,
}

impl Scan<'_> {
    /// Enters one level; `false` when the tree is too deep to go on (the walk then goes no further).
    fn enter(&mut self) -> bool {
        if self.depth >= MAX_WALK {
            self.deep = true;
            return false;
        }
        self.depth += 1;
        true
    }
}

impl<'a> Visit<'a> for Scan<'_> {
    fn visit_expression(&mut self, it: &Expression<'a>) {
        if self.enter() {
            walk::walk_expression(self, it);
            self.depth -= 1;
        }
    }

    fn visit_statement(&mut self, it: &Statement<'a>) {
        if self.enter() {
            walk::walk_statement(self, it);
            self.depth -= 1;
        }
    }

    fn visit_ts_type(&mut self, it: &TSType<'a>) {
        if self.enter() {
            walk::walk_ts_type(self, it);
            self.depth -= 1;
        }
    }

    fn visit_ts_type_name(&mut self, it: &TSTypeName<'a>) {
        if self.enter() {
            walk::walk_ts_type_name(self, it);
            self.depth -= 1;
        }
    }

    fn visit_binding_pattern(&mut self, it: &BindingPattern<'a>) {
        if self.enter() {
            walk::walk_binding_pattern(self, it);
            self.depth -= 1;
        }
    }

    fn visit_jsx_element(&mut self, it: &JSXElement<'a>) {
        if self.enter() {
            walk::walk_jsx_element(self, it);
            self.depth -= 1;
        }
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if let (Expression::Identifier(callee), Some(first)) = (&it.callee, it.arguments.first()) {
            if callee.name == "require" {
                if let Some(Expression::StringLiteral(spec)) = first.as_expression() {
                    self.required.push((spec.value.display().to_string(), self.lines.of(callee.span.start)));
                }
            }
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
        if let Expression::StringLiteral(spec) = &it.source {
            self.dynamic.push((spec.value.display().to_string(), self.lines.of(it.span.start)));
        }
        walk::walk_import_expression(self, it);
    }

    fn visit_ts_external_module_reference(&mut self, it: &TSExternalModuleReference<'a>) {
        self.required.push((it.expression.value.display().to_string(), self.lines.of(it.span.start)));
    }
}

/// The names a pattern binds, with their lines; `false` when a key of it is computed (`{ [k]: v }`), which
/// leaves the bound names known but not what the pattern takes them from.
fn bound(pattern: &BindingPattern<'_>, names: &mut Vec<(String, u32)>, lines: &Lines) -> bool {
    match pattern {
        BindingPattern::BindingIdentifier(id) => {
            names.push((id.name.to_string(), lines.of(id.span.start)));
            true
        }
        BindingPattern::ObjectPattern(object) => {
            let mut understood = true;
            for property in &object.properties {
                understood &= !property.key.is_expression();
                understood &= bound(&property.value, names, lines);
            }
            if let Some(rest) = &object.rest {
                understood &= bound(&rest.argument, names, lines);
            }
            understood
        }
        BindingPattern::ArrayPattern(array) => {
            let mut understood = true;
            for element in &array.elements {
                if let Some(pattern) = element.as_binding_pattern() {
                    understood &= bound(pattern, names, lines);
                }
            }
            if let Some(rest) = &array.rest {
                understood &= bound(&rest.argument, names, lines);
            }
            understood
        }
        BindingPattern::AssignmentPattern(assigned) => bound(&assigned.left, names, lines),
    }
}

/// The name a module export name spells: `a`, or the text of `"a"`.
fn export_name(name: &ModuleExportName<'_>) -> String {
    match name {
        ModuleExportName::IdentifierName(n) => n.name.to_string(),
        ModuleExportName::IdentifierReference(n) => n.name.to_string(),
        ModuleExportName::StringLiteral(n) => n.value.display().to_string(),
    }
}

impl Source {
    /// Reads `text`, the contents of the file `path`, in this process and on this stack: for the worker
    /// process and for tests. Anything else reads through `worker::Pool`, which survives a file that
    /// overflows the stack.
    pub fn parse(path: &str, text: &str) -> Self {
        let mut out = Self::analyse(path, text);
        out.complete(text);
        out
    }

    /// What the parser makes of `text`, without the raw words of the whole text (see [`Source::complete`]).
    pub(super) fn analyse(path: &str, text: &str) -> Self {
        let mut out = Self::default();
        if too_nested(text) || !out.read(path, text) {
            out = Self { parse_error: true, ..Self::default() };
        }
        out
    }

    /// The result for a file that cannot be read.
    pub(super) fn unreadable() -> Self {
        Self { parse_error: true, ..Self::default() }
    }

    /// The result for a file whose parser died: nothing is known of it.
    pub(super) fn crashed(text: &str) -> Self {
        let mut out = Self { parse_error: true, crashed: true, ..Self::default() };
        out.complete(text);
        out
    }

    /// Adds the words of the whole text, which are found without the parser, to the string contents that the
    /// parser kept.
    pub(super) fn complete(&mut self, text: &str) {
        let mut words = scan_words(text);
        for (word, line) in std::mem::take(&mut self.words) {
            words.entry(word).or_insert(line);
        }
        self.words = words;
        if self.parse_error {
            (self.specifiers, self.specifiers_incomplete) = scan_specifiers(text);
        }
    }

    /// Drops what the callers never ask of a result that crosses a pipe: the counts of names no export is
    /// spelled by.
    pub(super) fn keep_only_what_is_asked(&mut self) {
        let mut wanted: HashSet<&str> = HashSet::from(["default"]);
        wanted.extend(self.declared.iter().map(|d| d.name.as_str()));
        wanted.extend(self.local_exports.iter().flat_map(|(l, e)| [l.as_str(), e.as_str()]));
        wanted.extend(self.namespaces.iter().map(String::as_str));
        let wanted: HashSet<String> = wanted.into_iter().map(str::to_owned).collect();
        self.tokens.retain(|name, _| wanted.contains(&**name));
    }

    /// Rebuilds what is not sent: the indexes by name.
    pub(super) fn reindex(&mut self) {
        self.declared_by.clear();
        self.local_by.clear();
        self.clause_by.clear();
        for (i, declared) in self.declared.iter().enumerate() {
            self.declared_by.entry(declared.name.clone()).or_default().push(i);
        }
        for (i, local) in self.locals.iter().enumerate() {
            self.local_by.entry(local.name.clone()).or_insert(i);
        }
        for (i, (local, _)) in self.local_exports.iter().enumerate() {
            self.clause_by.entry(local.clone()).or_default().push(i);
        }
    }

    /// Fills this from the tree of `text`; `false` when there is none.
    fn read(&mut self, path: &str, text: &str) -> bool {
        let allocator = Allocator::default();
        let options = ParseOptions { allow_return_outside_function: true, ..ParseOptions::default() };
        let parsed = Parser::new(&allocator, text, source_type(path))
            .with_options(options)
            .with_config(TokensParserConfig)
            .parse();
        if parsed.fatal_error || parsed.diagnostics.has_errors() {
            return false;
        }
        let lines = Lines::new(text);
        let mut scan =
            Scan { lines: &lines, depth: 0, deep: false, required: Vec::new(), dynamic: Vec::new() };
        scan.visit_program(&parsed.program);
        if scan.deep {
            return false;
        }
        self.whole_module.extend(scan.required);
        self.dynamic = scan.dynamic;
        for statement in &parsed.program.body {
            self.statement(statement, &lines);
        }
        for token in &parsed.tokens {
            let (start, end) = (token.start() as usize, token.end() as usize);
            let kind = token.kind();
            if kind == Kind::Str && end >= start + 2 {
                let content = &text[start + 1..end - 1];
                if content.len() <= MAX_WORD {
                    *self.tokens.entry(content.into()).or_default() += 1;
                    self.words.entry(content.into()).or_insert_with(|| lines.of(start as u32));
                    if content.contains('.') && content.chars().all(|c| c == '.' || c == '/') {
                        self.dotted = true;
                    }
                }
            } else if kind.is_identifier_name() && end - start <= MAX_WORD {
                *self.tokens.entry(text[start..end].into()).or_default() += 1;
            }
        }
        self.finish();
        // A name before `as` in an import or re-export clause belongs to another module: it binds nothing here.
        let mut foreign: Vec<&str> = Vec::new();
        for import in &self.imports {
            foreign.extend(
                import.names.iter().filter(|(imported, local)| imported != local).map(|(i, _)| i.as_str()),
            );
        }
        for reexport in &self.reexports {
            for (imported, exported) in &reexport.names {
                foreign.push(imported);
                if exported != imported {
                    foreign.push(exported);
                }
            }
        }
        for name in foreign {
            if let Some(count) = self.tokens.get_mut(name) {
                *count = count.saturating_sub(1);
            }
        }
        if !self.commonjs && (text.contains("module") || text.contains("exports")) {
            let semantic = SemanticBuilder::new().build(&parsed.program).semantic;
            // A name no declaration of the file binds is the CommonJS object (or an alias of it), whatever the
            // file also says in ESM syntax.
            self.commonjs = semantic
                .scoping()
                .root_unresolved_references()
                .keys()
                .any(|name| matches!(name.as_str(), "module" | "exports"));
        }
        true
    }

    fn statement(&mut self, statement: &Statement<'_>, lines: &Lines) {
        if let Some(declaration) = statement.as_declaration() {
            self.declaration(declaration, false, lines);
        } else if let Some(module) = statement.as_module_declaration() {
            self.module_declaration(module, lines);
        }
    }

    fn module_declaration(&mut self, module: &ModuleDeclaration<'_>, lines: &Lines) {
        match module {
            ModuleDeclaration::ImportDeclaration(import) => {
                let line = lines.of(import.span.start);
                let spec = import.source.value.display().to_string();
                let mut found =
                    Import { line, spec, has_default: false, default_local: None, names: Vec::new() };
                for specifier in import.specifiers.iter().flatten() {
                    match specifier {
                        ImportDeclarationSpecifier::ImportSpecifier(s) => {
                            found.names.push((export_name(&s.imported), s.local.name.to_string()));
                        }
                        ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                            found.has_default = true;
                            found.default_local = Some(s.local.name.to_string());
                        }
                        ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                            self.namespace_locals.push(s.local.name.to_string());
                            self.whole_module.push((found.spec.clone(), line));
                        }
                    }
                }
                self.imports.push(found);
            }
            ModuleDeclaration::ExportAllDeclaration(all) => {
                let line = lines.of(all.span.start);
                let spec = all.source.value.display().to_string();
                match &all.exported {
                    Some(name) => {
                        self.whole_module.push((spec.clone(), line));
                        self.star_as.push((spec, line));
                        self.namespaces.push(export_name(name));
                    }
                    None => self.reexports.push(Reexport { line, spec, star: true, names: Vec::new() }),
                }
            }
            ModuleDeclaration::ExportFromDeclaration(from) => {
                let names = from
                    .specifiers
                    .iter()
                    .map(|s| (export_name(&s.local), export_name(&s.exported)))
                    .collect();
                self.reexports.push(Reexport {
                    line: lines.of(from.span.start),
                    spec: from.source.value.display().to_string(),
                    star: false,
                    names,
                });
            }
            ModuleDeclaration::ExportNamedDeclaration(clause) => {
                for specifier in &clause.specifiers {
                    let (local, exported) = (export_name(&specifier.local), export_name(&specifier.exported));
                    *self.clause.entry(local.clone()).or_default() += 1;
                    if exported != local {
                        *self.clause.entry(exported.clone()).or_default() += 1;
                    }
                    self.local_exports.push((local, exported));
                }
            }
            ModuleDeclaration::ExportDeclaration(export) => {
                self.declaration(&export.declaration, true, lines)
            }
            ModuleDeclaration::ExportDefaultDeclaration(export) => {
                self.default_export(&export.declaration, lines)
            }
            ModuleDeclaration::TSExportAssignment(_) => self.commonjs = true,
            ModuleDeclaration::TSNamespaceExportDeclaration(_) => {}
        }
    }

    /// What `export default` holds: a declaration keeps its name, a bare name exports that declaration, and
    /// anything else is an expression, which is the export `default` and nothing else.
    fn default_export(&mut self, declaration: &ExportDefaultDeclarationKind<'_>, lines: &Lines) {
        let line = lines.of(declaration.span().start);
        match declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                let named = f.id.as_ref().map(|id| (id.name.as_str(), lines.of(id.span.start)));
                let (name, at) = named.unwrap_or(("default", line));
                self.declare(name, at, "function", true, true);
            }
            ExportDefaultDeclarationKind::ClassDeclaration(c) => {
                let named = c.id.as_ref().map(|id| (id.name.as_str(), lines.of(id.span.start)));
                let (name, at) = named.unwrap_or(("default", line));
                self.declare(name, at, "class", true, true);
            }
            ExportDefaultDeclarationKind::TSInterfaceDeclaration(i) => {
                self.declare(i.id.name.as_str(), lines.of(i.id.span.start), "interface", true, true);
            }
            other => match other.as_expression() {
                Some(Expression::Identifier(id)) => {
                    *self.clause.entry(id.name.to_string()).or_default() += 1;
                    self.local_exports.push((id.name.to_string(), "default".into()));
                }
                Some(Expression::FunctionExpression(_) | Expression::ArrowFunctionExpression(_)) => {
                    self.declare("default", line, "function", true, true);
                }
                Some(Expression::ClassExpression(_)) => self.declare("default", line, "class", true, true),
                _ => self.declare("default", line, "expression", true, true),
            },
        }
    }

    /// A top-level declaration, exported by its own statement or not.
    fn declaration(&mut self, declaration: &Declaration<'_>, exported: bool, lines: &Lines) {
        let put = |this: &mut Self, name: &str, offset: u32, kind: &'static str| {
            this.declare(name, lines.of(offset), kind, false, exported);
        };
        match declaration {
            Declaration::VariableDeclaration(variables) => {
                let kind = match variables.kind {
                    VariableDeclarationKind::Var => "var",
                    VariableDeclarationKind::Let => "let",
                    _ => "const",
                };
                for declarator in &variables.declarations {
                    let mut names = Vec::new();
                    let understood = bound(&declarator.id, &mut names, lines);
                    for (name, line) in names {
                        self.declare(&name, line, kind, false, exported);
                    }
                    // A pattern with a computed key binds names that are known, but not what they are taken from.
                    if !understood && exported {
                        self.unparsed = true;
                    }
                }
            }
            Declaration::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    put(self, id.name.as_str(), id.span.start, "function");
                }
            }
            Declaration::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    put(self, id.name.as_str(), id.span.start, "class");
                }
            }
            Declaration::TSTypeAliasDeclaration(t) => put(self, t.id.name.as_str(), t.id.span.start, "type"),
            Declaration::TSInterfaceDeclaration(i) => {
                put(self, i.id.name.as_str(), i.id.span.start, "interface")
            }
            Declaration::TSEnumDeclaration(e) => put(self, e.id.name.as_str(), e.id.span.start, "enum"),
            Declaration::TSNamespaceDeclaration(n) => {
                put(self, n.id.name.as_str(), n.id.span.start, "namespace")
            }
            Declaration::TSImportEqualsDeclaration(i) => {
                put(self, i.id.name.as_str(), i.id.span.start, "alias")
            }
            // `declare module "x"` and `declare global` name nothing of this module.
            Declaration::TSExternalModuleDeclaration(_) | Declaration::TSGlobalDeclaration(_) => {}
        }
    }

    fn declare(&mut self, name: &str, line: u32, kind: &'static str, default: bool, exported: bool) {
        let declared = Declared { name: name.to_owned(), default, line, kind };
        if exported {
            self.declared.push(declared);
        } else {
            self.locals.push(declared);
        }
    }

    /// Fills the indexes, and discloses what the clauses name that nothing here declares.
    fn finish(&mut self) {
        self.reindex();
        let imported: HashSet<&str> = self
            .imports
            .iter()
            .flat_map(|i| {
                i.default_local.iter().map(String::as_str).chain(i.names.iter().map(|(_, l)| l.as_str()))
            })
            .chain(self.namespace_locals.iter().map(String::as_str))
            .collect();
        // A name that is not declared in the file and not imported may be anything: the exports are not known.
        if self.local_exports.iter().any(|(local, _)| {
            !self.declared_by.contains_key(local)
                && !self.local_by.contains_key(local)
                && !imported.contains(local.as_str())
        }) {
            self.unparsed = true;
        }
    }

    /// The names `export` declarations bind, in source order, one entry each: for the declarations the graph
    /// may lack (kg keeps one declaration per line, and the first binding of `export const a = 1, b = 2`).
    /// Also the declarations that an export clause names (`const a = 1, b = 2; export { a, b }`).
    pub fn declared_exports(&self) -> Vec<DeclaredExport> {
        let mut found: Vec<DeclaredExport> = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        let clauses = self
            .local_exports
            .iter()
            .filter_map(|(local, _)| self.local_by.get(local).map(|i| &self.locals[*i]));
        for declared in self.declared.iter().chain(clauses) {
            if seen.insert(declared.name.as_str()) {
                found.push(DeclaredExport {
                    name: declared.name.clone(),
                    line: declared.line,
                    kind: declared.kind,
                });
            }
        }
        found
    }

    /// What kind of declaration `name` is, from the keyword that declares it.
    pub fn kind_of(&self, name: &str) -> Option<&'static str> {
        let exported = self.declared_by.get(name).and_then(|v| v.first()).map(|i| self.declared[*i].kind);
        exported.or_else(|| self.local_by.get(name).map(|i| self.locals[*i].kind))
    }

    /// The names the top-level declaration `name` is exported under: its own name, `default`, and aliases
    /// of `export { name as alias }`. Empty when it is not exported.
    pub fn exported_as(&self, name: &str) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        for &i in self.declared_by.get(name).into_iter().flatten() {
            found.insert(if self.declared[i].default { "default".to_owned() } else { name.to_owned() });
        }
        found
            .extend(self.clause_by.get(name).into_iter().flatten().map(|&i| self.local_exports[i].1.clone()));
        found
    }

    /// Every name this file exports of its own, under which a `export *` of it does not reach the same
    /// name of another module: declarations, clauses, `export { a } from`, `export * as ns`.
    pub fn explicit_exports(&self) -> BTreeSet<String> {
        let mut names: BTreeSet<String> = self
            .declared
            .iter()
            .map(|d| if d.default { "default".to_owned() } else { d.name.clone() })
            .collect();
        names.extend(self.local_exports.iter().map(|(_, exported)| exported.clone()));
        names
            .extend(self.reexports.iter().flat_map(|r| r.names.iter().map(|(_, exported)| exported.clone())));
        names.extend(self.namespaces.iter().cloned());
        names
    }

    /// Every word of the text.
    pub fn words(&self) -> impl Iterator<Item = &str> {
        self.words.keys().map(|w| &**w)
    }

    /// The line where `word` first occurs in the text, a comment or a string included.
    pub fn first_mention(&self, word: &str) -> Option<u32> {
        self.words.get(word).copied()
    }

    /// Whether a string of dots and slashes only (`"."`) is there.
    pub fn has_dotted_specifier(&self) -> bool {
        self.dotted
    }

    /// How often `name` reads as an identifier or a string token; how many of those are in export clauses;
    /// how many `export` declarations declare it (overloads are one each).
    pub fn own_mentions(&self, name: &str) -> (u32, u32, u32) {
        (
            self.tokens.get(name).copied().unwrap_or(0),
            self.clause.get(name).copied().unwrap_or(0),
            self.declared_by.get(name).map_or(0, Vec::len) as u32,
        )
    }
}

/// Every word of `text`, with the line of its first use.
fn scan_words(text: &str) -> HashMap<Box<str>, u32> {
    let mut words: HashMap<Box<str>, u32> = HashMap::new();
    let mut line = 1u32;
    let mut start: Option<(usize, u32)> = None;
    let mut add = |word: &str, line: u32| {
        if word.len() <= MAX_WORD && !words.contains_key(word) {
            words.insert(word.into(), line);
        }
    };
    for (i, c) in text.char_indices() {
        if is_ident(c) {
            start.get_or_insert((i, line));
        } else if let Some((from, first)) = start.take() {
            add(&text[from..i], first);
        }
        if c == '\n' {
            line += 1;
        }
    }
    if let Some((from, first)) = start {
        add(&text[from..], first);
    }
    words
}

/// The longest string taken for a module specifier.
const MAX_SPECIFIER: usize = 512;
/// The most distinct specifiers kept of one file.
const MAX_SPECIFIERS: usize = 4096;

/// The strings of `text` that read like a module specifier (relative, or a package-like name), found without a
/// parser, for a file the parser rejected: what the file may import, over-approximated. Every quote is tried as
/// the start of a string, whatever came before it, so that no string is lost to a quote in a comment or to
/// a template; a string ends at the same quote, at a line end or a backslash (not read), or after [`MAX_SPECIFIER`]
/// bytes. Work is at most that many bytes per quote, and nothing recurses. A specifier written
/// with an escape is not found.
///
/// What the scan cannot take in is not skipped: the flag it returns says that it saw more than it kept (more
/// than [`MAX_SPECIFIERS`] distinct strings) or a string too long to be a specifier ([`MAX_SPECIFIER`] bytes
/// without a closing quote or a line end, counting only a quote that is not the end of a string before it on
/// the line), and the file is then taken to import anything. Quotes that pair wrongly (an apostrophe in a comment)
/// can hide a long string from this, which is the one case the flag does not cover.
fn scan_specifiers(text: &str) -> (Vec<Box<str>>, bool) {
    let mut incomplete = false;
    // Where the last string that was closed ends: a quote before it is a closing quote or inside that string, and
    // what follows it is code, which may run long without being a string.
    let mut closed_until = 0;
    let bytes = text.as_bytes();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut found: Vec<Box<str>> = Vec::new();
    for (open, &quote) in bytes.iter().enumerate() {
        if !matches!(quote, b'"' | b'\'' | b'`') {
            continue;
        }
        let from = open + 1;
        let room = &bytes[from..bytes.len().min(from + MAX_SPECIFIER + 1)];
        let Some(len) = room.iter().position(|&b| b == quote || b == b'\n' || b == b'\\') else {
            // No end within reach: a string too long to be a specifier, or a quote that opens nothing.
            incomplete |= open >= closed_until && room.len() > MAX_SPECIFIER;
            continue;
        };
        if room[len] == quote && open >= closed_until {
            closed_until = from + len + 1;
        }
        if room[len] != quote || len == 0 {
            continue;
        }
        // Both ends are ASCII quotes, so the slice is on character boundaries.
        let spec = &text[from..from + len];
        if specifier_like(spec) && !seen.contains(spec) {
            if found.len() >= MAX_SPECIFIERS {
                incomplete = true;
            } else {
                seen.insert(spec);
                found.push(spec.into());
            }
        }
    }
    (found, incomplete)
}

/// The longest name of a package (npm's limit); a subpath after it is bounded by [`MAX_SPECIFIER`] only.
const MAX_PACKAGE_NAME: usize = 214;

fn specifier_like(spec: &str) -> bool {
    let relative = spec == "." || spec == ".." || spec.starts_with("./") || spec.starts_with("../");
    if relative {
        return true;
    }
    // The name is `scope/name` for a scope, with its slash, and the first segment otherwise.
    let name = if spec.starts_with('@') {
        spec.match_indices('/').nth(1).map_or(spec, |(end, _)| &spec[..end])
    } else {
        spec.split('/').next().unwrap_or(spec)
    };
    spec.len() <= MAX_SPECIFIER
        && name.len() <= MAX_PACKAGE_NAME
        && spec.starts_with(|c: char| c.is_ascii_alphanumeric() || matches!(c, '@' | '#' | '~' | '$'))
        && spec.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '@' | '#' | '~' | '$' | '/' | '.' | '_' | '-' | ':')
        })
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// What lies at a path of the project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    File,
    Dir,
    Missing,
}

/// What a module specifier names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// The one file it resolves to.
    File(String),
    /// Several files qualify at the same step of the lookup, and which one is meant depends on the tool.
    Ambiguous(Vec<String>),
    /// A directory with a `package.json`, whose `main` or `exports` the scan does not read.
    Unknown,
    /// A relative path that names nothing.
    Missing,
    /// A package name or an alias: not a path.
    Bare,
}

/// Extensions tried after the path itself, in the order of Node and TypeScript.
const TRIED: [&str; 10] = ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "json", "d.ts"];

/// The TypeScript sources a `.js`-style import may mean.
fn substitutes(ext: &str) -> &'static [&'static str] {
    match ext {
        "js" => &["ts", "tsx"],
        "jsx" => &["tsx"],
        "mjs" => &["mts"],
        "cjs" => &["cts"],
        _ => &[],
    }
}

/// The file a relative `spec` of `from_file` names, by the lookup of Node and TypeScript: the exact
/// path, then the path with an extension (and a `.js` import as its TypeScript source), then, for a
/// directory, its `index`. The first step that finds anything decides. Stripping extensions and `/index`
/// from both sides, which an earlier version did, makes `./lib`, `./lib.ts`, `./lib.json` and
/// `./lib/index.ts` one module and invents references.
pub fn resolve(from_file: &str, spec: &str, probe: &mut dyn FnMut(&str) -> Probe) -> Resolution {
    let relative = spec == "." || spec == ".." || spec.starts_with("./") || spec.starts_with("../");
    if !relative {
        return Resolution::Bare;
    }
    let mut parts: Vec<&str> = from_file.split('/').collect();
    parts.pop();
    for part in spec.split('/') {
        match part {
            "." | "" => {}
            ".." => {
                if parts.pop().is_none() {
                    return Resolution::Missing;
                }
            }
            other => parts.push(other),
        }
    }
    let base = parts.join("/");
    let joined = |tail: &str| if base.is_empty() { tail.to_owned() } else { format!("{base}/{tail}") };
    let only_one = |found: Vec<String>| match found.len() {
        0 => None,
        1 => Some(Resolution::File(found.into_iter().next().unwrap_or_default())),
        _ => Some(Resolution::Ambiguous(found)),
    };
    let names_directory = spec.ends_with('/') || spec.ends_with("..") || spec == ".";
    if !names_directory && !base.is_empty() {
        let mut found = Vec::new();
        if probe(&base) == Probe::File {
            found.push(base.clone());
        }
        if let Some((stem, ext)) = base.rsplit_once('.') {
            found.extend(
                substitutes(ext).iter().map(|e| format!("{stem}.{e}")).filter(|p| probe(p) == Probe::File),
            );
        }
        if let Some(done) = only_one(found) {
            return done;
        }
        let with_extension =
            TRIED.iter().map(|e| format!("{base}.{e}")).filter(|p| probe(p) == Probe::File).collect();
        if let Some(done) = only_one(with_extension) {
            return done;
        }
    }
    if base.is_empty() || probe(&base) == Probe::Dir {
        if probe(&joined("package.json")) == Probe::File {
            return Resolution::Unknown;
        }
        let index =
            TRIED.iter().map(|e| joined(&format!("index.{e}"))).filter(|p| probe(p) == Probe::File).collect();
        if let Some(done) = only_one(index) {
            return done;
        }
    }
    Resolution::Missing
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_package_name_is_counted_with_its_scope_and_its_slash() {
        let scoped = |name: usize| format!("@x/{}", "q".repeat(name - 3));
        assert!(specifier_like(&scoped(214)));
        assert!(!specifier_like(&scoped(215)));
        assert!(!specifier_like(&scoped(216)));
        // The subpath is bounded by the specifier, not by the package name.
        assert!(specifier_like(&format!("{}/{}", scoped(214), "p".repeat(200))));
        assert!(specifier_like(&"q".repeat(214)) && !specifier_like(&"q".repeat(215)));
    }

    #[test]
    fn the_scan_says_when_it_could_not_see_everything() {
        let (found, incomplete) = scan_specifiers("import('./a'); 'b'");
        assert_eq!((found.len(), incomplete), (2, false));
        let (_, incomplete) = scan_specifiers(&format!("'{}'", "x".repeat(512)));
        assert!(!incomplete);
        let (_, incomplete) = scan_specifiers(&format!("'{}'", "x".repeat(513)));
        assert!(incomplete);
        let many: String = (0..=MAX_SPECIFIERS).map(|i| format!("'p{i}';")).collect();
        let (found, incomplete) = scan_specifiers(&many);
        assert_eq!((found.len(), incomplete), (MAX_SPECIFIERS, true));
        // A quote that opens nothing before the line ends is no string; one with a long line after it cannot be told
        // from a long string, and counts as one. A short line does not.
        let (_, incomplete) = scan_specifiers(&format!("don't {}\n", "x".repeat(100)));
        assert!(!incomplete);
        let (_, incomplete) = scan_specifiers(&format!("don't {}\n", "x".repeat(2000)));
        assert!(incomplete);
    }

    use super::*;

    fn parse(text: &str) -> Source {
        Source::parse("a.ts", text)
    }

    fn specs(list: &[(String, u32)]) -> Vec<&str> {
        list.iter().map(|(spec, _)| spec.as_str()).collect()
    }

    fn names(src: &Source) -> Vec<String> {
        src.declared_exports().into_iter().map(|d| d.name).collect()
    }

    #[test]
    fn reads_export_forms() {
        let src = parse(
            "import * as ns from \"./a\";\nconst r = require('./b');\nexport function f() {}\nexport {\n  g as h,\n  type T,\n} from \"./c\";\nconst local = 1;\nexport { local as shown };\nexport * from './d';\nconst thing = 2;\nexport default thing;\nexports.x = 1;\n",
        );
        assert!(!src.parse_error && !src.unparsed);
        assert_eq!(src.exported_as("f").into_iter().collect::<Vec<_>>(), ["f"]);
        assert_eq!(specs(&src.whole_module), ["./b", "./a"]);
        assert!(src.commonjs);
        let from_c = src.reexports.iter().find(|c| c.spec == "./c").unwrap();
        assert_eq!(from_c.names, [("g".into(), "h".into()), ("T".into(), "T".into())]);
        assert_eq!(from_c.line, 4);
        assert_eq!(src.exported_as("local").into_iter().collect::<Vec<_>>(), ["shown"]);
        assert!(src.reexports.iter().any(|c| c.star && c.spec == "./d"));
        assert_eq!(src.exported_as("thing").into_iter().collect::<Vec<_>>(), ["default"]);
        assert!(src.exported_as("other").is_empty());
    }

    #[test]
    fn reads_import_forms_across_lines_and_with_comments() {
        let src = parse(
            "import def, { a as b, type C } from \"./x\";\nimport {\n  d, // note\n  e as f,\n} from './y'\nimport * as ns from \"./z\"\nimport \"./side\"\nimport type { T } from \"./t\"\nimport q = require(\"./q\")\n",
        );
        assert_eq!(src.imports.len(), 5, "{:?}", src.imports);
        let x = &src.imports[0];
        assert!(x.has_default && x.default_local.as_deref() == Some("def"));
        assert_eq!(x.names, [("a".into(), "b".into()), ("C".into(), "C".into())]);
        assert_eq!(src.imports[1].names, [("d".into(), "d".into()), ("e".into(), "f".into())]);
        assert_eq!(src.imports[3].line, 7);
        assert!(src.imports[3].names.is_empty());
        assert_eq!(specs(&src.whole_module), ["./q", "./z"]);
    }

    #[test]
    fn dynamic_imports_and_requires_with_a_literal_are_seen_anywhere() {
        let src = parse(
            "async function f() { await import('./a'); const x = require('./b', 1); import(name); require(name) }\n",
        );
        assert_eq!(specs(&src.dynamic), ["./a"]);
        assert_eq!(specs(&src.whole_module), ["./b"]);
    }

    #[test]
    fn text_in_comments_strings_templates_and_regexes_is_not_code() {
        let src = parse(
            "// export const nope = 1\n/* import { z } from './c' */\nconst s = \"export const a = 1\", t = `import {x} from './b'`, r = /export const q/;\nexport const real = 1\n",
        );
        assert_eq!(names(&src), ["real"]);
        assert!(src.imports.is_empty());
    }

    #[test]
    fn every_declarator_and_pattern_is_listed_with_its_kind_and_line() {
        let src = parse(
            "export const a = 1,\n  { b, c: [d, ...e], ...f } = g, h = 2\nexport let i\nexport var j\nexport function k() {}\nexport class L {}\nexport interface M {}\nexport type N = 1\nexport enum O {}\nexport namespace P {}\n",
        );
        assert_eq!(names(&src), ["a", "b", "d", "e", "f", "h", "i", "j", "k", "L", "M", "N", "O", "P"]);
        let kinds: Vec<_> = src.declared_exports().iter().map(|d| (d.line, d.kind)).collect();
        assert_eq!(kinds[0], (1, "const"));
        assert_eq!(kinds[1], (2, "const"));
        assert_eq!(kinds[6], (3, "let"));
        assert_eq!(kinds[13], (10, "namespace"));
        assert!(!src.unparsed);
    }

    #[test]
    fn a_computed_key_or_an_unknown_clause_name_is_unparsed_and_a_syntax_error_is_not_a_program() {
        assert!(parse("export const { [k]: v } = o\n").unparsed);
        assert!(parse("export { missing }\n").unparsed);
        assert!(!parse("const a = 1\nexport { a }\n").unparsed);
        assert!(!parse("import * as ns from './x'\nexport { ns }\n").unparsed);
        assert!(parse("export const a = ;\n").parse_error);
        assert!(!parse("export const a = 1\n").parse_error);
    }

    #[test]
    fn commonjs_is_a_free_module_or_exports_and_not_a_bound_one() {
        for text in [
            "module.exports = 1",
            "exports.a = 1",
            "export {}\nconst m = module\nm.exports = { a }",
            "module['exports'] = 1",
            "Object.assign(exports, { a })",
            "Object.defineProperty(module, 'exports', { value: 1 })",
            "export = a",
            "if (x) exports.a = 1",
        ] {
            assert!(parse(text).commonjs, "{text}");
        }
        for text in [
            "export function load(module) { return module.exports }",
            "export function f() { const exports = {}; return exports }",
            "declare module \"x\" {}\nexport const a = 1",
            "export const a = 1 // module.exports",
        ] {
            assert!(!parse(text).commonjs, "{text}");
        }
    }

    #[test]
    fn a_clause_names_declarations_of_any_statement() {
        let src = parse("const a = 1, b = 2\nfunction f() {}\nexport { a, f as g }\n");
        assert_eq!(names(&src), ["a", "f"]);
        assert_eq!(src.kind_of("f"), Some("function"));
        assert_eq!(src.exported_as("f").into_iter().collect::<Vec<_>>(), ["g"]);
        assert!(src.exported_as("b").is_empty());
    }

    #[test]
    fn explicit_exports_name_what_shadows_a_star() {
        let src = parse(
            "export const a = 1\nconst b = 2\nexport { b as c }\nexport { d as e } from './x'\nexport * as ns from './y'\nexport * from './z'\n",
        );
        assert_eq!(src.explicit_exports().into_iter().collect::<Vec<_>>(), ["a", "c", "e", "ns"]);
    }

    #[test]
    fn mentions_count_tokens_and_not_comments_or_foreign_names() {
        let src = parse(
            "// foo in a comment\nimport { foo as bar } from './x'\nexport const one = 1\nexport { one as two }\nconsole.log(one, 'one', `one`)\n",
        );
        // `one`: the declaration, the clause, the call, the string. The template is no token.
        assert_eq!(src.own_mentions("one"), (4, 1, 1));
        assert_eq!(src.own_mentions("foo"), (0, 0, 0));
        assert!(src.first_mention("foo").is_some(), "the raw words still see the comment");
        assert_eq!(src.own_mentions("bar").0, 1);
    }

    #[test]
    fn jsx_names_and_attributes_are_tokens_and_its_text_is_not() {
        let src = Source::parse(
            "a.tsx",
            "export const A = () => <Foo bar=\"baz\">it's text, with export const x = 1</Foo>\n",
        );
        assert_eq!(names(&src), ["A"]);
        assert_eq!(src.own_mentions("Foo").0, 2);
        assert!(!src.parse_error);
    }

    #[test]
    fn a_generic_arrow_and_comparisons_are_not_jsx() {
        let src = parse("export const f = <T,>(x: T) => x < 1 && 2 > 1\nexport const g = a < b, h = c > d\n");
        assert_eq!(names(&src), ["f", "g", "h"]);
    }

    #[test]
    fn plainly_absurd_nesting_is_a_parse_error_without_the_parser() {
        let brackets = format!("export const x = {}1{}\n", "[".repeat(600), "]".repeat(600));
        assert!(parse(&brackets).parse_error);
        let ok = format!("export const x = {}1{}\n", "[".repeat(100), "]".repeat(100));
        assert!(!parse(&ok).parse_error);
    }

    #[test]
    fn long_files_of_declarators_are_read_in_linear_time() {
        let list: Vec<String> = (0..80_000).map(|i| format!("a{i} = {i}")).collect();
        let started = std::time::Instant::now();
        let src = parse(&format!("export const {}\n", list.join(", ")));
        assert_eq!(src.declared_exports().len(), 80_000);
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
    }

    fn files(existing: &[&str], dirs: &[&str]) -> impl FnMut(&str) -> Probe {
        let files: BTreeSet<String> = existing.iter().map(|s| (*s).to_owned()).collect();
        let dirs: BTreeSet<String> = dirs.iter().map(|s| (*s).to_owned()).collect();
        move |path| {
            if files.contains(path) {
                Probe::File
            } else if dirs.contains(path) {
                Probe::Dir
            } else {
                Probe::Missing
            }
        }
    }

    fn file(path: &str) -> Resolution {
        Resolution::File(path.to_owned())
    }

    #[test]
    fn a_specifier_resolves_to_one_file_in_node_and_typescript_order() {
        let mut fs = files(
            &["src/lib.ts", "src/lib/index.ts", "src/data.json", "src/a.ts", "src/b.tsx", "src/b.ts"],
            &["src/lib"],
        );
        assert_eq!(resolve("src/use.ts", "./lib", &mut fs), file("src/lib.ts"));
        assert_eq!(resolve("src/use.ts", "./lib.ts", &mut fs), file("src/lib.ts"));
        assert_eq!(resolve("src/use.ts", "./lib/", &mut fs), file("src/lib/index.ts"));
        assert_eq!(resolve("src/use.ts", "./data.json", &mut fs), file("src/data.json"));
        assert_eq!(resolve("src/x/use.ts", "../a.js", &mut fs), file("src/a.ts"));
        assert_eq!(
            resolve("src/use.ts", "./b", &mut fs),
            Resolution::Ambiguous(vec!["src/b.ts".into(), "src/b.tsx".into()])
        );
        assert_eq!(resolve("src/use.ts", "./nothing", &mut fs), Resolution::Missing);
        assert_eq!(resolve("src/use.ts", "pkg", &mut fs), Resolution::Bare);
        assert_eq!(resolve("use.ts", "../out", &mut fs), Resolution::Missing);
    }

    #[test]
    fn a_dot_is_the_index_of_a_directory_unless_it_is_a_package() {
        let mut root = files(&["index.ts", "use.ts"], &[]);
        assert_eq!(resolve("use.ts", ".", &mut root), file("index.ts"));
        assert_eq!(resolve("a/use.ts", "..", &mut root), file("index.ts"));
        let mut package = files(&["index.ts", "use.ts", "package.json"], &[]);
        assert_eq!(resolve("use.ts", ".", &mut package), Resolution::Unknown);
        let mut either = files(&["lib.js", "lib.ts"], &[]);
        assert_eq!(
            resolve("use.ts", "./lib.js", &mut either),
            Resolution::Ambiguous(vec!["lib.js".into(), "lib.ts".into()])
        );
    }

    #[test]
    fn extensions_are_compared_in_lower_case() {
        assert!(is_script("src/A.TS") && is_script("x.mjs") && !is_script("x.json") && !is_script("x.go"));
    }
}
