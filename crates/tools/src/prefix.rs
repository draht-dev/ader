//! The TypeScript declarations in the cached prompt prefix.

use std::collections::{BTreeMap, BTreeSet};

use crate::catalog::ToolCatalog;
use crate::render::{signature, Detail};

const CHARS_PER_TOKEN: usize = 4;
const INDENT: usize = 2;
/// `declare const tools: {` and `};` with their newlines.
const WRAPPER_CHARS: usize = "declare const tools: {\n};\n".len();
/// A namespace with more omitted tools than this is listed as `<namespace>.* (<n> tools)`.
const MAX_INDEXED_NAMES: usize = 12;

#[derive(Default)]
struct Node<'a> {
    members: Vec<&'a str>,
    children: BTreeMap<&'a str, Node<'a>>,
}

impl Node<'_> {
    fn is_empty(&self) -> bool {
        self.members.is_empty() && self.children.values().all(Node::is_empty)
    }

    fn write(&self, indent: &str, lines: &mut Vec<String>) {
        for member in &self.members {
            lines.extend(member.lines().map(|line| format!("{indent}{line}")));
        }
        for (name, child) in self.children.iter().filter(|(_, c)| !c.is_empty()) {
            lines.push(format!("{indent}{name}: {{"));
            child.write(&format!("{indent}  "), lines);
            lines.push(format!("{indent}}};"));
        }
    }
}

impl ToolCatalog {
    /// Runtime types, an index of the tools without a declaration, and the declarations that
    /// fit `budget` (estimated tokens), like draht's codemodeSection: whole declarations,
    /// cheapest per namespace first, rotating among the namespaces. A declaration is charged
    /// as it is printed: its indentation, the `ns: {` and `};` lines of namespaces it opens, and
    /// the `declare const tools` wrapper, each rounded up to whole tokens. The index and the
    /// runtime types are outside the budget. The text depends only on the catalog's content.
    pub fn declarations(&self, mut budget: usize) -> String {
        let entries = self.entries();
        // With no budget nothing is declared, so no signature needs rendering.
        let members: Vec<String> = if budget == 0 {
            Vec::new()
        } else {
            entries
                .iter()
                .map(|e| {
                    e.signatures()
                        .map(|sig| signature(sig, e.member(), Detail::Full, &|| false))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .collect()
        };
        let segments: Vec<Vec<&str>> =
            entries.iter().map(|e| e.namespace_id().split('.').filter(|s| !s.is_empty()).collect()).collect();
        let printed = |index: usize| -> usize {
            let indent = INDENT * (segments[index].len() + 1);
            members[index].lines().map(|l| indent + l.encode_utf16().count() + 1).sum()
        };
        let mut groups: BTreeMap<&str, Vec<(usize, usize)>> = BTreeMap::new();
        if budget > 0 {
            for (index, entry) in entries.iter().enumerate() {
                groups.entry(entry.namespace_id()).or_default().push((printed(index), index));
            }
        }
        for queue in groups.values_mut() {
            queue.sort_unstable();
        }
        let mut shown = BTreeSet::new();
        let mut opened: BTreeSet<String> = BTreeSet::new();
        for round in 0..groups.values().map(Vec::len).max().unwrap_or(0) {
            for queue in groups.values() {
                let Some(&(own, index)) = queue.get(round) else { continue };
                let mut chars = own + if shown.is_empty() { WRAPPER_CHARS } else { 0 };
                let mut path = String::new();
                let mut closing = Vec::new();
                for (depth, name) in segments[index].iter().enumerate() {
                    if !path.is_empty() {
                        path.push('.');
                    }
                    path.push_str(name);
                    if !opened.contains(&path) {
                        // `<indent>name: {` and `<indent>};`, each with its newline.
                        chars += 2 * INDENT * (depth + 1) + name.len() + 3 + 1 + 2 + 1;
                        closing.push(path.clone());
                    }
                }
                let cost = chars.div_ceil(CHARS_PER_TOKEN);
                if cost <= budget {
                    budget -= cost;
                    shown.insert(index);
                    opened.extend(closing);
                }
            }
        }

        let mut lines = vec![include_str!("declarations.d.ts").to_owned()];
        let omitted: Vec<_> =
            entries.iter().enumerate().filter(|(i, _)| !shown.contains(i)).map(|(_, e)| e).collect();
        if !omitted.is_empty() {
            let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
            for entry in &omitted {
                *counts.entry(entry.namespace_id()).or_default() += 1;
            }
            let mut indexed = BTreeSet::new();
            let mut names = Vec::new();
            for entry in omitted {
                let namespace = entry.namespace_id();
                if !namespace.is_empty() && counts[namespace] > MAX_INDEXED_NAMES {
                    if indexed.insert(namespace) {
                        names.push(format!("{namespace}.* ({} tools)", counts[namespace]));
                    }
                } else {
                    names.push(entry.id().to_owned());
                }
            }
            lines.push(format!("// More tools (use api for signatures): {}", names.join(", ")));
        }
        if !shown.is_empty() {
            let mut root = Node::default();
            for &index in &shown {
                let mut node = &mut root;
                for part in &segments[index] {
                    node = node.children.entry(part).or_default();
                }
                node.members.push(&members[index]);
            }
            lines.push("declare const tools: {".into());
            root.write("  ", &mut lines);
            lines.push("};".into());
        }
        lines.join("\n")
    }
}
