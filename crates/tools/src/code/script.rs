//! What the code graph does not say about TypeScript and JavaScript, read off the source: whether a
//! declaration is exported, which names a barrel re-exports, and which files import another as a whole
//! module. Text scanning, not a parser: a line is an `export` statement when it starts with
//! the keyword, so a block comment that spells one on its own line is read as code.

use std::collections::BTreeSet;

const EXTENSIONS: [&str; 8] = ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];

pub fn is_script(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, ext)| EXTENSIONS.contains(&ext))
}

/// One `export ... ;` statement that names other things than its own declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportClause {
    pub line: u32,
    /// `export * from` and `export * as ns from`: everything the module exports (the second form
    /// is read as the first, which only errs towards "used").
    pub star: bool,
    /// `(name in the source module, name exported)`, for `{ a, b as c }`.
    pub names: Vec<(String, String)>,
    /// The module specifier of `export ... from "spec"`; `None` for `export { a }` of a local.
    pub from: Option<String>,
}

#[derive(Debug, Default)]
pub struct Source {
    /// Lines that start with `export `: the declaration there is exported (under its own name, and
    /// under `default` for `export default`).
    exported_lines: BTreeSet<u32>,
    default_lines: BTreeSet<u32>,
    pub clauses: Vec<ExportClause>,
    /// Specifiers imported as a whole module: `import * as ns from "spec"`, `require("spec")`.
    pub whole_module: Vec<String>,
    /// `module.exports` or `exports.x =`: exports the scan cannot enumerate.
    pub commonjs: bool,
}

impl Source {
    pub fn parse(text: &str) -> Self {
        let mut out = Self::default();
        let mut offset = 0;
        for (index, line) in text.split('\n').enumerate() {
            let number = u32::try_from(index + 1).unwrap_or(u32::MAX);
            let trimmed = line.trim_start_matches([' ', '\t']);
            if let Some(rest) = keyword(trimmed, "export") {
                out.export_statement(number, rest, &text[offset + (line.len() - rest.len())..]);
            } else if let Some(rest) = keyword(trimmed, "import") {
                if let Some(spec) = namespace_import(rest) {
                    out.whole_module.push(spec);
                }
            }
            if trimmed.starts_with("exports.") || trimmed.starts_with("module.exports") {
                out.commonjs = true;
            }
            offset += line.len() + 1;
        }
        out.require_calls(text);
        out
    }

    /// `rest` is what follows `export` on its line; `from_here` the text from there to the end of the
    /// file, for a `{ ... }` list that spans lines.
    fn export_statement(&mut self, line: u32, rest: &str, from_here: &str) {
        let rest = rest.trim_start();
        let decl = |me: &mut Self| {
            me.exported_lines.insert(line);
        };
        if let Some(after) = keyword(rest, "default") {
            decl(self);
            self.default_lines.insert(line);
            // `export default name;` exports a declaration made elsewhere.
            let name: String = after.trim_start().chars().take_while(|c| is_ident(*c)).collect();
            let tail = after.trim_start()[name.len()..].trim();
            if !name.is_empty()
                && (tail.is_empty() || tail == ";")
                && !["function", "class", "async", "abstract", "interface", "enum"].contains(&name.as_str())
            {
                self.clauses.push(ExportClause {
                    line,
                    star: false,
                    names: vec![(name, "default".into())],
                    from: None,
                });
            }
            return;
        }
        let rest = keyword(rest, "type").map_or(rest, str::trim_start);
        if let Some(after) = rest.strip_prefix('*') {
            let after = after.trim_start();
            let after = keyword(after, "as").map_or(after, |a| a.trim_start().trim_start_matches(is_ident));
            if let Some(spec) = from_spec(after) {
                self.clauses.push(ExportClause { line, star: true, names: Vec::new(), from: Some(spec) });
            }
        } else if rest.starts_with('{') {
            // The list starts at the `{` of this line; `from_here` starts at the keyword.
            let list_start = from_here.find('{').unwrap_or(0);
            let Some(close) = from_here[list_start..].find('}') else { return };
            let names = from_here[list_start + 1..list_start + close]
                .split(',')
                .filter_map(|item| {
                    let item = item.trim();
                    let item = keyword(item, "type").map_or(item, str::trim_start);
                    let mut words = item.split_whitespace();
                    let imported = words.next()?.to_owned();
                    let exported = match (words.next(), words.next()) {
                        (Some("as"), Some(name)) => name.to_owned(),
                        _ => imported.clone(),
                    };
                    Some((imported, exported))
                })
                .collect();
            let from = from_spec(from_here[list_start + close + 1..].trim_start());
            self.clauses.push(ExportClause { line, star: false, names, from });
        } else {
            decl(self);
        }
    }

    fn require_calls(&mut self, text: &str) {
        let mut rest = text;
        while let Some(at) = rest.find("require(") {
            let after = &rest[at + "require(".len()..];
            if let Some(spec) = quoted(after.trim_start()) {
                self.whole_module.push(spec);
            }
            rest = after;
        }
    }

    /// True when the declaration starting on `line` carries an `export` keyword.
    pub fn exports_line(&self, line: u32) -> bool {
        self.exported_lines.contains(&line)
    }

    pub fn is_default_line(&self, line: u32) -> bool {
        self.default_lines.contains(&line)
    }

    /// Names a local declaration is exported under by `export { local as name }` lists.
    pub fn local_aliases<'a>(&'a self, local: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.clauses
            .iter()
            .filter(|c| c.from.is_none())
            .flat_map(|c| c.names.iter())
            .filter(move |(imported, _)| imported == local)
            .map(|(_, exported)| exported.as_str())
    }
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// `rest` after `word` when the text starts with it as a whole word.
fn keyword<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(word)?;
    match rest.chars().next() {
        Some(c) if is_ident(c) => None,
        _ => Some(rest),
    }
}

/// `"spec"` or `'spec'` at the start of `text`.
fn quoted(text: &str) -> Option<String> {
    let quote = text.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let body = &text[1..];
    Some(body[..body.find(quote)?].to_owned())
}

/// The specifier of `from "spec"` at the start of `text`.
fn from_spec(text: &str) -> Option<String> {
    quoted(keyword(text, "from")?.trim_start())
}

/// `* as ns from "spec"` after `import`.
fn namespace_import(rest: &str) -> Option<String> {
    let rest = rest.trim_start();
    let rest = keyword(rest, "type").map_or(rest, str::trim_start);
    let rest = rest.strip_prefix('*')?.trim_start();
    let rest = keyword(rest, "as")?.trim_start().trim_start_matches(is_ident);
    from_spec(rest.trim_start())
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
        let from_c = src.clauses.iter().find(|c| c.from.as_deref() == Some("./c")).unwrap();
        assert_eq!(from_c.names, [("g".into(), "h".into()), ("T".into(), "T".into())]);
        assert_eq!(src.local_aliases("local").collect::<Vec<_>>(), ["shown"]);
        assert!(src.clauses.iter().any(|c| c.star && c.from.as_deref() == Some("./d")));
        assert_eq!(src.local_aliases("thing").collect::<Vec<_>>(), ["default"]);
        assert!(!src.exports_line(1));
    }

    #[test]
    fn module_keys_agree_across_extensions_and_index() {
        assert_eq!(module_key("src/a/b.ts", "../c.js"), Some("src/c".into()));
        assert_eq!(module_key("src/a.ts", "./dir"), Some("src/dir".into()));
        assert_eq!(file_key("src/dir/index.ts"), "src/dir");
        assert_eq!(module_key("a.ts", "pkg"), None);
    }
}
