//! `[project."<path>"]` in the global file: what the user decides for one project (docs/config.md). A section replaces
//! single values of the global file for that project, and the project's own file can then only narrow the result.
//!
//! A project is known by where its repository is, so that a section holds for every branch and every worktree of it.

use std::path::{Path, PathBuf};

use toml_edit::Item;

use crate::layer::quote;
use crate::{describe, read_file, section_span, ConfigError, Layer, Source, SECTIONS};

pub(crate) const SECTION: &str = "project";

/// One `[project."<path>"]`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Section {
    /// As written.
    pub key: String,
    path: PathBuf,
    line: Option<usize>,
    /// The global file with the values of the section in place of its own.
    layer: Layer,
}

impl Source<'_> {
    /// Reads `[project]`. `global` is what the rest of the file says.
    pub(crate) fn projects(&self, item: &Item, global: &Layer) -> Result<Vec<Section>, ConfigError> {
        // A project file has no such sections (`layer::check_project`).
        let Some(places) = self.places else { return Ok(Vec::new()) };
        let Some(table) = item.as_table_like() else {
            let why = format!("expected [project.\"<path>\"], got {}", describe(item));
            return Err(self.error(item.span(), Some(SECTION), why));
        };
        let mut sections = Vec::new();
        for (key, item) in table.iter() {
            let span = table.get_key_value(key).and_then(|(k, _)| k.span()).or_else(|| item.span());
            let field = format!("{SECTION}.{}", quote(&[key]));
            let refused = |why: String| self.error(span.clone(), Some(&field), why);
            let path = places.expand(key).map_err(refused)?;
            if !path.is_absolute() || key.contains('\0') {
                return Err(refused("must be an absolute path or start with `~/`".to_owned()));
            }
            let Some(values) = item.as_table_like() else {
                return Err(refused(format!("expected a table, got {}", describe(item))));
            };
            let mut layer = global.clone();
            let everywhere = std::mem::take(&mut layer.config.hooks.deny);
            for (name, item) in values.iter() {
                if !SECTIONS.contains(&name) {
                    let span = values.get_key_value(name).and_then(|(k, _)| k.span()).or_else(|| item.span());
                    let why = format!("unknown section; valid sections here: {}", SECTIONS.join(", "));
                    return Err(self.error(span, Some(&format!("{field}.{name}")), why));
                }
                self.section(name, item, section_span(values, name, item), &mut layer)?;
            }
            // What is denied everywhere stays denied.
            layer.config.hooks.deny = crate::deny::union(&everywhere, &layer.config.hooks.deny);
            let line = self.error(span.clone(), None, "").line;
            sections.push(Section { key: key.to_owned(), path, line, layer });
        }
        Ok(sections)
    }
}

/// The section for the project in `root`, if there is one.
pub(crate) fn find<'a>(
    global: &'a Layer,
    file: &Path,
    root: &Path,
) -> Result<Option<&'a Section>, ConfigError> {
    if global.projects.is_empty() {
        return Ok(None);
    }
    let project = identity(root);
    let mut matching = global.projects.iter().filter(|section| identity(&section.path) == project);
    let found = matching.next();
    match (found, matching.next()) {
        (Some(first), Some(second)) => Err(ConfigError {
            path: file.to_path_buf(),
            line: second.line,
            field: Some(SECTION.to_owned()),
            message: format!(
                "{} and {} are the same project; put them together",
                quote(&[&first.key]),
                quote(&[&second.key])
            ),
            loosens: false,
            global_lookup: false,
        }),
        _ => Ok(found),
    }
}

/// The global layer as it is for the project in `root`.
pub(crate) fn apply(global: Layer, file: &Path, root: &Path) -> Result<Layer, ConfigError> {
    let layer = find(&global, file, root)?.map(|section| section.layer.clone());
    Ok(layer.unwrap_or(global))
}

/// The folder a project is known by, all links followed: for one in a linked worktree the same folder in the main
/// checkout (or, with a bare repository, below that), otherwise `root` itself.
pub(crate) fn identity(root: &Path) -> PathBuf {
    let Ok(root) = root.canonicalize() else { return root.to_path_buf() };
    let Some(top) = root.ancestors().find(|dir| dir.join(".git").symlink_metadata().is_ok()) else {
        return root;
    };
    let Some((_, common)) = worktree(&top.join(".git")) else { return root };
    let main = match common.parent() {
        Some(parent) if common.ends_with(".git") => parent,
        _ => &common,
    };
    // Not `join("")`: that ends in a slash.
    match root.strip_prefix(top) {
        Ok(rest) if !rest.as_os_str().is_empty() => main.join(rest),
        _ => main.to_path_buf(),
    }
}

/// For the `.git` file of a worktree: the folder with what only the worktree has, and the one of the whole repository.
/// `None` if only the file says so. The repository has to name it, too, in a folder of its own: one that lies somewhere
/// else could name any repository as the one it belongs to.
pub fn worktree(git: &Path) -> Option<(PathBuf, PathBuf)> {
    let line = |path: &Path| read_file(path, path).ok()?;
    let own = git.parent()?.join(gitdir_line(&line(git)?)?).canonicalize().ok()?;
    let named = own.join(line(&own.join("gitdir"))?.trim()).canonicalize().ok()?;
    if named != git {
        return None;
    }
    let common = own.join(line(&own.join("commondir"))?.trim()).canonicalize().ok()?;
    (own.parent()? == common.join("worktrees")).then_some((own, common))
}

/// The folder that a `.git` file names.
pub fn gitdir_line(text: &str) -> Option<String> {
    let line = text.lines().find_map(|l| l.trim().strip_prefix("gitdir:"))?.trim();
    (!line.is_empty()).then(|| line.to_owned())
}
