//! Global config layering: `~/.config/ader/ader.toml` first, then the project's `ader.toml`.
//!
//! The project file may only narrow what the global file sets. Narrowing is checked field by
//! field; a project value that loosens a global one is an error naming both files, never a
//! silent clamp. A field the global file does not set is not constrained.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use crate::net::hosts_within;
use crate::trust::{can_allow, HOW};
use crate::{Config, ConfigError, Floor, Layer, SandboxBackend};

const FILE_NAME: &str = "ader.toml";

/// Path of the global config file, from environment lookups (a parameter, so tests need no
/// process-wide state): `$ADER_CONFIG_HOME/ader.toml`, else `$XDG_CONFIG_HOME/ader/ader.toml`,
/// else `$HOME/.config/ader/ader.toml`. Empty values are ignored, and so is a relative
/// `XDG_CONFIG_HOME` (the XDG specification says so). `Ok(None)` when none of them is usable.
/// A relative `ADER_CONFIG_HOME` is an error: it could name a directory the project controls.
pub fn global_config_file(var: impl Fn(&str) -> Option<OsString>) -> Result<Option<PathBuf>, ConfigError> {
    let usable = |name: &str| var(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(dir) = usable("ADER_CONFIG_HOME") {
        if !dir.is_absolute() {
            return Err(ConfigError {
                path: dir,
                line: None,
                field: Some("ADER_CONFIG_HOME".to_owned()),
                message:
                    "must be an absolute path (a relative one could name a directory the project controls)"
                        .to_owned(),
                loosens: false,
                global_lookup: false,
            });
        }
        return Ok(Some(dir.join(FILE_NAME)));
    }
    if let Some(dir) = usable("XDG_CONFIG_HOME").filter(|d| d.is_absolute()) {
        return Ok(Some(dir.join("ader").join(FILE_NAME)));
    }
    Ok(usable("HOME").map(|home| home.join(".config").join("ader").join(FILE_NAME)))
}

/// Keys only the global file may set. Checked on every project file, also without a global one: a
/// `bwrap` named by a project would run with the user's rights and defeat the sandbox.
pub(crate) fn check_project(
    project: &Layer,
    project_path: &Path,
    global_path: Option<&Path>,
) -> Result<(), ConfigError> {
    const KEYS: [(&str, &str); 4] = [
        (crate::project::SECTION, "a project file could give itself permissions"),
        ("sandbox.bwrap_path", "a bwrap binary named by a project file would defeat the sandbox"),
        ("sandbox.read", "a project file could show programs any directory of the user"),
        ("sandbox.env", "a project file could make programs load what it names"),
    ];
    let global = global_path.map_or(String::new(), |path| format!(" {}", path.display()));
    let refused = |line: Option<usize>, field: &str, why: &str| ConfigError {
        path: project_path.to_path_buf(),
        line,
        field: Some(field.to_owned()),
        message: format!("only the global file{global} may set this: {why}"),
        loosens: true,
        global_lookup: false,
    };
    if let Some((field, line, why)) = crate::mcp::check_project(project) {
        return Err(refused(line, &field, why));
    }
    for (key, why) in KEYS {
        if let Some(line) = project.set.get(key) {
            return Err(refused(*line, key, why));
        }
    }
    Ok(())
}

/// A project file never opens the network by itself, also where the global file does not mention
/// `allow.net`: a cloned repository could have data sent to a host of its choice. Where the global
/// file has a list, [`narrow`] compares the two.
pub(crate) fn check_net(
    global: Option<&Layer>,
    global_path: Option<&Path>,
    project: &Layer,
    project_path: &Path,
) -> Result<(), ConfigError> {
    let listed = global.is_some_and(|g| g.set.contains_key("allow.net"));
    match project.set.get("allow.net") {
        Some(line) if !listed && !project.config.allow.net.is_empty() => Err(ConfigError {
            path: project_path.to_path_buf(),
            line: *line,
            field: Some("allow.net".to_owned()),
            message: format!(
                "a project file cannot open the network by itself: list the hosts under [allow] net in the global \
                 file{} too. {HOW}",
                global_path.map_or(String::new(), |p| format!(" {}", p.display()))
            ),
            loosens: true,
            global_lookup: false,
        }),
        _ => Ok(()),
    }
}

/// Merges two parsed files. Called only when both exist.
pub(crate) fn narrow(
    global: &Layer,
    global_path: &Path,
    project: &Layer,
    project_path: &Path,
) -> Result<Config, ConfigError> {
    let m = Merge { global, project, global_path, project_path };
    let mut out = Config::default();

    if let Some(v) = m.pick("model.use", |c| &c.model.use_, |_, _| None)? {
        out.model.use_ = v;
    }
    if let Some(v) = m.pick("model.effort", |c| &c.model.effort, |_, _| None)? {
        out.model.effort = v;
    }
    if let Some(v) = m.pick("model.cache_ttl", |c| &c.model.cache_ttl, |_, _| None)? {
        out.model.cache_ttl = v;
    }
    if let Some(v) = m.pick("model.max_tokens", |c| &c.model.max_tokens, at_most)? {
        out.model.max_tokens = v;
    }
    if let Some(v) = m.pick("allow.read", |c| &c.allow.read, |g, p| paths_within(g, p))? {
        out.allow.read = v;
    }
    if let Some(v) = m.pick("allow.write", |c| &c.allow.write, |g, p| paths_within(g, p))? {
        out.allow.write = v;
    }
    if let Some(v) = m.pick("allow.exec", |c| &c.allow.exec, |g, p| programs_within(g, p))? {
        out.allow.exec = v;
    }
    if let Some(v) = m.pick("allow.net", |c| &c.allow.net, |g, p| hosts_within(g, p))? {
        out.allow.net = v;
    }
    if let Some(v) = m.pick(crate::env_files::KEY, |c| &c.allow.env_files, crate::env_files::no_more)? {
        out.allow.env_files = v;
    }
    // With the sandbox off, `exec` is refused because of this. When the global file names no hosts, a project's
    // empty list closes the network for scripts, and for programs only where a sandbox confines them.
    out.net_emptied = out.allow.net.is_empty() && !global.config.allow.net.is_empty();
    if let Some(v) = m.pick("budget.max_file_kb", |c| &c.budget.max_file_kb, at_most)? {
        out.budget.max_file_kb = v;
    }
    if let Some(v) = m.pick("budget.script_s", |c| &c.budget.script_s, at_most)? {
        out.budget.script_s = v;
    }
    if let Some(v) = m.pick("budget.tokens", |c| &c.budget.tokens, at_most)? {
        out.budget.tokens = v;
    }
    if let Some(v) = m.pick("budget.declaration_tokens", |c| &c.budget.declaration_tokens, at_most)? {
        out.budget.declaration_tokens = v;
    }
    if let Some(v) = m.pick("budget.read_mb", |c| &c.budget.read_mb, at_most)? {
        out.budget.read_mb = v;
    }
    if let Some(v) = m.pick("budget.write_mb", |c| &c.budget.write_mb, at_most)? {
        out.budget.write_mb = v;
    }
    if let Some(v) = m.pick("budget.exec_max", |c| &c.budget.exec_max, at_most)? {
        out.budget.exec_max = v;
    }
    if let Some(v) = m.pick("budget.task_min", |c| &c.budget.task_time, crate::task_budget::longer)? {
        out.budget.task_time = v;
    }
    if let Some(v) = m.pick("hooks.log", |c| &c.hooks.log, stays_on)? {
        out.hooks.log = v;
    }
    if let Some(v) = m.pick("hooks.truncate_kb", |c| &c.hooks.truncate_kb, at_most)? {
        out.hooks.truncate_kb = v;
    }
    if let Some(v) = m.pick("hooks.hint", |c| &c.hooks.hint, |_, _| None)? {
        out.hooks.hint = v;
    }
    // A union cannot loosen anything, so there is nothing to refuse.
    out.hooks.deny = crate::deny::union(&global.config.hooks.deny, &project.config.hooks.deny);
    // Names a file, not a permission: the read itself is checked against the layered `allow.read`,
    // so there is nothing to narrow and the project's choice wins.
    if let Some(v) = m.pick("code.graph", |c| &c.code.graph, |_, _| None)? {
        out.code.graph = v;
    }
    if let Some(v) = m.pick("sandbox.backend", |c| &c.sandbox.backend, backend_not_weaker)? {
        out.sandbox.backend = v;
    }
    if let Some(v) = m.pick("sandbox.git", |c| &c.sandbox.git, crate::git::no_more)? {
        out.sandbox.git = v;
    }
    // A project cannot set these (see `check_project`), so this is the global value or the default.
    if let Some(v) = m.pick("sandbox.bwrap_path", |c| &c.sandbox.bwrap_path, |_, _| None)? {
        out.sandbox.bwrap_path = v;
    }
    out.sandbox.read = global.config.sandbox.read.clone();
    out.sandbox.env = global.config.sandbox.env.clone();
    let (read, write) = (global.set.contains_key("allow.read"), global.set.contains_key("allow.write"));
    if read || write {
        out.floor = Some(Floor {
            file: global_path.to_path_buf(),
            read: read.then(|| global.config.allow.read.clone()),
            write: write.then(|| global.config.allow.write.clone()),
        });
    }
    Ok(out)
}

struct Merge<'a> {
    global: &'a Layer,
    project: &'a Layer,
    global_path: &'a Path,
    project_path: &'a Path,
}

