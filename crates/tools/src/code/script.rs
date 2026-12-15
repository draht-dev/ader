//! What the code graph does not say about TypeScript and JavaScript, read off the source: whether a
//! declaration is exported, which names a barrel re-exports, which files import another and how, and
//! which module a specifier names.
//!
//! This is a lexer plus a reader of top-level `import` and `export` statements, not a parser, and nothing
//! here is trusted to be exact: the callers use it to find uses and to disclose doubt, and they never
//! take its silence for proof (see `mod.rs`, the name guard). The lexer drops comments and the text of
//! strings, templates, regular expressions and JSX, so code that is only spelled inside them is not read,
//! and it keeps line numbers. It is iterative, so no source can overflow the stack, and every scan that
//! looks ahead for a closing delimiter is bounded. Statements are read at nesting depth zero only. What it
//! cannot read is not guessed: a regular expression after `}` or `)` is taken for a division, and a
//! `require` with an argument that is not a plain string is not seen at all.

use std::collections::{BTreeSet, HashMap, HashSet};

const EXTENSIONS: [&str; 8] = ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];
/// Files that may hold JSX: `.ts` cannot (`<T>x` is a type assertion there).
const JSX_EXTENSIONS: [&str; 5] = ["tsx", "jsx", "js", "mjs", "cjs"];
/// How far a lookahead for a closing delimiter goes, so that a hostile file cannot make the lexer quadratic.
const LOOKAHEAD: usize = 2000;
/// Words longer than this are not kept as mentions.
const MAX_WORD: usize = 128;

fn extension(path: &str) -> Option<String> {
    path.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase())
}

/// kg compares the lower-cased extension, so `A.TS` is a script too.
pub fn is_script(path: &str) -> bool {
    extension(path).is_some_and(|ext| EXTENSIONS.contains(&ext.as_str()))
}

/// Whether `path` is read for JSX.
pub fn has_jsx(path: &str) -> bool {
    extension(path).is_some_and(|ext| JSX_EXTENSIONS.contains(&ext.as_str()))
}

/// `export { a as b } from "spec"` and `export * from "spec"`.
#[derive(Debug, Clone, PartialEq, Eq)]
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
#[derive(Debug, Clone, PartialEq, Eq)]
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

/// A top-level `export` declaration: `function f`, `const a, b`, `default class C`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Declared {
    pub name: String,
    pub default: bool,
    line: u32,
    /// `const`, `let`, `var`, `function`, `class`, `interface`, `type`, `enum` or `namespace`.
    kind: &'static str,
}

/// A name an `export` declaration binds, as written in the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredExport {
    pub name: String,
    pub line: u32,
    pub kind: &'static str,
}

#[derive(Debug, Default)]
pub struct Source {
    declared: Vec<Declared>,
    /// Top-level declarations that are not exported by their own statement: what an export clause may name.
    locals: Vec<Declared>,
    /// Indexes of `declared`, `locals` and `local_exports` by name, so that a file of tens of thousands of
    /// declarators is not searched linearly for each of them.
    declared_by: HashMap<String, Vec<usize>>,
    local_by: HashMap<String, usize>,
    clause_by: HashMap<String, Vec<usize>>,
    /// Tokens up to here belong to the head of an `export` statement or of a declaration read already.
    claimed_to: usize,
    /// `export * as ns from "spec"`: the `(spec, line)` of the entries of `whole_module` that re-export.
    pub star_as: Vec<(String, u32)>,
    /// `export { local as name }` and `export default local`: `(local, exported)`.
    local_exports: Vec<(String, String)>,
    /// `export * as ns from`: the names it exports.
    namespaces: Vec<String>,
    pub reexports: Vec<Reexport>,
    pub imports: Vec<Import>,
    /// Specifiers used as a whole module, with the line: `import * as ns from "spec"`,
    /// `import def, * as ns`, `export * as ns from`, `require("spec")`.
    pub whole_module: Vec<(String, u32)>,
    /// `import("spec")` with a string, anywhere in the file.
    pub dynamic: Vec<(String, u32)>,
    /// `module.exports`, `exports.x`, `module["exports"]` or `export =`: exports the scan cannot enumerate.
    pub commonjs: bool,
    /// The exports of the file could not be read with certainty (a pattern or a declarator list that is not
    /// understood, an export clause that names nothing the file declares): none of them may be called unreferenced.
    pub unparsed: bool,
    /// A string made of dots and slashes only (`"."`, `"../.."`): a module named by no word, which is the
    /// `index` of a directory.
    dotted: bool,
    /// Every word of the text, comments, strings and JSX text included, and the contents of strings
    /// that are not words, with the line of its first use. Independent of the lexer on purpose: the name
    /// guard must not lose a mention to a desynchronised lexer.
    words: HashMap<Box<str>, u32>,
    /// How often an identifier or string token reads so.
    tokens: HashMap<Box<str>, u32>,
    /// Tokens that belong to an export clause (`export { a as b }`, `export default a`), not to a declaration.
    clause: HashMap<String, u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ident,
    Punct,
    Str,
    /// A number, a template literal, a regular expression or a JSX element: nothing that is read.
    Other,
}

#[derive(Debug, Clone)]
struct Tok {
    kind: Kind,
    text: String,
    line: u32,
    /// Nesting of `{`, `(` and `[` around the token; an opening and its closing bracket share it.
    depth: u32,
}

impl Tok {
    fn is(&self, kind: Kind, text: &str) -> bool {
        self.kind == kind && self.text == text
    }

    fn punct(&self, text: &str) -> bool {
        self.is(Kind::Punct, text)
    }

    fn word(&self, text: &str) -> bool {
        self.is(Kind::Ident, text)
    }
}

/// Words after which a `/` starts a regular expression, and `<` an element, instead of comparing or dividing.
const EXPRESSION_AFTER: [&str; 14] = [
    "return",
    "typeof",
    "instanceof",
    "in",
    "of",
    "new",
    "delete",
    "void",
    "throw",
    "case",
    "do",
    "else",
    "await",
    "yield",
];

/// What the lexer is in the middle of. Nesting is a stack here, not recursion.
#[derive(Debug, Clone, Copy)]
enum Frame {
    /// Code that ends at the `}` which closes the brace opened at this depth: a template's `${ }` or a JSX `{ }`.
    Braces(u32),
    /// The text of a template literal.
    Template,
    /// An opening JSX tag, `named` once its name has been read.
    JsxTag { named: bool },
    /// The children of a JSX element.
    JsxChildren,
}

struct Lexer {
    chars: Vec<char>,
    at: usize,
    line: u32,
    depth: u32,
    jsx: bool,
    toks: Vec<Tok>,
    frames: Vec<Frame>,
}

