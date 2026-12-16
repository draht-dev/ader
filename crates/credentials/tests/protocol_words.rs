//! Every word that ader writes or parses as structure is either shorter than a credential can be
//! or listed in `PROTOCOL_WORDS`. The test reads the sources: a new long identifier-shaped string
//! literal fails here until it is listed (or is recognised as not being structure).

use std::fs;
use std::path::{Path, PathBuf};

use ader_credentials::{MIN_CREDENTIAL_BYTES, PROTOCOL_WORDS};

/// Identifier-shaped literals; names of environment variables (all capitals) are not structure.
fn is_identifier_shaped(s: &str) -> bool {
    s.len() >= MIN_CREDENTIAL_BYTES
        && s.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && s.chars().any(|c| c.is_ascii_lowercase())
}

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// `code` without its unit-test modules: a `#[cfg(test)]` that is followed by `mod` ends where the
/// module's braces close. A `#[cfg(test)]` on an import or a function hides nothing but that item,
/// and the code after it is still structure.
fn without_test_modules(code: &str) -> String {
    let lines: Vec<&str> = code.lines().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < lines.len() {
        let is_test_mod = lines[i].trim() == "#[cfg(test)]"
            && lines[i + 1..]
                .iter()
                .map(|l| l.trim())
                .find(|l| !l.is_empty() && !l.starts_with("#["))
                .is_some_and(|l| l.starts_with("mod ") || l.starts_with("pub mod "));
        if !is_test_mod {
            out.push_str(lines[i]);
            out.push('\n');
            i += 1;
            continue;
        }
        let mut depth = 0i32;
        let mut opened = false;
        while i < lines.len() {
            for c in lines[i].chars() {
                match c {
                    '{' => {
                        depth += 1;
                        opened = true;
                    }
                    '}' => depth -= 1,
                    _ => {}
                }
            }
            i += 1;
            if opened && depth <= 0 {
                break;
            }
        }
    }
    out
}

#[test]
fn only_test_modules_are_left_out_of_the_scan() {
    let code = "#[cfg(test)]\nuse x::y;\nconst A: &str = \"content_block_start\";\n#[cfg(test)]\nmod tests {\n    fn f() { let _ = \"fixture_only_identifier\"; }\n}\nconst B: &str = \"after_the_module_word\";\n";
    let kept = without_test_modules(code);
    assert!(kept.contains("content_block_start") && kept.contains("after_the_module_word"));
    assert!(!kept.contains("fixture_only_identifier"));
}

/// The string literals of `code` (ordinary ones; escapes are skipped over).
fn literals(code: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in code.lines() {
        if line.trim_start().starts_with("//") {
            continue;
        }
        let mut chars = line.chars().peekable();
        let mut prev = ' ';
        while let Some(c) = chars.next() {
            if c == '"' && prev != '\\' && prev != '\'' {
                let mut s = String::new();
                let mut closed = false;
                while let Some(d) = chars.next() {
                    match d {
                        '\\' => {
                            chars.next();
                            s.push('\u{1}');
                        }
                        '"' => {
                            closed = true;
                            break;
                        }
                        _ => s.push(d),
                    }
                }
                if closed {
                    out.push(s);
                }
            }
            prev = c;
        }
    }
    out
}

#[test]
fn every_structural_word_is_short_or_listed() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for name in ["llm", "core", "cli", "hooks", "tools", "engine", "config"] {
        sources(&crates.join(name).join("src"), &mut files);
    }
    assert!(files.len() > 20, "the sources were not found");
    let mut missing = std::collections::BTreeSet::new();
    for file in files {
        let text = fs::read_to_string(&file).unwrap();
        // Unit-test modules hold fixtures, not structure.
        let code = without_test_modules(&text);
        for lit in literals(&code) {
            if is_identifier_shaped(&lit) && !PROTOCOL_WORDS.contains(&lit.as_str()) {
                missing.insert(format!("{lit}  ({})", file.file_name().unwrap().to_string_lossy()));
            }
        }
    }
    assert!(missing.is_empty(), "add to PROTOCOL_WORDS (or shorten): {missing:#?}");
}

#[test]
fn the_list_is_sorted_and_free_of_duplicates() {
    let mut sorted = PROTOCOL_WORDS.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted, PROTOCOL_WORDS);
}
