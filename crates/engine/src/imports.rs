//! Finds `import` statements and calls in a script that failed to compile, so the error can
//! say what the script may use instead. This is a diagnostic only: it never decides whether a
//! script runs. It lexes enough JavaScript to skip strings, template literals (with nested
//! `${}`), comments and regular expressions, which can all contain the word.

#[derive(Debug, PartialEq)]
enum Tok {
    Word(String),
    Num,
    Str,
    Template,
    Regex,
    Punct(char),
}

fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

fn is_word_start(c: char) -> bool {
    c.is_alphabetic() || matches!(c, '_' | '$')
}

fn is_word_part(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$' | '\u{200c}' | '\u{200d}')
}

/// Words after which `/` starts a regular expression rather than dividing.
const REGEX_AFTER: [&str; 14] = [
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
    "yield",
    "await",
];

/// `closed_control` tells whether a previous `)` closed the head of `if`, `while`, `for` or
/// `with`, after which a statement, and so a regex, can start.
fn regex_allowed(previous: Option<&Tok>, closed_control: bool) -> bool {
    match previous {
        None => true,
        Some(Tok::Word(word)) => REGEX_AFTER.contains(&word.as_str()),
        Some(Tok::Num | Tok::Str | Tok::Template | Tok::Regex) => false,
        // `}` usually ends a block, after which a statement (and so a regex) can start.
        Some(Tok::Punct(')')) => closed_control,
        Some(Tok::Punct(p)) => *p != ']',
    }
}

