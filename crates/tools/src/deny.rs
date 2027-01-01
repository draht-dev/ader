//! `hooks.deny`: what `fs.*` and `exec` refuse whatever `allow` says. docs/budgets.md says what
//! the patterns cover and what they do not.
//!
//! A path is checked under every name it has here: as the script spelled it, with the symlinks
//! above it resolved, and fully resolved. A pattern that starts with plain names covers what
//! these names lead to as well, so that neither a link to a denied file nor the target of a
//! denied link gets past it.
//!
//! `.env` files are denied in the same places unless `allow.env_files` is set. What a path denies is also kept from
//! the programs in the sandbox, see [`Deny::hidden`].

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use ader_config::{is_env_file, CommandPattern, DenyPattern, DenyRule, PathPattern};
use ader_engine::{CallContext, HostError};
use ader_hooks::{Violation, ViolationKind};

use crate::gitconfig::SCAN_ENTRIES;
use crate::paths::{lookup_chain, Sandbox};
use crate::sandbox::too_deep;

pub struct Deny {
    paths: Vec<(DenyRule, PathPattern)>,
    commands: Vec<(DenyRule, CommandPattern)>,
    /// `.env` files are like other files.
    env_files: bool,
}

/// What is denied and there when a program starts.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Hidden {
    /// Real files and directories, none of them in another one.
    pub files: BTreeSet<PathBuf>,
    pub dirs: BTreeSet<PathBuf>,
    /// Symbolic links with a denied name. What they lead to is among the others.
    pub links: BTreeSet<PathBuf>,
}

impl Hidden {
    /// Every one of them.
    pub fn all(&self) -> impl Iterator<Item = &PathBuf> {
        self.files.iter().chain(&self.dirs).chain(&self.links)
    }

    /// The directory around `path`, or `path` itself, that is hidden.
    pub fn around(&self, path: &Path) -> Option<&PathBuf> {
        path.ancestors().find_map(|above| self.dirs.get(above))
    }
}

impl Deny {
    pub fn new(rules: &[DenyRule], env_files: bool) -> Self {
        let mut deny = Self { paths: Vec::new(), commands: Vec::new(), env_files };
        for rule in rules {
            match rule.pattern() {
                DenyPattern::Path(p) => deny.paths.push((rule.clone(), p.clone())),
                DenyPattern::Command(c) => deny.commands.push((rule.clone(), c.clone())),
            }
        }
        deny
    }

    /// Checks the command line of `exec`: the program and its arguments joined by single spaces.
    pub fn command(&self, cmd: &str, args: &[String]) -> Result<(), HostError> {
        if self.commands.is_empty() {
            return Ok(());
        }
        let line = std::iter::once(cmd).chain(args.iter().map(String::as_str)).collect::<Vec<_>>().join(" ");
        let Some((rule, _)) = self.commands.iter().find(|(_, pattern)| pattern.matches(&line)) else {
            return Ok(());
        };
        Err(refused(format!("`{cmd}` with these arguments is denied by the pattern `{rule}`")))
    }

    /// Checks the path of `fs.read`, `fs.write` or `fs.list`: `raw` as the script gave it,
    /// `path` as the call uses it.
    pub fn path(&self, sb: &Sandbox, raw: &str, path: &Path) -> Result<(), HostError> {
        let Some(view) = self.view(sb) else { return Ok(()) };
        view.check(raw, &names(sb, raw, path))
    }

    /// Checks the path of `fs.remove`, which acts on a link itself: removing one that a denied
    /// pattern leads through would lift the pattern.
    pub fn removed(&self, sb: &Sandbox, raw: &str, path: &Path) -> Result<(), HostError> {
        let Some(view) = self.view(sb) else { return Ok(()) };
        view.check(raw, &names(sb, raw, path))?;
        view.check_link(sb, raw, path)
    }

