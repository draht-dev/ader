//! The TypeScript declarations in the cached prompt prefix.

use std::collections::{BTreeMap, BTreeSet};

use crate::catalog::ToolCatalog;
use crate::render::{signature, Detail};

const CHARS_PER_TOKEN: usize = 4;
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
    /// cheapest per namespace first, rotating among the namespaces. The index and the runtime
    /// types are outside the budget. The text depends only on the catalog's content.
    pub fn declarations(&self, mut budget: usize) -> String {
        let members: Vec<String> = self
            .entries()
            .iter()
            .map(|e| {
                e.signatures()
                    .map(|sig| signature(&sig, e.member(), Detail::Full))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect();
        let mut groups: BTreeMap<&str, Vec<(usize, usize)>> = BTreeMap::new();
        for (index, entry) in self.entries().iter().enumerate() {
            let cost = members[index].encode_utf16().count().div_ceil(CHARS_PER_TOKEN);
            groups.entry(entry.namespace_id()).or_default().push((cost, index));
        }
        for queue in groups.values_mut() {
            queue.sort_unstable();
        }
        let mut shown = BTreeSet::new();
        for round in 0..groups.values().map(Vec::len).max().unwrap_or(0) {
            for queue in groups.values() {
                if let Some(&(cost, index)) = queue.get(round) {
                    if cost <= budget {
                        budget -= cost;
                        shown.insert(index);
                    }
                }
            }
        }

        let mut lines = vec![include_str!("declarations.d.ts").to_owned()];
        let omitted: Vec<_> =
            self.entries().iter().enumerate().filter(|(i, _)| !shown.contains(i)).map(|(_, e)| e).collect();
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
                let namespace = self.entries()[index].namespace_id();
                for part in namespace.split('.').filter(|p| !p.is_empty()) {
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
