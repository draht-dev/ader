//! Every word that ader writes or parses as structure is either shorter than a credential can be
//! or listed in `PROTOCOL_WORDS`. The test reads the sources: a new long identifier-shaped string
//! literal fails here until it is listed (or is recognised as not being structure).
//!
//! The sources are parsed as Rust (`syn`), so comments, raw strings, char literals and attributes
//! cannot confuse the scan, and code under `#[cfg(test)]` (a module, inline or in its own file,
//! a function, an import) is left out without hiding the item after it. String literals inside
//! macro calls (`json!`, `format!`) are found in the macro's tokens.

use std::fs;
use std::path::{Path, PathBuf};

use ader_credentials::{MIN_CREDENTIAL_BYTES, PROTOCOL_WORDS};
use proc_macro2::{TokenStream, TokenTree};
use syn::visit::{self, Visit};
use syn::{Attribute, ImplItemConst, ImplItemFn, ItemConst, ItemEnum, ItemFn, ItemImpl, ItemMod, ItemStatic};
use syn::{ItemStruct, ItemTrait, ItemType, ItemUse, LitStr, Macro};

/// Identifier-shaped literals, dotted ones (`reasoning.encrypted`) too; names of environment
/// variables (all capitals) are not structure.
fn is_identifier_shaped(s: &str) -> bool {
    s.len() >= MIN_CREDENTIAL_BYTES
        && s.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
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

fn is_cfg_test(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("cfg") && a.meta.require_list().is_ok_and(|list| list.tokens.to_string() == "test")
    })
}

/// The string literals of the code that is not compiled for tests only.
#[derive(Default)]
struct Literals(Vec<String>);

impl Literals {
    fn tokens(&mut self, stream: TokenStream) {
        for tree in stream {
            match tree {
                TokenTree::Group(group) => self.tokens(group.stream()),
                TokenTree::Literal(lit) => {
                    if let Ok(s) = syn::parse_str::<LitStr>(&lit.to_string()) {
                        self.0.push(s.value());
                    }
                }
                _ => {}
            }
        }
    }
}

macro_rules! skip_cfg_test {
    ($($method:ident: $visit:path => $node:ty),* $(,)?) => {$(
        fn $method(&mut self, node: &'ast $node) {
            if !is_cfg_test(&node.attrs) {
                $visit(self, node);
            }
        }
    )*};
}

impl<'ast> Visit<'ast> for Literals {
    skip_cfg_test! {
        visit_item_mod: visit::visit_item_mod => ItemMod,
        visit_item_fn: visit::visit_item_fn => ItemFn,
        visit_item_impl: visit::visit_item_impl => ItemImpl,
        visit_item_const: visit::visit_item_const => ItemConst,
        visit_item_static: visit::visit_item_static => ItemStatic,
        visit_item_struct: visit::visit_item_struct => ItemStruct,
        visit_item_enum: visit::visit_item_enum => ItemEnum,
        visit_item_trait: visit::visit_item_trait => ItemTrait,
        visit_item_type: visit::visit_item_type => ItemType,
        visit_item_use: visit::visit_item_use => ItemUse,
        visit_impl_item_fn: visit::visit_impl_item_fn => ImplItemFn,
        visit_impl_item_const: visit::visit_impl_item_const => ImplItemConst,
    }

    // `#[path = "file.rs"]`, `#[doc = "..."]`: names and prose, not words anyone writes or parses.
    fn visit_attribute(&mut self, _: &'ast Attribute) {}

    fn visit_lit_str(&mut self, lit: &'ast LitStr) {
        self.0.push(lit.value());
    }

    fn visit_macro(&mut self, mac: &'ast Macro) {
        self.tokens(mac.tokens.clone());
    }
}

fn literals(code: &str) -> Vec<String> {
    let file = syn::parse_file(code).expect("a source file of the workspace parses");
    let mut found = Literals::default();
    found.visit_file(&file);
    found.0
}

#[test]
fn only_code_that_is_not_for_tests_is_scanned() {
    let code = r##"
        // a comment with { a brace and "a_quoted_comment_word_here"
        #[cfg(test)]
        use x::y;
        const A: &str = "content_block_start";
        const BRACES: &str = "{ not a block";
        const RAW: &str = r#"}} raw_string_with_braces_0123"#;
        const CH: char = '{';
        #[cfg(test)]
        mod tests;
        const B: &str = "after_the_external_module_word";
        #[cfg(test)]
        mod inline_tests {
            fn f() { let _ = "fixture_only_identifier"; }
        }
        const C: &str = "after_the_module_word_here";
        #[cfg(test)]
        fn only_for_tests() -> &'static str { "test_function_only_word" }
        fn production() -> serde_json::Value { json!({"type": "word_inside_a_macro_call"}) }
    "##;
    let found = literals(code);
    for want in [
        "content_block_start",
        "{ not a block",
        "after_the_external_module_word",
        "after_the_module_word_here",
        "word_inside_a_macro_call",
    ] {
        assert!(found.iter().any(|l| l == want), "{want} missing from {found:?}");
    }
    for unwanted in ["fixture_only_identifier", "test_function_only_word", "a_quoted_comment_word_here"] {
        assert!(!found.iter().any(|l| l == unwanted), "{unwanted} found in {found:?}");
    }
}

#[test]
fn every_structural_word_is_short_or_listed() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for name in ["llm", "core", "cli", "hooks", "tools", "engine", "config", "mcp"] {
        sources(&crates.join(name).join("src"), &mut files);
    }
    assert!(files.len() > 20, "the sources were not found");
    let mut missing = std::collections::BTreeSet::new();
    for file in files {
        let text = fs::read_to_string(&file).unwrap();
        for lit in literals(&text) {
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

#[test]
fn the_guide_lists_every_word() {
    let documented: Vec<&str> = include_str!("../../../docs/protocol-words.md")
        .lines()
        .filter_map(|line| line.strip_prefix("- `")?.strip_suffix('`'))
        .collect();
    assert_eq!(documented, PROTOCOL_WORDS);
}