    /// Checks both ends of `fs.rename` and, for a directory, everything in it: moving it would
    /// take a denied entry to a name that is not denied, or make one appear at a denied name.
    pub fn renamed(
        &self,
        sb: &Sandbox,
        (raw_from, from): (&str, &Path),
        (raw_to, to): (&str, &Path),
        ctx: &CallContext<'_>,
    ) -> Result<(), HostError> {
        let Some(view) = self.view(sb) else { return Ok(()) };
        // A directory can be called `.env`, and a new name will be one if this is. A link to one is not: it would take the
        // place of a file.
        let dir = fs::symlink_metadata(from).is_ok_and(|m| m.is_dir());
        let new_dir = dir && fs::symlink_metadata(to).is_err();
        for (raw, path, dir) in [(raw_from, from, false), (raw_to, to, new_dir)] {
            view.check_as(raw, &names(sb, raw, path), dir)?;
            view.check_link(sb, raw, path)?;
        }
        // A `.env` file in it is denied wherever it goes.
        if view.rules.is_empty() || !dir {
            return Ok(());
        }
        let links = view.links(sb);
        let mut bases = names(sb, raw_from, from);
        bases.extend(names(sb, raw_to, to));
        let mut todo = vec![from.to_owned()];
        while let Some(dir) = todo.pop() {
            let unreadable = |e| {
                HostError::new(format!(
                    "fs.rename: cannot check `{}` for denied entries: {e}",
                    sb.display(&dir)
                ))
            };
            for entry in fs::read_dir(&dir).map_err(unreadable)? {
                crate::fs::check_alive("fs.rename", ctx)?;
                let entry = entry.map_err(unreadable)?;
                let path = entry.path();
                let inside = path.strip_prefix(from).unwrap_or(&path);
                let rule = bases
                    .iter()
                    .find_map(|base| view.covering(&base.join(inside)))
                    .or_else(|| links.iter().find(|(link, _)| *link == path).map(|(_, rule)| *rule));
                if let Some(rule) = rule {
                    return Err(refused(format!(
                        "`{raw_from}` cannot be moved: it contains `{}`, which the pattern `{rule}` denies here or \
                         at its new place",
                        sb.display(&path)
                    )));
                }
                if entry.file_type().map_err(unreadable)?.is_dir() {
                    todo.push(path);
                }
            }
        }
        Ok(())
    }

    /// What `fs.list` leaves out of a listing of `path`; `None` without path patterns.
    pub fn listing(&self, sb: &Sandbox, raw: &str, path: &Path) -> Option<Listing> {
        let view = self.view(sb)?;
        Some(Listing { view: Arc::new(view), start: path.to_owned(), bases: names(sb, raw, path) })
    }

    /// What a program must not see of the places it may read or write: everything that is denied there now, and every directory
    /// that cannot be searched, because a program could open it. `alive` is asked again and again.
    pub fn hidden(
        &self,
        sb: &Sandbox,
        alive: &dyn Fn() -> Result<(), HostError>,
    ) -> Result<Hidden, HostError> {
        let Some(view) = self.view(sb) else { return Ok(Hidden::default()) };
        let mut found = Hidden::default();
        // Each place once, however many names it has. What is in a directory comes right after it in this order.
        let roots: BTreeSet<&PathBuf> = sb.read_roots().iter().chain(sb.write_roots()).collect();
        let (mut left, mut todo, mut last) = (SCAN_ENTRIES, Vec::new(), None::<&PathBuf>);
        for root in roots {
            if last.is_some_and(|last| root.starts_with(last)) {
                continue;
            }
            last = Some(root);
            alive()?;
            let Ok(meta) = fs::symlink_metadata(root) else { continue };
            if view.covering(root).is_some() || (!meta.is_dir() && view.is_env_file(root)) {
                found.add(root, meta.is_dir());
            } else if meta.is_dir() {
                todo.push((root, root.clone()));
            }
        }
        // A root can be a link with a denied name, and above it only what that leads to was looked at.
        for name in sb.root_names() {
            let Ok(real) = sb.resolve(name, true) else { continue };
            if view.check(name, &names(sb, name, &real)).is_err() {
                found.add_target(&real);
            }
        }
        while let Some((root, dir)) = todo.pop() {
            alive()?;
            if too_deep(root, &dir) {
                found.add(&dir, true);
                continue;
            }
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                // It is gone.
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => continue,
                Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                    found.add(&dir, true);
                    continue;
                }
                Err(e) => return Err(unsearched(sb, &dir, &e)),
            };
            for entry in entries {
                let entry = entry.map_err(|e| unsearched(sb, &dir, &e))?;
                left = left.checked_sub(1).ok_or_else(too_many)?;
                if left % 1024 == 0 {
                    alive()?;
                }
                let kind = match entry.file_type() {
                    Ok(kind) => kind,
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    Err(e) => return Err(unsearched(sb, &entry.path(), &e)),
                };
                let denied = view.denies_entry(&dir, &entry.file_name());
                if !denied && !kind.is_dir() {
                    continue;
                }
                let path = entry.path();
                if !denied {
                    todo.push((root, path));
                } else if kind.is_symlink() {
                    // A link that leads nowhere shows nothing.
                    if let Ok(real) = path.canonicalize() {
                        found.add_target(&real);
                    }
                    found.links.insert(path);
                } else {
                    found.add(&path, kind.is_dir());
                }
            }
        }
        // Nothing can be put over what is in a directory that is hidden itself.
        let inside = |path: &PathBuf| path.ancestors().skip(1).any(|above| found.dirs.contains(above));
        let files = found.files.iter().filter(|p| !inside(p)).cloned().collect();
        let dirs = found.dirs.iter().filter(|p| !inside(p)).cloned().collect();
        let links = found.links.iter().filter(|p| !inside(p)).cloned().collect();
        Ok(Hidden { files, dirs, links })
    }

    /// The path patterns and where their plain names lead at this moment.
    fn view(&self, sb: &Sandbox) -> Option<View> {
        if self.paths.is_empty() && self.env_files {
            return None;
        }
        let rules = self.paths.iter().map(|(rule, pattern)| {
            let fixed = pattern.fixed().join("/");
            let written = sb.root().join(&fixed);
            // What cannot be resolved leads nowhere; its name stays denied.
            let real = (!fixed.is_empty())
                .then(|| sb.resolve(&fixed, true).ok())
                .flatten()
                .filter(|real| *real != written);
            Rule { rule: rule.clone(), pattern: pattern.clone(), real }
        });
        Some(View { root: sb.root().to_owned(), rules: rules.collect(), env_files: self.env_files })
    }
}

