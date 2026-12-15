//! What the code graph does not say about TypeScript and JavaScript, read off the source: whether a
//! declaration is exported, which names a barrel re-exports, and which files import another by its
//! default export or as a whole module.
//!
//! This is a lexer plus a reader of top-level `import` and `export` statements, not a parser. The lexer
//! drops comments and the text of strings, templates and regular expressions, so code that is only
//! spelled inside them is not read, and it keeps line numbers. Statements are read at nesting depth
//! zero only. What it cannot read is not guessed: a regular expression after `}` is taken for a division,
//! and a `require` with an argument that is not a plain string is not seen at all.

use std::collections::BTreeSet;

const EXTENSIONS: [&str; 8] = ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];

pub fn is_script(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, ext)| EXTENSIONS.contains(&ext))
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
    /// `(name in the module, local name)`; `default as x` is the default import.
    pub names: Vec<(String, String)>,
}

impl Import {
    /// Whether this statement binds the module's default export.
    pub fn imports_default(&self) -> bool {
        self.has_default || self.names.iter().any(|(imported, _)| imported == "default")
    }
}

#[derive(Debug, Default)]
pub struct Source {
    /// Lines of top-level `export` declarations: the declaration there is exported (under its own
    /// name, and under `default` for `export default`).
    exported_lines: BTreeSet<u32>,
    default_lines: BTreeSet<u32>,
    /// `export { local as name }` and `export default local`: `(local, exported)`.
    local_exports: Vec<(String, String)>,
    pub reexports: Vec<Reexport>,
    pub imports: Vec<Import>,
    /// Specifiers used as a whole module: `import * as ns from "spec"`, `import def, * as ns`,
    /// `export * as ns from`, `require("spec")`.
    pub whole_module: Vec<String>,
    /// `module.exports`, `exports.x =` or `export =`: exports the scan cannot enumerate.
    pub commonjs: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ident,
    Punct,
    Str,
    /// A number, a template literal or a regular expression: nothing that is read.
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

/// Words after which a `/` starts a regular expression instead of dividing.
const REGEX_AFTER: [&str; 12] =
    ["return", "typeof", "instanceof", "in", "of", "new", "delete", "void", "throw", "case", "do", "else"];

struct Lexer {
    chars: Vec<char>,
    at: usize,
    line: u32,
    depth: u32,
    toks: Vec<Tok>,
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
                Kind::Ident => REGEX_AFTER.contains(&t.text.as_str()),
                Kind::Str | Kind::Other => false,
            },
        }
    }

    /// Reads code until the end, or, inside a template's `${`, until the `}` that closes it.
    fn code(&mut self, in_template: bool) {
        let base = self.depth;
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
                '"' | '\'' => self.string(c),
                '`' => self.template(),
                '}' if in_template && self.depth == base => {
                    self.at += 1;
                    return;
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

    /// A template literal; the code inside `${ }` is read like any other.
    fn template(&mut self) {
        let line = self.line;
        self.at += 1;
        self.push(Kind::Other, String::new(), line);
        while let Some(c) = self.peek(0) {
            match c {
                '`' => {
                    self.at += 1;
                    return;
                }
                '\\' => {
                    if self.peek(1) == Some('\n') {
                        self.line += 1;
                    }
                    self.at += 2;
                }
                '$' if self.peek(1) == Some('{') => {
                    self.at += 2;
                    self.code(true);
                }
                c => {
                    if c == '\n' {
                        self.line += 1;
                    }
                    self.at += 1;
                }
            }
        }
    }

    /// A regular expression literal at `at`; false (nothing consumed) when the line ends first.
    fn regex(&mut self) -> bool {
        let mut end = self.at + 1;
        let mut in_class = false;
        while let Some(&c) = self.chars.get(end) {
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

fn lex(text: &str) -> Vec<Tok> {
    let mut lexer = Lexer { chars: text.chars().collect(), at: 0, line: 1, depth: 0, toks: Vec::new() };
    lexer.code(false);
    lexer.toks
}

impl Source {
    pub fn parse(text: &str) -> Self {
        let toks = lex(text);
        let mut out = Self::default();
        for (i, tok) in toks.iter().enumerate() {
            if tok.kind != Kind::Ident || (i > 0 && toks[i - 1].punct(".")) {
                continue;
            }
            let at = |n: usize| toks.get(i + n);
            match tok.text.as_str() {
                "export" if tok.depth == 0 => out.export_statement(&toks, i),
                "import" if tok.depth == 0 => out.import_statement(&toks, i),
                "require" if at(1).is_some_and(|t| t.punct("(")) => {
                    if let (Some(spec), Some(close)) = (at(2), at(3)) {
                        if spec.kind == Kind::Str && close.punct(")") {
                            out.whole_module.push(spec.text.clone());
                        }
                    }
                }
                "module"
                    if at(1).is_some_and(|t| t.punct(".")) && at(2).is_some_and(|t| t.word("exports")) =>
                {
                    out.commonjs = true;
                }
                "exports" if tok.depth == 0 && at(1).is_some_and(|t| t.punct(".") || t.punct("[")) => {
                    out.commonjs = true;
                }
                _ => {}
            }
        }
        out
    }

    fn mark_declared(&mut self, lines: impl IntoIterator<Item = u32>, default: bool) {
        for line in lines {
            self.exported_lines.insert(line);
            if default {
                self.default_lines.insert(line);
            }
        }
    }

    /// `toks[i]` is a top-level `export`.
    fn export_statement(&mut self, toks: &[Tok], i: usize) {
        let line = toks[i].line;
        let mut j = i + 1;
        let Some(first) = toks.get(j) else { return };
        if first.word("default") {
            let after = toks.get(j + 1);
            self.mark_declared([line, first.line, after.map_or(line, |t| t.line)], true);
            // `export default name` exports a declaration made elsewhere.
            if let Some(name) = after
                .filter(|t| t.kind == Kind::Ident && !DEFAULT_DECLARATION_WORDS.contains(&t.text.as_str()))
            {
                let ends = toks.get(j + 2).is_none_or(|next| next.punct(";") || next.line > name.line);
                if ends {
                    self.local_exports.push((name.text.clone(), "default".into()));
                }
            }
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
            if namespace {
                k += 2;
            }
            if let Some(spec) = from_spec(toks, k) {
                if namespace {
                    self.whole_module.push(spec);
                } else {
                    self.reexports.push(Reexport { line, spec, star: true, names: Vec::new() });
                }
            }
        } else if first.punct("{") {
            let (names, after) = name_list(toks, j);
            match from_spec(toks, after) {
                Some(spec) => self.reexports.push(Reexport { line, spec, star: false, names }),
                None => self.local_exports.extend(names),
            }
        } else {
            self.mark_declared([line, first.line], false);
        }
    }

    /// `toks[i]` is a top-level `import`.
    fn import_statement(&mut self, toks: &[Tok], i: usize) {
        let line = toks[i].line;
        let mut j = i + 1;
        let Some(first) = toks.get(j) else { return };
        // `import(...)`, `import.meta` and `import "side-effect"` bind nothing.
        if first.punct("(") || first.punct(".") || first.kind == Kind::Str {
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
        let has_default = bindings.first().is_some_and(|t| t.kind == Kind::Ident);
        if bindings.iter().any(|t| t.depth == toks[start].depth && t.punct("*")) {
            self.whole_module.push(spec.clone());
        }
        let names = bindings
            .iter()
            .position(|t| t.punct("{"))
            .map(|open| name_list(toks, start + open).0)
            .unwrap_or_default();
        self.imports.push(Import { line, spec, has_default, names });
    }

    /// True when a declaration starting on `line` is exported by a top-level `export`.
    pub fn exports_line(&self, line: u32) -> bool {
        self.exported_lines.contains(&line)
    }

    pub fn is_default_line(&self, line: u32) -> bool {
        self.default_lines.contains(&line)
    }

    /// Names a local declaration is exported under by `export { local as name }` and `export default local`.
    pub fn local_aliases<'a>(&'a self, local: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.local_exports
            .iter()
            .filter(move |(imported, _)| imported == local)
            .map(|(_, exported)| exported.as_str())
    }

    /// Whether the file has a statement that names a module the scan cannot resolve to a file (a package
    /// name or a path alias) and that could take the default export or the whole of one.
    pub fn unresolvable_specifiers(&self) -> bool {
        let bare = |spec: &str| !spec.starts_with('.');
        self.imports.iter().any(|i| bare(&i.spec) && i.imports_default())
            || self.reexports.iter().any(|r| bare(&r.spec))
            || self.whole_module.iter().any(|spec| bare(spec))
    }
}

/// Words after `export default` that start a declaration or an expression, not a name.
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

/// A relative module specifier made comparable: joined to the importing file's directory, `.` and
/// `..` resolved, the extension and a trailing `/index` dropped. `None` for a bare package name.
pub fn module_key(from_file: &str, spec: &str) -> Option<String> {
    if !spec.starts_with('.') {
        return None;
    }
    let mut parts: Vec<&str> = from_file.split('/').collect();
    parts.pop();
    for part in spec.split('/') {
        match part {
            "." | "" => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(strip(&parts.join("/")))
}

/// The key of a file path, comparable with [`module_key`].
pub fn file_key(path: &str) -> String {
    strip(path)
}

fn strip(path: &str) -> String {
    let base = match path.rsplit_once('.') {
        Some((stem, ext)) if EXTENSIONS.contains(&ext) || ext == "json" => stem,
        _ => path,
    };
    base.strip_suffix("/index").unwrap_or(base).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_export_forms() {
        let src = Source::parse(
            "import * as ns from \"./a\";\nconst r = require('./b');\nexport function f() {}\nexport {\n  g as h,\n  type T,\n} from \"./c\";\nexport { local as shown };\nexport * from './d';\nexport default thing;\nexports.x = 1;\n",
        );
        assert!(src.exports_line(3));
        assert_eq!(src.whole_module, ["./a", "./b"]);
        assert!(src.commonjs);
        let from_c = src.reexports.iter().find(|c| c.spec == "./c").unwrap();
        assert_eq!(from_c.names, [("g".into(), "h".into()), ("T".into(), "T".into())]);
        assert_eq!(from_c.line, 4);
        assert_eq!(src.local_aliases("local").collect::<Vec<_>>(), ["shown"]);
        assert!(src.reexports.iter().any(|c| c.star && c.spec == "./d"));
        assert_eq!(src.local_aliases("thing").collect::<Vec<_>>(), ["default"]);
        assert!(!src.exports_line(1));
    }

    #[test]
    fn reads_import_forms_across_lines_and_with_comments() {
        let src = Source::parse(
            "import * as one\n  from \"./one\"\nimport def, * as two from './two'\nimport three, { a as b, default as c } from \"./three\"\nconst four = require (\"./four\")\nimport type { T } from \"./five\"\nimport \"./side\"\nconst lazy = import(\"./lazy\")\n",
        );
        assert_eq!(src.whole_module, ["./one", "./two", "./four"]);
        let three = src.imports.iter().find(|i| i.spec == "./three").unwrap();
        assert!(three.has_default && three.imports_default());
        assert_eq!(three.names, [("a".into(), "b".into()), ("default".into(), "c".into())]);
        assert!(src.imports.iter().find(|i| i.spec == "./two").unwrap().has_default);
        assert!(!src.imports.iter().find(|i| i.spec == "./five").unwrap().imports_default());
        assert!(src.imports.iter().all(|i| i.spec != "./side" && i.spec != "./lazy"));
    }

    #[test]
    fn text_in_comments_strings_templates_and_regexes_is_not_code() {
        let src = Source::parse(
            "function f() {}\nconst t = `\nexport { f }\nimport * as x from \"./x\"\n${require(\"./inner\")}`\n/*\nexport { f }\n*/\n// export { f }\nconst s = 'export { f }'\nconst r = /export { f }/g\nexport const kept = 1\nconst d = a / b / c\nexport { g } from \"./g\"\n",
        );
        assert_eq!(src.local_aliases("f").count(), 0);
        assert!(src.exports_line(12));
        assert_eq!(src.whole_module, ["./inner"]);
        assert_eq!(src.reexports.len(), 1);
        assert_eq!(src.reexports[0].line, 14);
    }

    #[test]
    fn export_default_with_a_trailing_comment_is_an_alias() {
        let src = Source::parse("function F() {}\nexport default F // the one\n");
        assert_eq!(src.local_aliases("F").collect::<Vec<_>>(), ["default"]);
        let call = Source::parse("export default make(1)\n");
        assert_eq!(call.local_aliases("make").count(), 0);
    }

    #[test]
    fn a_comment_inside_a_name_list_does_not_end_it() {
        let src = Source::parse("export {\n  alpha,\n  /* c */\n  beta,\n} from \"./lib\"\n");
        assert_eq!(
            src.reexports[0].names,
            [("alpha".into(), "alpha".into()), ("beta".into(), "beta".into())]
        );
    }

    #[test]
    fn module_keys_agree_across_extensions_and_index() {
        assert_eq!(module_key("src/a/b.ts", "../c.js"), Some("src/c".into()));
        assert_eq!(module_key("src/a.ts", "./dir"), Some("src/dir".into()));
        assert_eq!(file_key("src/dir/index.ts"), "src/dir");
        assert_eq!(module_key("a.ts", "pkg"), None);
    }
}