/// Index after the regular expression starting at `start` (a `/`), or `None` when the line
/// ends first, in which case the `/` was not a regex.
fn regex_end(chars: &[char], start: usize) -> Option<usize> {
    let mut i = start + 1;
    let mut in_class = false;
    while let Some(&c) = chars.get(i) {
        match c {
            c if is_line_terminator(c) => return None,
            '\\' => i += 1,
            '[' => in_class = true,
            ']' => in_class = false,
            '/' if !in_class => {
                i += 1;
                while chars.get(i).is_some_and(|c| is_word_part(*c)) {
                    i += 1;
                }
                return Some(i);
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Index after the string literal starting at `start`. A string ends at its line end too.
fn string_end(chars: &[char], start: usize) -> usize {
    let quote = chars[start];
    let mut i = start + 1;
    while let Some(&c) = chars.get(i) {
        match c {
            '\\' => i += 2,
            c if c == quote => return i + 1,
            c if is_line_terminator(c) => return i,
            _ => i += 1,
        }
    }
    chars.len()
}

/// Reads template text from `i` (just after the backtick or the `}` closing an interpolation).
/// Stops after the closing backtick, or after `${`, which opens an interpolation.
fn template_text(chars: &[char], mut i: usize, braces: &mut Vec<bool>, toks: &mut Vec<Tok>) -> usize {
    while let Some(&c) = chars.get(i) {
        match c {
            '\\' => i += 2,
            '`' => {
                toks.push(Tok::Template);
                return i + 1;
            }
            '$' if chars.get(i + 1) == Some(&'{') => {
                braces.push(true);
                toks.push(Tok::Punct('{'));
                return i + 2;
            }
            _ => i += 1,
        }
    }
    chars.len()
}

fn lex(code: &str) -> Vec<Tok> {
    let chars: Vec<char> = code.chars().collect();
    let mut toks = Vec::new();
    // One entry per open `{`: whether it opened a template interpolation.
    let mut braces: Vec<bool> = Vec::new();
    // One entry per open `(`: whether it opens the head of a control statement.
    let mut parens: Vec<bool> = Vec::new();
    // One entry per open `{`: whether it holds members (object literal, class body), where `if (` is
    // a method name and not a statement.
    let mut members: Vec<bool> = Vec::new();
    // Where the heading of a class that has not opened its body yet began.
    let mut class_heading: Option<usize> = None;
    let mut closed_control = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let before = toks.len();
        let mut closes_control = false;
        if c.is_whitespace() || c == '\u{feff}' {
            i += 1;
        } else if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && !is_line_terminator(chars[i]) {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
        } else if c == '/' && regex_allowed(toks.last(), closed_control) && regex_end(&chars, i).is_some() {
            i = regex_end(&chars, i).unwrap_or(chars.len());
            toks.push(Tok::Regex);
        } else if c == '"' || c == '\'' {
            i = string_end(&chars, i);
            toks.push(Tok::Str);
        } else if c == '`' {
            let open = braces.len();
            i = template_text(&chars, i + 1, &mut braces, &mut toks);
            if braces.len() > open {
                members.push(false);
            }
        } else if is_word_start(c) {
            let start = i;
            while chars.get(i).is_some_and(|c| is_word_part(*c)) {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            if word == "class" && toks.last() != Some(&Tok::Punct('.')) {
                class_heading = Some(toks.len());
            }
            toks.push(Tok::Word(word));
        } else if c.is_ascii_digit() {
            while chars.get(i).is_some_and(|c| is_word_part(*c) || *c == '.') {
                i += 1;
            }
            toks.push(Tok::Num);
        } else if c == '}' && braces.last() == Some(&true) {
            braces.pop();
            members.pop();
            let open = braces.len();
            i = template_text(&chars, i + 1, &mut braces, &mut toks);
            if braces.len() > open {
                members.push(false);
            }
        } else {
            match c {
                '(' => {
                    let control = match toks.as_slice() {
                        [.., Tok::Word(f), Tok::Word(a)] if f == "for" && a == "await" => true,
                        // A property (`o.if(...)`) or method (`{ for() {} }`) is not a statement head.
                        [.., Tok::Punct('.'), Tok::Word(_)] => false,
                        [.., Tok::Word(w)] => {
                            matches!(w.as_str(), "if" | "while" | "for" | "with")
                                && !members.last().copied().unwrap_or(false)
                        }
                        _ => false,
                    };
                    // `class(` is a name, not a heading.
                    if class_heading.is_some_and(|at| at + 1 == toks.len()) {
                        class_heading = None;
                    }
                    parens.push(control);
                }
                ')' => closes_control = parens.pop().unwrap_or(false),
                '{' => {
                    members.push(class_heading.take().is_some() || opens_members(&toks));
                    braces.push(false);
                }
                '}' => {
                    braces.pop();
                    members.pop();
                }
                // A `class` that is a key or a name, not a heading.
                ';' | '=' | ':' => class_heading = None,
                _ => {}
            }
            toks.push(Tok::Punct(c));
            i += 1;
        }
        // Comments and whitespace in between leave the answer as it was.
        if toks.len() != before {
            closed_control = closes_control;
        }
    }
    toks
}

/// Whether a `{` after `toks` opens an object literal rather than a block. Class bodies are found
/// from their heading instead.
fn opens_members(toks: &[Tok]) -> bool {
    match toks {
        [.., Tok::Punct('='), Tok::Punct('>')] => false,
        [.., Tok::Word(word)] => {
            REGEX_AFTER.contains(&word.as_str()) && !matches!(word.as_str(), "else" | "do")
        }
        [.., Tok::Punct(p)] => !matches!(p, ')' | ';' | '{' | '}'),
        _ => false,
    }
}

/// Index of the `)` matching the `(` at `open`.
fn matching_paren(toks: &[Tok], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, tok) in toks.iter().enumerate().skip(open) {
        match tok {
            Tok::Punct('(') => depth += 1,
            Tok::Punct(')') => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether the code has a static `import` declaration or an `import(...)` call: the word as
/// its own token, not a property (`x.import`), key (`{import: 1}`), method (`{import() {}}`),
/// `import.meta`, or text inside a string, template, comment or regex.
pub(crate) fn uses_import(code: &str) -> bool {
    let toks = lex(code);
    toks.iter().enumerate().any(|(i, tok)| {
        if *tok != Tok::Word("import".into()) || (i > 0 && toks[i - 1] == Tok::Punct('.')) {
            return false;
        }
        match toks.get(i + 1) {
            Some(Tok::Word(_) | Tok::Str | Tok::Punct('{' | '*')) => true,
            Some(Tok::Punct('(')) => {
                // `import(...)` followed by a block is a method named import.
                !matching_paren(&toks, i + 1)
                    .is_some_and(|close| toks.get(close + 1) == Some(&Tok::Punct('{')))
            }
            _ => false,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::uses_import;

    #[test]
    fn finds_imports_wherever_a_statement_starts() {
        for code in [
            "import fs from \"node:fs\";",
            "import { readFileSync } from 'node:fs'",
            "text('x'); import fs from 'node:fs';",
            "if (a) { import fs from 'node:fs'; }",
            "text(1)\n  import * as fs from 'fs'",
            "import 'side-effect';",
            "const fs = await import('node:fs');",
            "const pat = /['\"]/; import fs from \"node:fs\";",
            "const pat = /['\"]/;\nimport fs from \"node:fs\";",
            "text(`${a}`); import fs from 'fs'",
            "x = a / b; import fs from 'fs'",
            "// ignored\rimport fs from 'node:fs';",
            "// ignored\u{2028}import fs from 'node:fs';",
            "/* c */ import fs from 'fs'",
            "x = [import('a')]",
            "if (true) /['\"]/.test(\"x\"); import fs from \"node:fs\";",
            "while (a) /* c */ /['\"]/.test(b); import fs from 'fs'",
            "for await (const x of y) /['\"]/.test(x); import fs from 'fs'",
            "text(`${await import('node:fs')}`)",
            "const f = () => { if (true) /'/.test(\"x\"); }; import fs from \"node:fs\";",
            "class A { x = 1; } if (true) /'/.test('x'); import fs from 'fs'",
            "const o = { class: 1 }; if (true) /'/.test('x'); import fs from 'fs'",
            "class A { class = 1; m() { if (a) /'/.test(b); } } import fs from 'fs'",
            "class A { m() { const g = () => { while (a) /'/.test(b); }; } } import fs from 'fs'",
            "class A { get x() { if (a) /'/.test(b); return 1; } set x(v) { for (;;) /'/.test(b); } } import fs from 'fs'",
            "const f = () => ({ if: 1 }); if (a) /'/.test(b); import fs from 'fs'",
            "const o = { m() { if (a) /'/.test(b); } }; import fs from 'fs'",
            "class A extends B.C { if(a) {} } x = a / 2; import fs from 'fs'",
            "o.if(4) / 2; import fs from \"node:fs/promises\";",
            "o . /* c */ while(4) / 2; import fs from 'fs'",
            "x = { for() {} }.for() / 2; import fs from 'fs'",
            "class A { if(a) {} } x = a / 2; import fs from 'fs'",
        ] {
            assert!(uses_import(code), "{code:?}");
        }
    }

    #[test]
    fn ignores_the_word_in_other_roles() {
        for code in [
            "const pat = /import/; let = ;",
            "text('import a from \"b\"')",
            "text(\"import('x')\")",
            "// import a from 'b'\nlet = ;",
            "/* import a from 'b' */ let = ;",
            "text(`import a from 'x'`); let = ;",
            "text(`foo ${`import`}`); let = ;",
            "text(`a ${ {b: 1}.b } import x from 'y'`); let = ;",
            "x.import = ;",
            "x. import = ;",
            "x. /* c */ import = ;",
            "x?.import = ;",
            "const x = {import: 3}; let = ;",
            "const x = {import /* key */: 3}; let = ;",
            "const x = {import() {}}; let = ;",
            "const x = {get import() {}}; let = ;",
            "important: text(1); let = ;",
            "text(import.meta.url)",
            "const r = a / b / import_; let = ;",
            "const r = /[/]import/; let = ;",
            "if (true) /import fs/.test(\"x\"); let = ;",
            "const d = (a) / 2 / import_; let = ;",
            "const f = () => { if (true) /import fs/.test(\"x\"); }; let = ;",
            "class A { class = 1; m() { if (a) /import fs/.test(b); } } let = ;",
            "const o = { class: 1 }; if (true) /import fs/.test('x'); let = ;",
            "const f = () => ({ if: 1 }) / 2 / import_; let = ;",
            "const o = { get if() { return 1; }, set for(v) {} }.if / 2 / import_; let = ;",
            "class A { m() { const g = () => { while (a) /import fs/.test(b); }; } } let = ;",
            "o.if(4) / 2 / import_; let = ;",
            "x = { for() {} }.for() / 2; / import fs/.test(\"x\"); let = ;",
            "class A { if(a) {} } x = a / 2; / import fs/.test(b); let = ;",
        ] {
            assert!(!uses_import(code), "{code:?}");
        }
    }
}