impl Hidden {
    fn add(&mut self, path: &Path, dir: bool) {
        if dir { &mut self.dirs } else { &mut self.files }.insert(path.to_owned());
    }

    /// What a link with a denied name leads to.
    fn add_target(&mut self, real: &Path) {
        let Ok(meta) = fs::metadata(real) else { return };
        // `.env` can lead to `/dev/null`, which every program needs and which holds nothing.
        let kind = meta.file_type();
        if !kind.is_char_device() && !kind.is_block_device() {
            self.add(real, meta.is_dir());
        }
    }
}

struct Rule {
    rule: DenyRule,
    pattern: PathPattern,
    /// Where the plain names the pattern starts with lead, when that is another place.
    real: Option<PathBuf>,
}

struct View {
    root: PathBuf,
    rules: Vec<Rule>,
    /// [`Deny::env_files`].
    env_files: bool,
}

impl View {
    /// Whether `path` is denied as a `.env` file. A directory of that name is not, and a link to one neither.
    fn is_env_file(&self, path: &Path) -> bool {
        !self.env_files && path.file_name().is_some_and(|name| is_env_file(name.as_bytes())) && !path.is_dir()
    }

    /// Whether the entry `name` of `dir` is denied, when nothing above it is. Most entries of a project are asked about
    /// before every program, so the common pattern `**/name` does not look at the whole path again.
    fn denies_entry(&self, dir: &Path, name: &OsStr) -> bool {
        let by_name = |rule: &&Rule| {
            rule.pattern.name_only() && rule.pattern.covers(0, std::iter::once(name.as_bytes()))
        };
        self.rules.iter().any(|rule| by_name(&rule))
            || (self.rules.iter().any(|rule| !rule.pattern.name_only())
                && self.covering(&dir.join(name)).is_some())
            || (is_env_file(name.as_bytes()) && self.is_env_file(&dir.join(name)))
    }

    /// The first pattern that covers `path`, an absolute path without `.` and `..`.
    fn covering(&self, path: &Path) -> Option<&DenyRule> {
        let covers = |rule: &&Rule| {
            let written = match path.strip_prefix(&self.root) {
                Ok(inside) => rule.pattern.covers(0, components(inside)),
                // Outside the project, reached through a link that `allow` names.
                Err(_) => rule.pattern.floats() && rule.pattern.covers(0, components(path)),
            };
            written
                || rule
                    .real
                    .as_ref()
                    .and_then(|real| below(path, real))
                    .is_some_and(|below| rule.pattern.covers(rule.pattern.fixed().len(), below))
        };
        self.rules.iter().find(covers).map(|rule| &rule.rule)
    }

    fn check(&self, raw: &str, names: &BTreeSet<PathBuf>) -> Result<(), HostError> {
        self.check_as(raw, names, false)
    }