impl Lexer {
    fn peek(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.at + ahead).copied()
    }

    fn push(&mut self, kind: Kind, text: String, line: u32) {
        self.toks.push(Tok { kind, text, line, depth: self.depth });
    }

    fn regex_allowed(&self) -> bool {
        match self.toks.last() {
            None => true,
            Some(t) => match t.kind {
                Kind::Punct => !matches!(t.text.as_str(), ")" | "]" | "}"),
                Kind::Ident => EXPRESSION_AFTER.contains(&t.text.as_str()),
                Kind::Str | Kind::Other => false,
            },
        }
    }

    fn run(&mut self) {
        loop {
            let more = match self.frames.last() {
                Some(Frame::Template) => self.template(),
                Some(Frame::JsxTag { .. }) => self.jsx_tag(),
                Some(Frame::JsxChildren) => self.jsx_children(),
                _ => self.code(),
            };
            if !more {
                return;
            }
        }
    }

    fn open_braces(&mut self, text: &str) {
        self.push(Kind::Punct, text.to_owned(), self.line);
        self.at += text.len();
        self.depth += 1;
        self.frames.push(Frame::Braces(self.depth));
    }

    fn closes_braces(&self) -> bool {
        matches!(self.frames.last(), Some(Frame::Braces(depth)) if *depth == self.depth)
    }

    /// An element is done: the code around it gets a value, JSX around it gets nothing.
    fn finish_element(&mut self) {
        if !matches!(self.frames.last(), Some(Frame::JsxChildren)) {
            self.push(Kind::Other, String::new(), self.line);
        }
    }

    /// Reads code until a frame is opened or closed (true), or the end of the text (false).
    fn code(&mut self) -> bool {
        while let Some(c) = self.peek(0) {
            match c {
                '\n' => {
                    self.line += 1;
                    self.at += 1;
                }
                c if c.is_whitespace() => self.at += 1,
                '/' if self.peek(1) == Some('/') => {
                    while self.peek(0).is_some_and(|c| c != '\n') {
                        self.at += 1;
                    }
                }
                '/' if self.peek(1) == Some('*') => {
                    self.at += 2;
                    while let Some(c) = self.peek(0) {
                        if c == '*' && self.peek(1) == Some('/') {
                            self.at += 2;
                            break;
                        }
                        if c == '\n' {
                            self.line += 1;
                        }
                        self.at += 1;
                    }
                }
                '/' if self.regex_allowed() && self.regex() => {}
                '<' if self.jsx && self.regex_allowed() && self.jsx_head() => {
                    self.at += 1;
                    self.frames.push(Frame::JsxTag { named: false });
                    return true;
                }
                '"' | '\'' => self.string(c),
                '`' => {
                    self.at += 1;
                    self.frames.push(Frame::Template);
                    return true;
                }
                '}' if self.closes_braces() => {
                    self.at += 1;
                    self.depth -= 1;
                    self.push(Kind::Punct, "}".to_owned(), self.line);
                    self.frames.pop();
                    return true;
                }
                c if is_ident(c) && !c.is_ascii_digit() => {
                    let start = self.at;
                    while self.peek(0).is_some_and(is_ident) {
                        self.at += 1;
                    }
                    let text: String = self.chars[start..self.at].iter().collect();
                    self.push(Kind::Ident, text, self.line);
                }
                c if c.is_ascii_digit() => {
                    while self.peek(0).is_some_and(|c| is_ident(c) || c == '.') {
                        self.at += 1;
                    }
                    self.push(Kind::Other, String::new(), self.line);
                }
                '{' | '(' | '[' => {
                    self.push(Kind::Punct, c.to_string(), self.line);
                    self.depth += 1;
                    self.at += 1;
                }
                '}' | ')' | ']' => {
                    self.depth = self.depth.saturating_sub(1);
                    self.push(Kind::Punct, c.to_string(), self.line);
                    self.at += 1;
                }
                other => {
                    self.push(Kind::Punct, other.to_string(), self.line);
                    self.at += 1;
                }
            }
        }
        false
    }

    fn string(&mut self, quote: char) {
        let line = self.line;
        self.at += 1;
        let mut text = String::new();
        while let Some(c) = self.peek(0) {
            if c == quote {
                self.at += 1;
                break;
            }
            if c == '\n' {
                // An unterminated string ends at the line: the rest is code again.
                break;
            }
            if c == '\\' {
                if self.peek(1) == Some('\n') {
                    self.line += 1;
                }
                text.push(c);
                self.at += 1;
            }
            if let Some(c) = self.peek(0) {
                text.push(c);
                self.at += 1;
            }
        }
        self.push(Kind::Str, text, line);
    }

    /// The text of a template literal, up to its end (the frame is closed) or the next `${` (code opens).
    fn template(&mut self) -> bool {
        while let Some(c) = self.peek(0) {
            match c {
                '`' => {
                    self.at += 1;
                    self.frames.pop();
                    self.push(Kind::Other, String::new(), self.line);
                    return true;
                }
                '\\' => {
                    if self.peek(1) == Some('\n') {
                        self.line += 1;
                    }
                    self.at += 2;
                }
                '$' if self.peek(1) == Some('{') => {
                    self.open_braces("${");
                    return true;
                }
                c => {
                    if c == '\n' {
                        self.line += 1;
                    }
                    self.at += 1;
                }
            }
        }
        false
    }

    /// An opening tag: its name (read as an identifier, a component being a use), its attributes, whose
    /// names are not read and whose `{ }` values are code, and its end.
    fn jsx_tag(&mut self) -> bool {
        while let Some(c) = self.peek(0) {
            match c {
                '\n' => {
                    self.line += 1;
                    self.at += 1;
                }
                '/' if self.peek(1) == Some('>') => {
                    self.at += 2;
                    self.frames.pop();
                    self.finish_element();
                    return true;
                }
                '>' => {
                    self.at += 1;
                    if let Some(frame) = self.frames.last_mut() {
                        *frame = Frame::JsxChildren;
                    }
                    return true;
                }
                '{' => {
                    self.open_braces("{");
                    return true;
                }
                '"' | '\'' => {
                    // An attribute string has no escapes and may span lines.
                    self.at += 1;
                    while let Some(d) = self.peek(0) {
                        self.at += 1;
                        if d == '\n' {
                            self.line += 1;
                        }
                        if d == c {
                            break;
                        }
                    }
                }
                c if is_ident(c) => {
                    let start = self.at;
                    while self.peek(0).is_some_and(|c| is_ident(c) || matches!(c, '-' | ':' | '.')) {
                        self.at += 1;
                    }
                    if matches!(self.frames.last(), Some(Frame::JsxTag { named: false })) {
                        self.frames.pop();
                        self.frames.push(Frame::JsxTag { named: true });
                        let name: String = self.chars[start..self.at].iter().collect();
                        for part in name.split(['.', ':']).filter(|p| !p.is_empty()) {
                            self.push(Kind::Ident, part.to_owned(), self.line);
                        }
                    }
                }
                _ => self.at += 1,
            }
        }
        false
    }

    /// The children of an element: text is not code, `{ }` is, and a tag opens or closes an element.
    fn jsx_children(&mut self) -> bool {
        while let Some(c) = self.peek(0) {
            match c {
                '\n' => {
                    self.line += 1;
                    self.at += 1;
                }
                '{' => {
                    self.open_braces("{");
                    return true;
                }
                '<' if self.peek(1) == Some('/') => {
                    while let Some(c) = self.peek(0) {
                        self.at += 1;
                        if c == '\n' {
                            self.line += 1;
                        }
                        if c == '>' {
                            break;
                        }
                    }
                    self.frames.pop();
                    self.finish_element();
                    return true;
                }
                '<' if self.jsx_head() => {
                    self.at += 1;
                    self.frames.push(Frame::JsxTag { named: false });
                    return true;
                }
                _ => self.at += 1,
            }
        }
        false
    }

    /// Whether the `<` at `at` opens a JSX element: a name (or nothing, for a fragment), then attributes
    /// that are plain, `name="text"`, `name={...}` or `{...spread}`, then `>` or `/>`. `<T extends U>(`
    /// of a generic arrow function is not one. Looks ahead a bounded way.
    fn jsx_head(&self) -> bool {
        let end = self.at.saturating_add(LOOKAHEAD);
        let at = |i: usize| if i < end { self.chars.get(i).copied() } else { None };
        let skip_space = |mut i: usize| {
            while at(i).is_some_and(char::is_whitespace) {
                i += 1;
            }
            i
        };
        // After a `{` at `i`: the index after its matching `}`.
        let skip_braces = |mut i: usize| -> Option<usize> {
            let mut depth = 0u32;
            while let Some(c) = at(i) {
                i += 1;
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(i);
                        }
                    }
                    '"' | '\'' | '`' => {
                        while let Some(d) = at(i) {
                            i += 1;
                            if d == '\\' {
                                i += 1;
                            } else if d == c {
                                break;
                            }
                        }
                    }
                    _ => {}
                }
            }
            None
        };
        let mut i = self.at + 1;
        match at(i) {
            Some('>') => return true,
            Some(c) if is_ident(c) && !c.is_ascii_digit() => {}
            _ => return false,
        }
        while at(i).is_some_and(|c| is_ident(c) || matches!(c, '.' | '-' | ':')) {
            i += 1;
        }
        let mut first = true;
        loop {
            i = skip_space(i);
            match at(i) {
                Some('/') => return at(i + 1) == Some('>'),
                Some('>') => return true,
                Some('{') => match skip_braces(i) {
                    Some(next) => i = next,
                    None => return false,
                },
                Some(c) if is_ident(c) => {
                    let start = i;
                    while at(i).is_some_and(|c| is_ident(c) || matches!(c, '-' | ':')) {
                        i += 1;
                    }
                    if first && self.chars[start..i].iter().collect::<String>() == "extends" {
                        return false;
                    }
                    first = false;
                    i = skip_space(i);
                    if at(i) == Some('=') {
                        i = skip_space(i + 1);
                        match at(i) {
                            Some(q @ ('"' | '\'')) => {
                                i += 1;
                                while at(i).is_some_and(|c| c != q) {
                                    i += 1;
                                }
                                if at(i).is_none() {
                                    return false;
                                }
                                i += 1;
                            }
                            Some('{') => match skip_braces(i) {
                                Some(next) => i = next,
                                None => return false,
                            },
                            _ => return false,
                        }
                    }
                }
                _ => return false,
            }
        }
    }

    /// A regular expression literal at `at`; false (nothing consumed) when the line, or the lookahead, ends first.
    fn regex(&mut self) -> bool {
        let mut end = self.at + 1;
        let limit = self.at.saturating_add(LOOKAHEAD);
        let mut in_class = false;
        while let Some(&c) = self.chars.get(end) {
            if end > limit {
                return false;
            }
            match c {
                '\n' => return false,
                '\\' => end += 1,
                '[' => in_class = true,
                ']' => in_class = false,
                '/' if !in_class => {
                    self.push(Kind::Other, String::new(), self.line);
                    self.at = end + 1;
                    return true;
                }
                _ => {}
            }
            end += 1;
        }
        false
    }
}