impl Merge<'_> {
    /// The effective value of `field`, or `None` when neither file sets it. When both do,
    /// `loosens(global, project)` returns the reason if the project value is not at least as
    /// strict; the project value is then taken, as it is known to be a narrowing.
    fn pick<T: Clone>(
        &self,
        field: &str,
        get: impl Fn(&Config) -> &T,
        loosens: impl Fn(&T, &T) -> Option<String>,
    ) -> Result<Option<T>, ConfigError> {
        let (global_line, project_line) = (self.global.set.get(field), self.project.set.get(field));
        let (global, project) = (get(&self.global.config), get(&self.project.config));
        match (global_line, project_line) {
            (None, None) => Ok(None),
            (Some(_), None) => Ok(Some(global.clone())),
            (None, Some(_)) => Ok(Some(project.clone())),
            (Some(global_line), Some(project_line)) => match loosens(global, project) {
                None => Ok(Some(project.clone())),
                Some(reason) => {
                    let at = global_line.map_or(String::new(), |l| format!(":{l}"));
                    let how = if can_allow(field) { format!(". {HOW}") } else { String::new() };
                    Err(ConfigError {
                        path: self.project_path.to_path_buf(),
                        line: *project_line,
                        field: Some(field.to_owned()),
                        message: format!(
                            "loosens the global rule: {reason} (set in {}{at}); a project file may only narrow the global one{how}",
                            self.global_path.display()
                        ),
                        loosens: true,
                        global_lookup: false,
                    })
                }
            },
        }
    }
}

