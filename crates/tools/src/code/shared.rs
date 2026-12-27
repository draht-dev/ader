//! Recover file targets after kg has merged nodes with the same id. A statement's source
//! path survives on the edge. For its target we also need the walk and the parsed imports.
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use super::{alive, kg_id, CallContext, Graph, HostError, Index};

/// Paths found by the walk that share an id with a node. Changes to either set can change
/// where an edge goes, so both participate in deciding whether the index can be reused.
#[derive(Default, PartialEq, Eq)]
pub(super) struct Beside {
    pub scripts: BTreeSet<String>,
    /// Unreadable, oversized and non-script files may rule out an edge. Never show their paths.
    pub others: BTreeSet<String>,
}

impl Index {
    pub(super) fn contains(&self, graph: &Graph, path: &str) -> bool {
        graph.files.contains(path) || self.beside.scripts.contains(path)
    }

    pub(super) fn assign_edges(&mut self, graph: &Graph, ctx: &CallContext<'_>) -> Result<(), HostError> {
        let mut groups: HashMap<String, Vec<&str>> = HashMap::new();
        let paths =
            graph.files.iter().chain(&graph.hidden).chain(&self.beside.scripts).chain(&self.beside.others);
        for file in paths {
            let id = graph.file_ids.get(file).cloned().unwrap_or_else(|| kg_id(file));
            groups.entry(id).or_default().push(file);
        }

        // Even a declaration with its own node can receive another file's uses when kg
        // merged the two files. A declaration can also collide independently of its file.
        for (at, symbol) in graph.symbols.iter().enumerate() {
            let shared_file = graph.file_ids.get(&symbol.file).is_none_or(|id| {
                graph.merged.contains(id) || groups.get(id).is_some_and(|paths| paths.len() > 1)
            });
            if shared_file || graph.merged.contains(&symbol.id) || groups.contains_key(&symbol.id) {
                self.guarded.insert(at);
            }
        }

        for (n, (id, edges)) in graph.file_edges.iter().enumerate() {
            alive(ctx, n)?;
            let Some(paths) = groups.get(id) else { continue };
            if let [file] = paths.as_slice() {
                if self.contains(graph, file) {
                    self.file_in.insert((*file).to_owned(), edges.clone());
                }
                continue;
            }

            // A placed statement can also point at a hidden member. Counting that placement
            // prevents the visible files from acquiring its edge.
            let mut unresolved = BTreeSet::new();
            for (i, edge) in edges.iter().enumerate() {
                alive(ctx, i)?;
                let mut placed = false;
                for &path in paths {
                    if self.placed.contains(&(path.to_owned(), edge.file.clone(), edge.line)) {
                        placed = true;
                        if self.contains(graph, path) {
                            self.file_in.entry(path.to_owned()).or_default().push(edge.clone());
                        }
                    }
                }
                if !placed {
                    unresolved.insert(edge.file.clone());
                }
            }
            if !unresolved.is_empty() {
                let importers = Arc::new(unresolved);
                for &path in paths {
                    if self.contains(graph, path) {
                        self.shared_importers.insert(path.to_owned(), Arc::clone(&importers));
                    }
                }
            }
        }
        Ok(())
    }
}