    /// `dir`: a directory is meant, whatever is there now.
    fn check_as(&self, raw: &str, names: &BTreeSet<PathBuf>, dir: bool) -> Result<(), HostError> {
        if let Some(rule) = names.iter().find_map(|name| self.covering(name)) {
            return Err(refused(format!("`{raw}` is denied by the pattern `{rule}`")));
        }
        if !dir && names.iter().any(|name| self.is_env_file(name)) {
            return Err(env_file(raw));
        }
        Ok(())
    }

    /// The symlinks the patterns' plain names lead through.
    fn links(&self, sb: &Sandbox) -> Vec<(PathBuf, &DenyRule)> {
        let mut links = Vec::new();
        for rule in self.rules.iter().filter(|rule| rule.real.is_some()) {
            let written = sb.root().join(rule.pattern.fixed().join("/"));
            let Ok((chain, _)) = lookup_chain(&written) else { continue };
            let is_link = |p: &PathBuf| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
            links.extend(chain.into_iter().filter(is_link).map(|link| (link, &rule.rule)));
        }
        links
    }

    fn check_link(&self, sb: &Sandbox, raw: &str, path: &Path) -> Result<(), HostError> {
        match self.links(sb).iter().find(|(link, _)| link == path) {
            Some((_, rule)) => Err(refused(format!(
                "`{raw}` cannot be moved or removed: the denied pattern `{rule}` leads through this link"
            ))),
            None => Ok(()),
        }
    }
}

/// Decides for each entry of one listing whether it is left out.
#[derive(Clone)]
pub struct Listing {
    view: Arc<View>,
    start: PathBuf,
    /// The names of `start`.
    bases: BTreeSet<PathBuf>,
}

impl Listing {
    pub fn leaves_out(&self, entry: &Path) -> bool {
        let inside = entry.strip_prefix(&self.start).unwrap_or(entry);
        self.bases.iter().any(|base| self.view.covering(&base.join(inside)).is_some())
            || self.view.is_env_file(entry)
    }
}

fn components(path: &Path) -> impl Iterator<Item = &[u8]> {
    path.components().filter_map(|c| match c {
        Component::Normal(name) => Some(name.as_bytes()),
        _ => None,
    })
}

/// The names `path` has below `dir`, if it is in it. ASCII case does not matter, as in the patterns.
fn below<'a>(path: &'a Path, dir: &Path) -> Option<impl Iterator<Item = &'a [u8]>> {
    let mut names = components(path);
    components(dir).all(|d| names.next().is_some_and(|name| name.eq_ignore_ascii_case(d))).then_some(names)
}

/// The names of a path argument: as spelled, with the links above it resolved, and `path`.
fn names(sb: &Sandbox, raw: &str, path: &Path) -> BTreeSet<PathBuf> {
    let mut spelled = PathBuf::new();
    for component in sb.root().join(raw).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                spelled.pop();
            }
            other => spelled.push(other.as_os_str()),
        }
    }
    [Some(spelled), sb.resolve(raw, false).ok(), Some(path.to_owned())].into_iter().flatten().collect()
}

fn unsearched(sb: &Sandbox, path: &Path, e: &io::Error) -> HostError {
    HostError::new(format!("exec: cannot look for denied files in `{}`: {e}", sb.display(path)))
}

fn too_many() -> HostError {
    Violation {
        kind: ViolationKind::Deny,
        rule: "hooks.deny".into(),
        limit: Some(SCAN_ENTRIES as u64),
        used: None,
        message: format!(
            "exec is refused: programs may use more than {SCAN_ENTRIES} files and folders, too many to find the denied \
             ones among them"
        ),
        hint: "Only the user can change this: a shorter `read` list under [allow] in ader.toml leaves out folders that \
               programs do not need."
            .into(),
    }
    .into()
}

fn env_file(raw: &str) -> HostError {
    Violation {
        kind: ViolationKind::Deny,
        rule: "allow.env_files".into(),
        limit: None,
        used: None,
        message: format!("`{raw}` is denied: `.env` files usually hold secrets"),
        hint: "Do not look for another way to it. `.env.example` and the like can be read and written. If the task needs the \
               file itself, say so in your answer: only the user can set `env_files = true` under [allow] in the global \
               ader.toml."
            .into(),
    }
    .into()
}

fn refused(message: String) -> HostError {
    Violation {
        kind: ViolationKind::Deny,
        rule: "hooks.deny".into(),
        limit: None,
        used: None,
        message,
        hint:
            "Do not look for another way to it. If the task needs it, say so in your answer: only the user \
               can change `deny` under [hooks] in ader.toml."
                .into(),
    }
    .into()
}
