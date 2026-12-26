//! `hooks.deny`: what `fs.*` and `exec` refuse whatever `allow` says. docs/budgets.md says what
//! the patterns cover and what they do not.
//!
//! A path is checked under every name it has here: as the script spelled it, with the symlinks
//! above it resolved, and fully resolved. A pattern that starts with plain names covers what
//! these names lead to as well, so that neither a link to a denied file nor the target of a
//! denied link gets past it.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use ader_config::{CommandPattern, DenyPattern, DenyRule, PathPattern};
use ader_engine::{CallContext, HostError};
use ader_hooks::{Violation, ViolationKind};

use crate::paths::{lookup_chain, Sandbox};

pub struct Deny {
    paths: Vec<(DenyRule, PathPattern)>,
    commands: Vec<(DenyRule, CommandPattern)>,
}

impl Deny {
    pub fn new(rules: &[DenyRule]) -> Self {
        let mut deny = Self { paths: Vec::new(), commands: Vec::new() };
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
        for (raw, path) in [(raw_from, from), (raw_to, to)] {
            view.check(raw, &names(sb, raw, path))?;
            view.check_link(sb, raw, path)?;
        }
        if !fs::symlink_metadata(from).is_ok_and(|m| m.is_dir()) {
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

    /// The path patterns and where their plain names lead at this moment.
    fn view(&self, sb: &Sandbox) -> Option<View> {
        if self.paths.is_empty() {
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
        Some(View { root: sb.root().to_owned(), rules: rules.collect() })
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
}

impl View {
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
        match names.iter().find_map(|name| self.covering(name)) {
            Some(rule) => Err(refused(format!("`{raw}` is denied by the pattern `{rule}`"))),
            None => Ok(()),
        }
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