fn lex(text: &str, jsx: bool) -> Vec<Tok> {
    let mut lexer = Lexer {
        chars: text.chars().collect(),
        at: 0,
        line: 1,
        depth: 0,
        jsx,
        toks: Vec::new(),
        frames: Vec::new(),
    };
    lexer.run();
    lexer.toks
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

/// Words that cannot name the declaration of `export default <word>`.
const DEFAULT_DECLARATION_WORDS: [&str; 14] = [
    "function",
    "class",
    "async",
    "abstract",
    "interface",
    "enum",
    "new",
    "typeof",
    "void",
    "await",
    "yield",
    "this",
    "null",
    "true",
];

/// Words that start a statement, which end a list of declarations that has no semicolon.
const STATEMENT_WORDS: [&str; 22] = [
    "const",
    "let",
    "var",
    "function",
    "class",
    "export",
    "import",
    "return",
    "if",
    "for",
    "while",
    "switch",
    "type",
    "interface",
    "enum",
    "async",
    "declare",
    "namespace",
    "module",
    "do",
    "try",
    "throw",
];

impl Source {
    /// `jsx` says whether the file may hold JSX (see [`has_jsx`]).
    pub fn parse(text: &str, jsx: bool) -> Self {
        let toks = lex(text, jsx);
        let mut out = Self { words: scan_words(text), ..Self::default() };
        for t in &toks {
            if matches!(t.kind, Kind::Ident | Kind::Str) && t.text.len() <= MAX_WORD {
                *out.tokens.entry(t.text.as_str().into()).or_default() += 1;
                if t.kind == Kind::Str {
                    out.words.entry(t.text.as_str().into()).or_insert(t.line);
                    if t.text.contains('.') && t.text.chars().all(|c| c == '.' || c == '/') {
                        out.dotted = true;
                    }
                }
            }
        }
        // A file with `export` or `import` syntax is a module: `module` and `exports` there are names of its own
        // unless they are used the way CommonJS uses them.
        let esm = toks.iter().enumerate().any(|(i, t)| {
            t.depth == 0
                && t.kind == Kind::Ident
                && (i == 0 || !toks[i - 1].punct("."))
                && (t.text == "export"
                    || t.text == "import" && !toks.get(i + 1).is_some_and(|n| n.punct("(") || n.punct(".")))
        });
        for (i, tok) in toks.iter().enumerate() {
            if tok.kind != Kind::Ident || (i > 0 && toks[i - 1].punct(".")) {
                continue;
            }
            let at = |n: usize| toks.get(i + n);
            // `("spec")` and `("spec", ...)`: a literal argument, which may be followed by more.
            let literal = || match (at(1), at(2), at(3)) {
                (Some(open), Some(spec), Some(next))
                    if open.punct("(") && spec.kind == Kind::Str && (next.punct(")") || next.punct(",")) =>
                {
                    Some(spec.text.clone())
                }
                _ => None,
            };
            match tok.text.as_str() {
                "import" if at(1).is_some_and(|t| t.punct("(")) => {
                    if let Some(spec) = literal() {
                        out.dynamic.push((spec, tok.line));
                    }
                }
                "export" if tok.depth == 0 => out.export_statement(&toks, i),
                "import" if tok.depth == 0 => out.import_statement(&toks, i),
                "require" => {
                    if let Some(spec) = literal() {
                        out.whole_module.push((spec, tok.line));
                    }
                }
                "const" | "let" | "var" | "function" | "class" | "interface" | "enum" | "type"
                | "namespace" | "declare" | "abstract" | "async"
                    if tok.depth == 0 && i >= out.claimed_to =>
                {
                    out.declaration(&toks, i, false);
                }
                // At any depth: `if (x) exports.foo = 1` exports conditionally, and `module[key] = x` or a
                // member of an alias (`const m = module`) is a shape the scan cannot enumerate either.
                "module" | "exports" => {
                    let member = at(1).is_some_and(|t| t.punct("["))
                        || at(1).is_some_and(|t| t.punct("."))
                            && (tok.text == "exports" || at(2).is_some_and(|t| t.word("exports")));
                    // `Object.assign(exports, ...)`, `Object.defineProperty(module, "exports", ...)`.
                    let handed_on = i >= 4
                        && toks[i - 1].punct("(")
                        && matches!(
                            toks[i - 2].text.as_str(),
                            "assign" | "defineProperty" | "defineProperties"
                        )
                        && toks[i - 3].punct(".")
                        && toks[i - 4].word("Object");
                    // Elsewhere a bare name is the CommonJS object (or an alias of it) unless the file is a module.
                    let bare =
                        !esm && !at(1).is_some_and(|t| {
                            t.kind == Kind::Str || t.kind == Kind::Ident && t.line == tok.line
                        }) && !(i > 0 && matches!(toks[i - 1].text.as_str(), "declare" | "namespace"));
                    if member || handed_on || bare {
                        out.commonjs = true;
                    }
                }
                _ => {}
            }
        }
        out.finish();
        // A name before `as` in an import or re-export clause belongs to another module: it binds nothing here.
        let mut foreign: Vec<&str> = Vec::new();
        for import in &out.imports {
            foreign.extend(
                import.names.iter().filter(|(imported, local)| imported != local).map(|(i, _)| i.as_str()),
            );
        }
        for reexport in &out.reexports {
            for (imported, exported) in &reexport.names {
                foreign.push(imported);
                if exported != imported {
                    foreign.push(exported);
                }
            }
        }
        for name in foreign {
            if let Some(count) = out.tokens.get_mut(name) {
                *count = count.saturating_sub(1);
            }
        }
        out
    }

    fn declare(&mut self, name: &Tok, default: bool, kind: &'static str, exported: bool) {
        if name.kind == Kind::Ident {
            let declared = Declared { name: name.text.clone(), default, line: name.line, kind };
            if exported {
                self.declared.push(declared);
            } else {
                self.locals.push(declared);
            }
        }
    }

    /// Fills the indexes, and discloses what the clauses name that nothing here declares.
    fn finish(&mut self) {
        for (i, declared) in self.declared.iter().enumerate() {
            self.declared_by.entry(declared.name.clone()).or_default().push(i);
        }
        for (i, local) in self.locals.iter().enumerate() {
            self.local_by.entry(local.name.clone()).or_insert(i);
        }
        for (i, (local, _)) in self.local_exports.iter().enumerate() {
            self.clause_by.entry(local.clone()).or_default().push(i);
        }
        let imported: HashSet<&str> = self
            .imports
            .iter()
            .flat_map(|i| {
                i.default_local.iter().map(String::as_str).chain(i.names.iter().map(|(_, l)| l.as_str()))
            })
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

    /// `toks[i]` is a top-level `export`.
    fn export_statement(&mut self, toks: &[Tok], i: usize) {
        let line = toks[i].line;
        let mut j = i + 1;
        let Some(first) = toks.get(j) else { return };
        if first.word("default") {
            let to = self.default_export(toks, j + 1);
            self.claimed_to = self.claimed_to.max(to);
            return;
        }
        if first.punct("=") {
            self.commonjs = true;
            return;
        }
        if first.word("type") && toks.get(j + 1).is_some_and(|t| t.punct("{") || t.punct("*")) {
            j += 1;
        }
        let Some(first) = toks.get(j) else { return };
        if first.punct("*") {
            let mut k = j + 1;
            let namespace = toks.get(k).is_some_and(|t| t.word("as"));
            let exported = toks.get(k + 1).map(|t| t.text.clone());
            if namespace {
                k += 2;
            }
            if let Some(spec) = from_spec(toks, k) {
                if namespace {
                    self.whole_module.push((spec.clone(), line));
                    self.star_as.push((spec, line));
                    self.namespaces.extend(exported);
                } else {
                    self.reexports.push(Reexport { line, spec, star: true, names: Vec::new() });
                }
            }
        } else if first.punct("{") {
            let (names, after) = name_list(toks, j);
            match from_spec(toks, after) {
                Some(spec) => self.reexports.push(Reexport { line, spec, star: false, names }),
                None => {
                    for (local, exported) in &names {
                        *self.clause.entry(local.clone()).or_default() += 1;
                        if exported != local {
                            *self.clause.entry(exported.clone()).or_default() += 1;
                        }
                    }
                    self.local_exports.extend(names);
                }
            }
        } else {
            let to = self.declaration(toks, j, true);
            self.claimed_to = self.claimed_to.max(to);
        }
    }

    /// `toks[k]` follows `export default`; the index after what was read as the head of a declaration.
    fn default_export(&mut self, toks: &[Tok], mut k: usize) -> usize {
        while toks.get(k + 1).is_some()
            && toks[k].kind == Kind::Ident
            && matches!(toks[k].text.as_str(), "async" | "abstract" | "declare")
        {
            k += 1;
        }
        let Some(first) = toks.get(k) else { return k };
        if first.kind == Kind::Ident
            && matches!(first.text.as_str(), "function" | "class" | "interface" | "enum")
        {
            let mut n = k + 1;
            if toks.get(n).is_some_and(|t| t.punct("*")) {
                n += 1;
            }
            if let Some(name) = toks.get(n).filter(|t| !t.word("extends") && !t.word("implements")) {
                self.declare(name, true, kind_word(&first.text), true);
            }
            return k + 1;
        } else if first.kind == Kind::Ident && !DEFAULT_DECLARATION_WORDS.contains(&first.text.as_str()) {
            // `export default name` exports a declaration made elsewhere.
            let ends = toks.get(k + 1).is_none_or(|next| next.punct(";") || next.line > first.line);
            if ends {
                *self.clause.entry(first.text.clone()).or_default() += 1;
                self.local_exports.push((first.text.clone(), "default".into()));
            }
        }
        k
    }

    /// `toks[j]` is the start of a declaration (after `export`, or alone): the names it declares, as exports
    /// or as locals. Returns the index after its keyword.
    fn declaration(&mut self, toks: &[Tok], j: usize, exported: bool) -> usize {
        let mut k = j;
        while toks.get(k).is_some_and(|t| {
            t.kind == Kind::Ident && matches!(t.text.as_str(), "declare" | "abstract" | "async")
        }) {
            k += 1;
        }
        let Some(keyword) = toks.get(k).filter(|t| t.kind == Kind::Ident) else { return k };
        let name_at = |n: usize| toks.get(n);
        match keyword.text.as_str() {
            "function" => {
                let n = if toks.get(k + 1).is_some_and(|t| t.punct("*")) { k + 2 } else { k + 1 };
                if let Some(name) = name_at(n) {
                    self.declare(name, false, "function", exported);
                }
            }
            "class" | "interface" | "enum" | "namespace" | "module" | "type" => {
                if let Some(name) = name_at(k + 1) {
                    self.declare(name, false, kind_word(&keyword.text), exported);
                }
            }
            "const" if toks.get(k + 1).is_some_and(|t| t.word("enum")) => {
                if let Some(name) = name_at(k + 2) {
                    self.declare(name, false, "enum", exported);
                }
            }
            "const" | "let" | "var" => {
                let kind = match keyword.text.as_str() {
                    "const" => "const",
                    "let" => "let",
                    _ => "var",
                };
                self.bindings(toks, k + 1, kind, exported);
            }
            _ => {}
        }
        k + 1
    }

    /// The names a `const a = 1, { b, c: d } = e` declares, from `toks[k]`: the declarators are split at commas
    /// of the statement's own depth, a pattern gives the names it binds (renames included). What cannot be
    /// told is not guessed. A pattern that is not understood, or a declarator that holds a `<` and is followed
    /// by a comma (a generic or a comparison, which the lexer does not tell apart), leaves the names after it
    /// unknown, and an export that is cut short that way sets `unparsed`.
    fn bindings(&mut self, toks: &[Tok], mut k: usize, kind: &'static str, exported: bool) {
        let Some(base) = toks.get(k).map(|t| t.depth) else { return };
        let stop = |this: &mut Self| {
            if exported {
                this.unparsed = true;
            }
        };
        loop {
            match toks.get(k) {
                Some(t) if t.kind == Kind::Ident => {
                    self.declare(t, false, kind, exported);
                    k += 1;
                }
                Some(t) if t.punct("{") || t.punct("[") => match pattern(toks, k) {
                    Some((names, next)) => {
                        for name in names {
                            self.declare(name, false, kind, exported);
                        }
                        k = next;
                    }
                    None => return stop(self),
                },
                _ => return,
            }
            // On to the next binding after a comma; a semicolon, or a statement on a later line, ends the list.
            let mut line = toks[k - 1].line;
            let mut ambiguous = false;
            loop {
                match toks.get(k) {
                    None => return,
                    Some(t) if t.depth == base && t.punct(";") => return,
                    Some(t) if t.depth == base && t.punct(",") => {
                        if ambiguous {
                            return stop(self);
                        }
                        k += 1;
                        break;
                    }
                    Some(t)
                        if t.depth == base
                            && t.line > line
                            && t.kind == Kind::Ident
                            && STATEMENT_WORDS.contains(&t.text.as_str()) =>
                    {
                        return;
                    }
                    Some(t) => {
                        ambiguous |= t.depth == base && t.punct("<");
                        line = t.line;
                        k += 1;
                    }
                }
            }
        }
    }

    /// `toks[i]` is a top-level `import`.
    fn import_statement(&mut self, toks: &[Tok], i: usize) {
        let line = toks[i].line;
        let mut j = i + 1;
        let Some(first) = toks.get(j) else { return };
        // `import(...)`, `import.meta` and `import "side-effect"` bind nothing.
        if first.punct("(") || first.punct(".") {
            return;
        }
        // `import "side-effect"` binds nothing, but it is a statement that imports the module.
        if first.kind == Kind::Str {
            let names = Vec::new();
            self.imports.push(Import {
                line,
                spec: first.text.clone(),
                has_default: false,
                default_local: None,
                names,
            });
            return;
        }
        if first.word("type") && toks.get(j + 1).is_some_and(|t| !t.word("from") && !t.punct(",")) {
            j += 1;
        }
        let start = j;
        // The bindings run up to `from "spec"`; `import x = require()` and anything else is not this form.
        let mut from_at = None;
        while let Some(t) = toks.get(j) {
            if t.depth == 0 && (t.punct(";") || t.punct("=")) {
                return;
            }
            if t.depth == 0 && t.word("from") && toks.get(j + 1).is_some_and(|n| n.kind == Kind::Str) {
                from_at = Some(j);
                break;
            }
            j += 1;
        }
        let Some(from_at) = from_at else { return };
        let spec = toks[from_at + 1].text.clone();
        let bindings = &toks[start..from_at];
        let default_local = bindings.first().filter(|t| t.kind == Kind::Ident).map(|t| t.text.clone());
        let has_default = default_local.is_some();
        if bindings.iter().any(|t| t.depth == toks[start].depth && t.punct("*")) {
            self.whole_module.push((spec.clone(), line));
        }
        let names = bindings
            .iter()
            .position(|t| t.punct("{"))
            .map(|open| name_list(toks, start + open).0)
            .unwrap_or_default();
        self.imports.push(Import { line, spec, has_default, default_local, names });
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

/// The kind a declaration keyword names.
fn kind_word(word: &str) -> &'static str {
    match word {
        "function" => "function",
        "class" => "class",
        "interface" => "interface",
        "enum" => "enum",
        "type" => "type",
        _ => "namespace",
    }
}

/// The tokens that a destructuring pattern at `toks[open]` binds, and the index after it. `None` when it is
/// not understood (a computed key, a token that has no place there).
fn pattern(toks: &[Tok], open: usize) -> Option<(Vec<&Tok>, usize)> {
    // A binding target: a name or a nested pattern.
    fn target<'a>(toks: &'a [Tok], k: &mut usize, names: &mut Vec<&'a Tok>) -> Option<()> {
        let t = toks.get(*k)?;
        if t.kind == Kind::Ident {
            names.push(t);
            *k += 1;
        } else if t.punct("{") || t.punct("[") {
            let (inner, next) = pattern(toks, *k)?;
            names.extend(inner);
            *k = next;
        } else {
            return None;
        }
        Some(())
    }
    let depth = toks[open].depth;
    let object = toks[open].punct("{");
    let close = if object { "}" } else { "]" };
    let mut names: Vec<&Tok> = Vec::new();
    let mut k = open + 1;
    loop {
        let t = toks.get(k)?;
        if t.depth == depth && t.punct(close) {
            return Some((names, k + 1));
        }
        if t.depth == depth + 1 && t.punct(",") {
            // A hole of an array pattern.
            if object {
                return None;
            }
            k += 1;
            continue;
        }
        if t.punct(".") {
            while toks.get(k)?.punct(".") {
                k += 1;
            }
            target(toks, &mut k, &mut names)?;
        } else if object {
            let key = t;
            k += 1;
            if toks.get(k)?.punct(":") {
                if !matches!(key.kind, Kind::Ident | Kind::Str | Kind::Other) {
                    return None;
                }
                k += 1;
                target(toks, &mut k, &mut names)?;
            } else if key.kind == Kind::Ident {
                names.push(key);
            } else {
                return None;
            }
        } else {
            target(toks, &mut k, &mut names)?;
        }
        if toks.get(k)?.punct("=") {
            k += 1;
            while let Some(t) = toks.get(k) {
                if (t.depth == depth + 1 && t.punct(",")) || (t.depth == depth && t.punct(close)) {
                    break;
                }
                k += 1;
            }
        }
        let separator = toks.get(k)?;
        if separator.depth == depth + 1 && separator.punct(",") {
            k += 1;
        } else if !(separator.depth == depth && separator.punct(close)) {
            return None;
        }
    }
}

/// The `{ a, b as c }` list that opens at `toks[open]`: its `(name, exported name)` pairs, and the index
/// after the closing brace.
fn name_list(toks: &[Tok], open: usize) -> (Vec<(String, String)>, usize) {
    let depth = toks[open].depth;
    let mut names = Vec::new();
    let mut words: Vec<&str> = Vec::new();
    let mut end = toks.len();
    for (k, t) in toks.iter().enumerate().skip(open + 1) {
        let closes = t.punct("}") && t.depth == depth;
        if closes || (t.depth == depth + 1 && t.punct(",")) {
            push_name(&mut words, &mut names);
            if closes {
                end = k + 1;
                break;
            }
        } else if matches!(t.kind, Kind::Ident | Kind::Str) {
            words.push(&t.text);
        }
    }
    (names, end)
}

/// One item of a list: `a`, `a as b`, `type a`, `type a as b`.
fn push_name(words: &mut Vec<&str>, names: &mut Vec<(String, String)>) {
    if words.len() >= 2 && words[0] == "type" && words[1] != "as" {
        words.remove(0);
    }
    if let Some(&imported) = words.first() {
        let exported = if words.len() >= 3 && words[1] == "as" { words[2] } else { imported };
        names.push((imported.to_owned(), exported.to_owned()));
    }
    words.clear();
}

/// The specifier of `from "spec"` at `toks[at]`.
fn from_spec(toks: &[Tok], at: usize) -> Option<String> {
    let from = toks.get(at)?;
    let spec = toks.get(at + 1)?;
    (from.word("from") && spec.kind == Kind::Str).then(|| spec.text.clone())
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
    use super::*;

    fn parse(text: &str) -> Source {
        Source::parse(text, false)
    }

    fn specs(list: &[(String, u32)]) -> Vec<&str> {
        list.iter().map(|(spec, _)| spec.as_str()).collect()
    }

    #[test]
    fn reads_export_forms() {
        let src = parse(
            "import * as ns from \"./a\";\nconst r = require('./b');\nexport function f() {}\nexport {\n  g as h,\n  type T,\n} from \"./c\";\nexport { local as shown };\nexport * from './d';\nexport default thing;\nexports.x = 1;\n",
        );
        assert_eq!(src.exported_as("f").into_iter().collect::<Vec<_>>(), ["f"]);
        assert_eq!(specs(&src.whole_module), ["./a", "./b"]);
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
            "import * as one\n  from \"./one\"\nimport def, * as two from './two'\nimport three, { a as b, default as c } from \"./three\"\nconst four = require (\"./four\")\nimport type { T } from \"./five\"\nimport \"./side\"\nconst lazy = import(\"./lazy\")\n",
        );
        assert_eq!(specs(&src.whole_module), ["./one", "./two", "./four"]);
        let three = src.imports.iter().find(|i| i.spec == "./three").unwrap();
        assert!(three.has_default && three.imports_default());
        assert_eq!(three.names, [("a".into(), "b".into()), ("default".into(), "c".into())]);
        assert!(src.imports.iter().find(|i| i.spec == "./two").unwrap().has_default);
        assert!(!src.imports.iter().find(|i| i.spec == "./five").unwrap().imports_default());
        let side = src.imports.iter().find(|i| i.spec == "./side").unwrap();
        assert!(side.names.is_empty() && !side.imports_default(), "a side-effect import binds nothing");
        assert_eq!(side.line, 7);
        assert!(src.imports.iter().all(|i| i.spec != "./lazy"));
        assert_eq!(src.dynamic, [("./lazy".to_owned(), 8)]);
    }

    #[test]
    fn a_literal_call_with_more_arguments_is_still_a_module_use() {
        let src =
            parse("import(\"./a\", {})\nimport(\"./b\",)\nrequire(\"./c\",)\nrequire(name)\nimport(`./d`)\n");
        assert_eq!(specs(&src.dynamic), ["./a", "./b"]);
        assert_eq!(specs(&src.whole_module), ["./c"]);
    }

    #[test]
    fn text_in_comments_strings_templates_and_regexes_is_not_code() {
        let src = parse(
            "function f() {}\nconst t = `\nexport { f }\nimport * as x from \"./x\"\n${require(\"./inner\")}`\n/*\nexport { f }\n*/\n// export { f }\nconst s = 'export { f }'\nconst r = /export { f }/g\nexport const kept = 1\nconst d = a / b / c\nexport { g } from \"./g\"\n",
        );
        assert!(src.exported_as("f").is_empty());
        assert_eq!(src.exported_as("kept").len(), 1);
        assert_eq!(specs(&src.whole_module), ["./inner"]);
        assert_eq!(src.reexports.len(), 1);
        assert_eq!(src.reexports[0].line, 14);
    }

    #[test]
    fn an_export_statement_in_a_template_interpolation_is_not_top_level() {
        let src = parse("const t = `${ export const x = 1 }`\n");
        assert!(src.exported_as("x").is_empty());
    }

    #[test]
    fn export_default_with_a_trailing_comment_is_an_alias() {
        let src = parse("function F() {}\nexport default F // the one\n");
        assert_eq!(src.exported_as("F").into_iter().collect::<Vec<_>>(), ["default"]);
        let call = parse("export default make(1)\n");
        assert!(call.exported_as("make").is_empty());
    }

    #[test]
    fn a_comment_inside_a_name_list_does_not_end_it() {
        let src = parse("export {\n  alpha,\n  /* c */\n  beta,\n} from \"./lib\"\n");
        assert_eq!(
            src.reexports[0].names,
            [("alpha".into(), "alpha".into()), ("beta".into(), "beta".into())]
        );
    }

    #[test]
    fn exports_belong_to_the_declared_name_not_to_the_line() {
        let src = parse(
            "function priv() {} export function foo() { return 1 }\nfunction p2() {} export default function make() {}\nexport const a = 1, { b, c: d } = o\nexport async function* gen() {}\nexport declare abstract class K {}\nexport enum E {}\nexport type T<X> = X\nexport const enum CE {}\nexport namespace N.M {}\nlet z = 1\nexport default class {}\n",
        );
        assert_eq!(src.exported_as("foo").into_iter().collect::<Vec<_>>(), ["foo"]);
        assert!(src.exported_as("priv").is_empty() && src.exported_as("p2").is_empty());
        assert_eq!(src.exported_as("make").into_iter().collect::<Vec<_>>(), ["default"]);
        for name in ["a", "b", "d", "gen", "K", "E", "T", "CE", "N"] {
            assert_eq!(src.exported_as(name).len(), 1, "{name}");
        }
        assert!(src.exported_as("z").is_empty(), "a list without a semicolon ends at the next statement");
    }

    #[test]
    fn every_plain_binding_of_an_export_is_listed_with_its_line() {
        let src = parse(
            "export const a=1, b=41\nexport function p() {} export function q() {}\nexport const { x, y: z } = o\nexport default function make() {}\n",
        );
        let listed: Vec<(String, u32)> =
            src.declared_exports().into_iter().map(|d| (d.name, d.line)).collect();
        let expected = [("a", 1), ("b", 1), ("p", 2), ("q", 2), ("x", 3), ("z", 3), ("make", 4)];
        assert_eq!(
            listed,
            expected.map(|(n, l)| (n.to_owned(), l)),
            "a pattern lists the names it binds, not its keys"
        );
    }

    fn export_names(src: &Source) -> Vec<String> {
        src.declared_exports().into_iter().map(|d| d.name).collect()
    }

    #[test]
    fn destructuring_gives_the_bound_names_and_not_the_keys() {
        let src = parse("const x = 99\nexport const { x: actual, p, q = 1, r: { s }, ...rest } = o\nexport const [a, , b = 2, ...c] = arr\n");
        assert_eq!(export_names(&src), ["actual", "p", "q", "s", "rest", "a", "b", "c"]);
        assert!(src.exported_as("x").is_empty(), "the private x is not exported");
        assert!(!src.unparsed);
        assert!(parse("export const { [k]: v } = o").unparsed, "a computed key is not understood");
    }

    #[test]
    fn declarators_split_at_depth_zero_and_ambiguity_is_disclosed() {
        let src = parse("export const items = new Map<string, number>()\n");
        assert_eq!(export_names(&src), ["items"], "no export `number`");
        assert!(src.unparsed);
        let src = parse("export const f = (a, b) => [a, b], g: Map<string, number> = m, h = 2\n");
        assert_eq!(export_names(&src), ["f", "g"], "stops at the generic it cannot tell from a comparison");
        assert!(src.unparsed);
        let src = parse("export const a = 1, b = [1, 2], c = f(1, 2)\nexport const d = 4\n");
        assert_eq!(export_names(&src), ["a", "b", "c", "d"]);
        assert!(!src.unparsed);
    }

    #[test]
    fn an_export_clause_names_declarations_of_any_statement_and_real_kinds() {
        let src = parse("const a = 1, b = 41\nexport { a, b as c }\nlet l = 1\nclass K {}\ninterface I {}\ntype T = 1\nenum E {}\nfunction fn() {}\nvar v\nexport { l, K, I, T, E, fn, v }\n");
        let listed: Vec<(String, u32, &str)> =
            src.declared_exports().into_iter().map(|d| (d.name, d.line, d.kind)).collect();
        let expected = [
            ("a", 1, "const"),
            ("b", 1, "const"),
            ("l", 3, "let"),
            ("K", 4, "class"),
            ("I", 5, "interface"),
            ("T", 6, "type"),
            ("E", 7, "enum"),
            ("fn", 8, "function"),
            ("v", 9, "var"),
        ];
        assert_eq!(listed, expected.map(|(n, l, k)| (n.to_owned(), l, k)));
        assert!(!src.unparsed);
        assert!(parse("export { nowhere }").unparsed, "a name that nothing declares or imports");
        assert!(!parse("import { a } from \"./a\"\nexport { a }").unparsed);
    }

    #[test]
    fn commonjs_by_alias_or_computed_member_but_not_a_bound_parameter() {
        for text in [
            "const m = module\nm.exports = { foo }",
            "module[key] = 1",
            "exports[key] = 1",
            "const e = exports",
        ] {
            assert!(parse(text).commonjs, "{text}");
        }
        assert!(!parse("export const answer = 1\nexport function load(module) { return module }").commonjs);
        assert!(parse("export const x = 1\nmodule.exports.y = 2").commonjs, "a free `module` is CommonJS");
    }

    #[test]
    fn very_many_declarators_are_read_in_linear_time() {
        let start = std::time::Instant::now();
        let list: Vec<String> = (0..80_000).map(|i| format!("a{i} = {i}")).collect();
        let src = parse(&format!("export const {}\n", list.join(", ")));
        assert_eq!(src.declared_exports().len(), 80_000);
        assert_eq!(src.exported_as("a79999").len(), 1);
        assert!(start.elapsed() < std::time::Duration::from_secs(3), "{:?}", start.elapsed());
    }

    #[test]
    fn explicit_exports_name_what_shadows_a_star() {
        let src = parse("export * from \"./a\"\nexport { x } from \"./b\"\nexport const y = 1\nexport { z as w }\nexport * as ns from \"./c\"\n");
        let names: Vec<_> = src.explicit_exports().into_iter().collect();
        assert_eq!(names, ["ns", "w", "x", "y"]);
    }

    #[test]
    fn commonjs_is_found_in_every_form() {
        for text in [
            "module.exports = foo",
            "exports.foo = foo",
            "export = foo",
            "module[\"exports\"] = foo",
            "if (x) { exports.foo = 1 }",
            "if (x) module.exports.foo = 1",
            "Object.assign(exports, { foo })",
            "Object.defineProperty(exports, \"foo\", { value: 1 })",
            "const e = exports\ne.foo = 1",
            "__exportStar(require(\"./a\"), exports)",
            "Object.defineProperty(module, \"exports\", { value: foo })",
            "Object.assign(module, { exports: foo })",
        ] {
            assert!(parse(text).commonjs, "{text}");
        }
        assert!(!parse("const a = b.exports.c\nexport const x = 1").commonjs);
        assert!(!parse("declare module \"m\" { export const y: number }\nexport const x = 1").commonjs);
        assert!(!parse("export const x = 1\nexport function f(module: number) { return module }").commonjs);
    }

    #[test]
    fn mentions_are_raw_words() {
        let src = parse("// foo is here\nconst a = 1\nconst b = \"odd name\"\n/* bar */\n");
        assert_eq!(src.first_mention("foo"), Some(1));
        assert_eq!(src.first_mention("bar"), Some(4));
        assert_eq!(src.first_mention("odd name"), Some(3));
        assert_eq!(src.first_mention("missing"), None);
    }

    #[test]
    fn an_apostrophe_in_jsx_text_does_not_start_a_string() {
        let src =
            Source::parse("const page = () => (<div>It's me</div>);\nimport chosen from \"./lib\"\n", true);
        assert_eq!(src.imports.len(), 1);
        assert!(src.imports[0].has_default);
        let tsx = Source::parse(
            "export const a = <A b=\"x'y\" c={f(\"}\")} {...rest}>text {n} <B/> it's</A>;\nexport const b = <>it's</>;\nimport d from \"./d\"\n",
            true,
        );
        assert_eq!(tsx.imports.len(), 1);
        assert_eq!(tsx.exported_as("a").len() + tsx.exported_as("b").len(), 2);
        // Components and expressions in JSX are uses.
        assert!(Source::parse("const x = <Widget onClick={() => require(\"./w\")} />\n", true)
            .whole_module
            .iter()
            .any(|(s, _)| s == "./w"));
    }

    #[test]
    fn jsx_text_that_looks_like_a_statement_is_not_one() {
        let src = Source::parse("export const story = <p>\nexport * from \"./lib\"\n</p>\n", true);
        assert!(src.reexports.is_empty());
        assert_eq!(src.exported_as("story").len(), 1);
    }

    #[test]
    fn a_generic_arrow_and_comparisons_are_not_jsx() {
        let src = Source::parse(
            "const f = <T extends X>(x: T) => x\nconst c = a < b\nif (a <b) {}\nimport d from \"./d\"\n",
            true,
        );
        assert_eq!(src.imports.len(), 1);
        // A `.ts` file never reads JSX: this is a type assertion.
        let ts = parse("const e = <Foo>bar\nimport d from \"./d\"\n");
        assert_eq!(ts.imports.len(), 1);
    }

    #[test]
    fn a_regex_with_quotes_after_await_or_in_an_interpolation_is_a_regex() {
        let src =
            parse("async function f(){return await /['\"]/.test(\"ok\")}\nexport {foo} from \"./lib\"\n");
        assert_eq!(src.reexports.len(), 1);
        let tpl = parse("const t = `${/['\"]/.test(\"ok\")}`\nexport {foo} from \"./lib\"\n");
        assert_eq!(tpl.reexports.len(), 1);
    }

    #[test]
    fn deep_nesting_does_not_overflow_the_stack() {
        let n = 200_000;
        let templates = format!("const t = {}1{}\nimport a from \"./a\"\n", "`${".repeat(n), "}`".repeat(n));
        assert_eq!(parse(&templates).imports.len(), 1);
        let elements =
            format!("const t = {}x{}\nimport a from \"./a\"\n", "<a>{".repeat(n), "}</a>".repeat(n));
        assert_eq!(Source::parse(&elements, true).imports.len(), 1);
        for open in ["(", "[", "{", "<a>", "`${", "<a b={", "/*"] {
            let _ = Source::parse(&open.repeat(100_000), true);
        }
    }

    #[test]
    fn unterminated_and_random_text_ends() {
        for text in [
            "`${",
            "`",
            "'",
            "\"",
            "/*",
            "/",
            "<a",
            "<a b=\"",
            "<a b={",
            "<>",
            "export {",
            "export default",
            "import {",
            "import x from",
            "const a = `${`${`${",
            "export const a = 1,",
            "<a>{<b>{",
        ] {
            let _ = Source::parse(text, true);
            let _ = Source::parse(text, false);
        }
        // A fixed pseudo-random mix of the pieces that open and close constructs.
        let pieces = [
            "`",
            "${",
            "}",
            "'",
            "\"",
            "/",
            "*",
            "<",
            ">",
            "</",
            "/>",
            "(",
            ")",
            "{",
            "[",
            "]",
            "\n",
            "export ",
            "import ",
            "from ",
            "x ",
            "= ",
            "\\",
            "default ",
            "const ",
            "{a, b as c}",
            " as ",
            ",",
            ";",
            "return ",
            "await ",
            "=>",
            "//",
            "/*",
            "*/",
        ];
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        for _ in 0..3000 {
            let mut text = String::new();
            for _ in 0..(seed % 120) {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                text.push_str(pieces[(seed >> 33) as usize % pieces.len()]);
            }
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let _ = Source::parse(&text, seed & 1 == 0);
        }
    }

    #[test]
    fn lookahead_is_bounded() {
        // `<a {` and `/x` repeated would make an unbounded lookahead quadratic.
        let text = "x = <a {\n".repeat(200_000) + &"y = /x\n".repeat(200_000);
        let started = std::time::Instant::now();
        let _ = Source::parse(&text, true);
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
        assert!(has_jsx("a.TSX") && !has_jsx("a.ts"));
    }
}