/// Numeric limit: the project may not raise it.
fn at_most<T: PartialOrd + std::fmt::Display>(global: &T, project: &T) -> Option<String> {
    (project > global).then(|| format!("{project} is above the global limit {global}"))
}

pub(crate) fn backend_name(backend: SandboxBackend) -> &'static str {
    match backend {
        SandboxBackend::Auto => "auto",
        SandboxBackend::Landlock => "landlock",
        SandboxBackend::Bwrap => "bwrap",
        SandboxBackend::Off => "off",
    }
}

/// `off` is the weakest backend. A global `auto` may be narrowed to a concrete backend, but a
/// concrete one (`landlock`, `bwrap`) is pinned: the two differ in what they can enforce.
fn backend_not_weaker(global: &SandboxBackend, project: &SandboxBackend) -> Option<String> {
    use SandboxBackend::{Auto, Off};
    let name = |b: &SandboxBackend| backend_name(*b);
    let bad = match global {
        Off => false,
        Auto => *project == Off,
        _ => project != global,
    };
    bad.then(|| match project {
        Off => format!("`off` runs programs unconfined, but the global backend is `{}`", name(global)),
        _ => format!(
            "`{}` replaces the global backend `{}`, which a project may not switch",
            name(project),
            name(global)
        ),
    })
}

/// A safeguard that is on globally stays on.
fn stays_on(global: &bool, project: &bool) -> Option<String> {
    (*global && !*project).then(|| "false turns off what the global file turns on".to_owned())
}

/// Every project path must lie inside one of the global paths (`.` covers everything).
pub(crate) fn paths_within(global: &[String], project: &[String]) -> Option<String> {
    let covered = |p: &str| {
        global.iter().any(|g| {
            g == "." || p == g || p.strip_prefix(g.as_str()).is_some_and(|rest| rest.starts_with('/'))
        })
    };
    let outside: Vec<&str> = project.iter().map(String::as_str).filter(|p| !covered(p)).collect();
    (!outside.is_empty())
        .then(|| format!("{} not inside the global list [{}]", quote(&outside), quote(global)))
}

/// Every project program must be in the global list.
fn programs_within(global: &[String], project: &[String]) -> Option<String> {
    let outside: Vec<&str> =
        project.iter().map(String::as_str).filter(|p| !global.iter().any(|g| g == p)).collect();
    (!outside.is_empty()).then(|| format!("{} not in the global list [{}]", quote(&outside), quote(global)))
}

pub(crate) fn quote<S: AsRef<str>>(items: &[S]) -> String {
    items.iter().map(|i| format!("{:?}", i.as_ref())).collect::<Vec<_>>().join(", ")
}

/// Walks the path of the global file the way the kernel resolves it and fails closed. Only a first
/// missing component that is a plain absence (nothing there, and not named by a symlink's target) means
/// "there is no global file", as for a user who never created one. A dangling symlink (also one that
/// dangles after a directory its target walked through was removed), a symlink loop and a component
/// that cannot be examined are errors: loading the defaults instead would silently drop the global
/// rules.
pub(crate) fn check_lookup(file: &Path) -> Result<(), ConfigError> {
    const MAX_LINKS: usize = 40;
    let error = |message: String| ConfigError {
        path: file.to_path_buf(),
        line: None,
        field: None,
        message,
        loosens: false,
        global_lookup: true,
    };
    let names = |path: &Path, from_link: bool| -> VecDeque<(OsString, bool)> {
        path.components()
            .filter(|c| !matches!(c, Component::RootDir | Component::Prefix(_) | Component::CurDir))
            .map(|c| (c.as_os_str().to_owned(), from_link))
            .collect()
    };
    let (mut resolved, mut todo, mut links) = (PathBuf::from("/"), names(file, false), 0);
    while let Some((name, from_link)) = todo.pop_front() {
        if name == ".." {
            // The kernel resolves `..` only inside a directory it can search; `x/.` fails the same way
            // (ENOTDIR, EACCES) without reading `x`.
            if let Err(e) = fs::metadata(resolved.join(".")) {
                return Err(error(format!(
                    "cannot look up the global file: cannot examine {}: {e}",
                    resolved.display()
                )));
            }
            resolved.pop();
            continue;
        }
        let entry = resolved.join(&name);
        match fs::symlink_metadata(&entry) {
            Ok(meta) if meta.file_type().is_symlink() => {
                links += 1;
                if links > MAX_LINKS {
                    return Err(error(format!(
                        "cannot look up the global file: too many symbolic links (a loop?) on the way, at {}",
                        entry.display()
                    )));
                }
                let target = fs::read_link(&entry).map_err(|e| {
                    error(format!(
                        "cannot look up the global file: cannot read the symbolic link {}: {e}",
                        entry.display()
                    ))
                })?;
                if target.is_absolute() {
                    resolved = PathBuf::from("/");
                }
                for name in names(&target, true).into_iter().rev() {
                    todo.push_front(name);
                }
            }
            Ok(_) => resolved = entry,
            Err(e) if e.kind() == ErrorKind::NotFound && !from_link => return Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(error(format!(
                    "cannot look up the global file: dangling symbolic link on the way ({} does not exist)",
                    entry.display()
                )))
            }
            Err(e) => {
                return Err(error(format!(
                    "cannot look up the global file: cannot examine {}: {e}",
                    entry.display()
                )))
            }
        }
    }
    Ok(())
}
