//! Git configuration that can make `git` run programs from the project, so that the files and
//! directories it names can be protected from scripts.
//!
//! Git itself is never run. Discovery lasts for one call, so a change by the user takes effect
//! on the next one.
//!
//! Followed, for the project and every repository or submodule under it or an allowed root:
//! `.git/config`; a `.git` file (`gitdir: <path>`, worktrees and submodules) and the
//! `commondir` of that git directory with the config files there; the user's global config
//! (`$GIT_CONFIG_GLOBAL`, else `$XDG_CONFIG_HOME/git/config` or `~/.config/git/config`, and
//! `~/.gitconfig`); `include.path` entries, one level deep, relative to the including file.
//!
//! Known limits, not covered: `includeIf` sections; the system config (`/etc/gitconfig`,
//! `$GIT_CONFIG_SYSTEM`); includes inside an included file; `GIT_CONFIG_COUNT` and the other
//! `GIT_CONFIG_*` and `GIT_DIR` variables, which are the environment of whoever runs git;
//! `core.hooksPath` values that use `~user`; multi-line values (a backslash at the end of a
//! line).

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use ader_hooks::{open_regular, Violation, ViolationKind};

use crate::paths::Sandbox;

/// A larger config file makes the search incomplete. A hook setting may follow the limit.
const MAX_CONFIG_BYTES: u64 = 1 << 20;

/// The repository search shares the native sandbox's default bound.
pub const SCAN_ENTRIES: usize = 1_000_000;

/// What scripts must not change.
#[derive(Debug, Default, Clone)]
pub struct GitPaths {
    /// Hooks directories and the directories that matter next to them: protected with
    /// everything below them.
    pub dirs: Vec<PathBuf>,
    /// Config files that are included from a git config.
    pub files: Vec<PathBuf>,
    /// What stopped parsing. Partial results must never authorize a change.
    pub incomplete: Option<&'static str>,
}

impl GitPaths {
    pub fn extend(&mut self, other: Self) {
        self.dirs.extend(other.dirs);
        self.files.extend(other.files);
        self.incomplete = self.incomplete.or(other.incomplete);
    }

    /// Whether a write, removal or rename at `path` touches one of them: the path itself, what
    /// is below a directory, or a directory above (moving it away would free the name).
    pub fn touches(&self, path: &Path) -> bool {
        let related = |p: &PathBuf| path.starts_with(p) || p.starts_with(path);
        self.incomplete.is_some() || self.dirs.iter().any(related) || self.files.iter().any(related)
    }
}

/// Keep the owner of each set of paths for fs.rename. An ancestor of a repository can move
/// with the repository intact, but a hooks directory named by a different repository cannot.
#[derive(Default)]
pub struct Repositories(Vec<(PathBuf, GitPaths)>);

impl Repositories {
    pub fn touches(&self, path: &Path) -> bool {
        self.0.iter().any(|(repo, paths)| !repo.starts_with(path) && paths.touches(path))
    }

    pub fn into_paths(self) -> GitPaths {
        let mut all = GitPaths::default();
        for (_, paths) in self.0 {
            all.extend(paths);
        }
        all
    }
}

fn refused(why: &str) -> Violation {
    Violation {
        kind: ViolationKind::Policy,
        rule: "sandbox".into(),
        limit: None,
        used: None,
        message: format!("cannot finish searching for Git repositories ({why})"),
        hint: "Check directory permissions and the size of the project and allowed roots.".into(),
    }
}

/// Find repositories once per mutation. For exec, skip the subtrees already covered by the
/// write-root walk. Only the configured roots are resolved through symlinks. Do not follow
/// directory links found on the way, or let an ignore file hide a repository.
pub fn discover(sb: &Sandbox, covered: &[PathBuf], mut left: usize) -> Result<Repositories, Violation> {
    let mut found = Repositories::default();
    if sb.write_roots().is_empty() {
        return Ok(found);
    }
    let mut roots = vec![sb.root().to_owned()];
    roots.extend_from_slice(sb.read_roots());
    roots.extend_from_slice(sb.write_roots());
    roots.sort();
    roots.dedup();
    let mut stack = Vec::new();
    let unreadable = |_: io::Error| refused("cannot examine a directory entry");
    for root in roots {
        if covered.iter().chain(&stack).any(|p| root.starts_with(p)) {
            continue;
        }
        match fs::symlink_metadata(&root) {
            Ok(meta) if meta.is_dir() => stack.push(root),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(unreadable(e)),
        }
    }
    if stack.is_empty() {
        return Ok(found);
    }
    let env = |name: &str| std::env::var_os(name);
    let global = global_settings(sb, &env);
    while let Some(dir) = stack.pop() {
        let mut repo = dir == sb.root();
        for entry in fs::read_dir(&dir).map_err(unreadable)? {
            left = left.checked_sub(1).ok_or_else(|| refused("directory entry limit exceeded"))?;
            let entry = entry.map_err(unreadable)?;
            let name = entry.file_name();
            if name.eq_ignore_ascii_case(".git") {
                repo = true;
            } else if !name.eq_ignore_ascii_case(".ader") && entry.file_type().map_err(unreadable)?.is_dir() {
                let path = entry.path();
                if !covered.contains(&path) {
                    stack.push(path);
                }
            }
        }
        if repo {
            let mut paths = GitPaths::default();
            if dir == sb.root() {
                paths.files.extend(global.files.iter().cloned());
            }
            repo_paths(sb, &dir, &global, &env, &mut paths);
            if let Some(why) = paths.incomplete {
                return Err(refused(why));
            }
            if !paths.dirs.is_empty() || !paths.files.is_empty() {
                found.0.push((dir, paths));
            }
        }
    }
    Ok(found)
}

fn global_settings(sb: &Sandbox, env: &dyn Fn(&str) -> Option<OsString>) -> Settings {
    let mut global = Settings::default();
    for config in global_configs(env) {
        scan_config(sb, &config, env, &mut global);
    }
    global
}

/// One repository found during the sandbox's own walk, possibly outside the project root.
pub fn repository(sb: &Sandbox, repo: &Path) -> GitPaths {
    let env = |name: &str| std::env::var_os(name);
    let mut found = GitPaths::default();
    repo_paths(sb, repo, &global_settings(sb, &env), &env, &mut found);
    found
}

/// Supplement a sandbox scan with the settings on the way up from a write root or staged
/// change. These checks do not repeat the search for sibling repositories.
pub fn collect_for(sb: &Sandbox, target: &Path, env: &dyn Fn(&str) -> Option<OsString>) -> GitPaths {
    let root = sb.root();
    let mut found = GitPaths::default();

    // The user's global config applies to every repository.
    let global = global_settings(sb, env);
    found.files.extend(global.files.iter().cloned());

    let nested = target.ancestors().skip(1).take_while(|a| *a != root && a.starts_with(root));
    for repo in std::iter::once(root).chain(nested) {
        repo_paths(sb, repo, &global, env, &mut found);
    }
    found
}

/// `core.hooksPath` values (as written) and included files.
#[derive(Default)]
struct Settings {
    hooks: Vec<String>,
    files: Vec<PathBuf>,
    incomplete: Option<&'static str>,
}

/// A symlink in an allowlist can resolve to a write root outside the project. Its hooks may
/// lie at, above or below that root.
fn relevant(sb: &Sandbox, path: &Path) -> bool {
    sb.write_roots().iter().any(|r| path.starts_with(r) || r.starts_with(path))
}

/// Adds what the repository at `repo` protects. The root always counts (the global config
/// applies even without a `.git`); a nested level only if it has a `.git`.
fn repo_paths(
    sb: &Sandbox,
    repo: &Path,
    global: &Settings,
    env: &dyn Fn(&str) -> Option<OsString>,
    found: &mut GitPaths,
) {
    let dot_git = repo.join(".git");
    let mut local = Settings::default();
    let git_dir = match fs::metadata(&dot_git) {
        Ok(meta) if meta.is_dir() => Some(dot_git),
        Ok(meta) if meta.is_file() => local
            .read_text(&dot_git)
            .as_deref()
            .and_then(gitdir_line)
            .and_then(|line| resolve_in(sb, repo, &line, env)),
        Ok(_) => None,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            found.incomplete = Some("cannot examine a Git directory");
            return;
        }
        Err(_) if repo == sb.root() => None,
        Err(_) => return,
    };
    if let Some(dir) = git_dir {
        let common = local
            .read_text(&dir.join("commondir"))
            .and_then(|text| text.lines().next().map(|l| l.trim().to_owned()))
            .filter(|line| !line.is_empty())
            .and_then(|line| resolve_in(sb, &dir, &line, env))
            .unwrap_or_else(|| dir.clone());
        if common != dir {
            scan_config(sb, &common.join("config"), env, &mut local);
        }
        for config in [dir.join("config"), dir.join("config.worktree")] {
            scan_config(sb, &config, env, &mut local);
        }
        if common != dir && relevant(sb, &common) {
            found.dirs.push(common);
        }
        if relevant(sb, &dir) {
            found.dirs.push(dir);
        }
    }
    found.incomplete = found.incomplete.or(global.incomplete).or(local.incomplete);
    found.files.extend(local.files);

    let values = local.hooks.iter().chain(&global.hooks);
    for dir in values.filter_map(|v| resolve_in(sb, repo, v, env)) {
        // husky keeps the hooks in `_` as stubs that run the scripts one level up.
        let parent = dir.parent().filter(|p| dir.file_name().is_some_and(|n| n == "_") && *p != repo);
        found.dirs.extend(parent.filter(|p| relevant(sb, p)).map(Path::to_path_buf));
        if relevant(sb, &dir) {
            found.dirs.push(dir);
        }
    }
}

/// Reads one config file: its hooks path, and the files it includes (one level deep: their own
/// includes are not followed) with their hooks paths.
fn scan_config(sb: &Sandbox, config: &Path, env: &dyn Fn(&str) -> Option<OsString>, out: &mut Settings) {
    let Some(text) = out.read_text(config) else { return };
    out.hooks.extend(hooks_path_setting(&text));
    let base = config.parent().unwrap_or(sb.root());
    for include in include_paths(&text) {
        let Some(target) = resolve_in(sb, base, &include, env) else { continue };
        if let Some(text) = out.read_text(&target) {
            out.hooks.extend(hooks_path_setting(&text));
        }
        if relevant(sb, &target) {
            out.files.push(target);
        }
    }
}

fn global_configs(env: &dyn Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let set = |name: &str| env(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(path) = env("GIT_CONFIG_GLOBAL") {
        // Set but empty means "no global config".
        return if path.is_empty() { Vec::new() } else { vec![PathBuf::from(path)] };
    }
    let home = set("HOME");
    let xdg = set("XDG_CONFIG_HOME").or_else(|| home.as_ref().map(|h| h.join(".config")));
    xdg.map(|x| x.join("git/config")).into_iter().chain(home.map(|h| h.join(".gitconfig"))).collect()
}

/// Absolute path of a path named inside a config file: `~/` is the home directory, relative
/// paths are relative to `base`, symlinks are resolved like for every script path.
fn resolve_in(
    sb: &Sandbox,
    base: &Path,
    value: &str,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    let expanded = match value.strip_prefix("~/") {
        Some(rest) => PathBuf::from(env("HOME").filter(|h| !h.is_empty())?).join(rest),
        None => PathBuf::from(value),
    };
    let absolute = if expanded.is_absolute() { expanded } else { base.join(expanded) };
    sb.resolve(absolute.to_str()?, true).ok()
}

impl Settings {
    /// Missing and non-regular files (including FIFOs and final symlinks) are skipped as before.
    /// Refuse a partial read instead of treating it as the entire configuration.
    fn read_text(&mut self, path: &Path) -> Option<String> {
        let file = match open_regular(OpenOptions::new().read(true), path) {
            Ok(file) => file,
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
                return None
            }
            Err(_) if fs::symlink_metadata(path).is_ok_and(|m| !m.is_file()) => return None,
            Err(_) => {
                self.incomplete = Some("cannot open a Git configuration file");
                return None;
            }
        };
        let mut bytes = Vec::new();
        if file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut bytes).is_err() {
            self.incomplete = Some("cannot read a Git configuration file");
            return None;
        }
        if bytes.len() as u64 > MAX_CONFIG_BYTES {
            self.incomplete = Some("Git configuration file exceeds 1 MiB");
            return None;
        }
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }
}

fn gitdir_line(text: &str) -> Option<String> {
    let line = text.lines().find_map(|l| l.trim().strip_prefix("gitdir:"))?.trim();
    (!line.is_empty()).then(|| line.to_owned())
}

/// `(section, key, value)` of every assignment, lowercase section and key. Parsed textually:
/// names are case-insensitive, `#` and `;` start comments, quotes around a value are dropped.
/// A section header may share its line with an assignment.
fn entries(config: &str) -> Vec<(String, String, String)> {
    let mut section = String::new();
    let mut out = Vec::new();
    for line in config.lines() {
        let mut rest = line.trim();
        if let Some(header) = rest.strip_prefix('[') {
            let (name, after) = header.split_once(']').unwrap_or((header, ""));
            section = name.trim().to_ascii_lowercase();
            rest = after.trim();
        }
        let Some((key, value)) = rest.split_once('=') else { continue };
        let value = value.trim();
        let value = match value.strip_prefix('"') {
            Some(quoted) => quoted.split('"').next().unwrap_or(""),
            None => value.split(['#', ';']).next().unwrap_or("").trim(),
        };
        out.push((section.clone(), key.trim().to_ascii_lowercase(), value.to_owned()));
    }
    out
}

/// Value of `core.hooksPath` in git config text; the last assignment wins.
pub fn hooks_path_setting(config: &str) -> Option<String> {
    let mut found = None;
    for (section, key, value) in entries(config) {
        if section == "core" && key == "hookspath" {
            found = (!value.is_empty()).then_some(value);
        }
    }
    found
}

/// Values of every `include.path`.
fn include_paths(config: &str) -> Vec<String> {
    entries(config)
        .into_iter()
        .filter(|(section, key, value)| section == "include" && key == "path" && !value.is_empty())
        .map(|(_, _, value)| value)
        .collect()
}

#[cfg(test)]
mod tests {
    use ader_config::Config;

    use super::*;

    /// rustix has no `mknodat` on macOS; the `mkfifo` program exists on every Unix we support.
    fn make_fifo(path: impl AsRef<Path>) -> std::io::Result<()> {
        let status = std::process::Command::new("mkfifo").arg("-m").arg("600").arg(path.as_ref()).status()?;
        status.success().then_some(()).ok_or_else(|| std::io::Error::other("mkfifo failed"))
    }

    #[test]
    fn hooks_path_is_found_case_insensitively_and_the_last_wins() {
        let text = "[core]\n\tbare = false\n\tHooksPath = \"tools/hooks\" # mine\n[remote \"origin\"]\n\thookspath = no\n";
        assert_eq!(hooks_path_setting(text).as_deref(), Some("tools/hooks"));
        assert_eq!(hooks_path_setting("[CORE] hookspath=a\n[core]\nhookspath = b;c\n").as_deref(), Some("b"));
        assert_eq!(hooks_path_setting("[core]\nbare = true\n"), None);
    }

    #[test]
    fn include_paths_come_from_include_sections_only() {
        let text = "[include]\n\tpath = a.cfg\n[includeIf \"gitdir:/x/\"]\n\tpath = b.cfg\n[Include] path = \"c d.cfg\"\n[other]\npath = e\n";
        assert_eq!(include_paths(text), ["a.cfg", "c d.cfg"]);
    }

    #[test]
    fn gitdir_file_is_parsed() {
        assert_eq!(gitdir_line("gitdir: ../x/y\n").as_deref(), Some("../x/y"));
        assert_eq!(gitdir_line("nothing here"), None);
    }

    fn sandbox(root: &Path) -> Sandbox {
        Sandbox::new(root, &Config::default().allow).unwrap()
    }

    fn no_env(_: &str) -> Option<OsString> {
        None
    }

    #[test]
    fn global_config_locations_follow_git() {
        let env = |pairs: &'static [(&str, &str)]| {
            move |name: &str| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| OsString::from(v))
        };
        assert_eq!(
            global_configs(&env(&[("GIT_CONFIG_GLOBAL", "/g/cfg"), ("HOME", "/h")])),
            [PathBuf::from("/g/cfg")]
        );
        assert!(global_configs(&env(&[("GIT_CONFIG_GLOBAL", ""), ("HOME", "/h")])).is_empty());
        assert_eq!(
            global_configs(&env(&[("XDG_CONFIG_HOME", "/x"), ("HOME", "/h")])),
            [PathBuf::from("/x/git/config"), PathBuf::from("/h/.gitconfig")]
        );
        assert_eq!(
            global_configs(&env(&[("HOME", "/h")])),
            [PathBuf::from("/h/.config/git/config"), PathBuf::from("/h/.gitconfig")]
        );
        assert!(global_configs(&no_env).is_empty());
    }

    #[test]
    fn global_config_hooks_path_and_includes_are_honoured() {
        let outer = tempfile::tempdir().unwrap();
        let root = outer.path().join("proj");
        fs::create_dir_all(&root).unwrap();
        let home = outer.path().join("home");
        fs::create_dir_all(home.join(".config/git")).unwrap();
        // XDG file with a hooks path inside the project, `~/.gitconfig` including a file there.
        fs::write(home.join(".config/git/config"), "[core]\n\thooksPath = xdg-hooks\n").unwrap();
        fs::write(home.join(".gitconfig"), "[include]\n\tpath = ~/shared.cfg\n\tpath = ../proj/inc.cfg\n")
            .unwrap();
        fs::write(home.join("shared.cfg"), "[core]\n\thooksPath = shared-hooks\n").unwrap();
        fs::write(root.join("inc.cfg"), "[core]\n\thooksPath = inc-hooks\n").unwrap();
        let sb = sandbox(&root);
        let home_value = home.clone().into_os_string();
        let env = move |name: &str| (name == "HOME").then(|| home_value.clone());
        let found = collect_for(&sb, sb.root(), &env);
        let root = sb.root();
        for dir in ["xdg-hooks", "shared-hooks", "inc-hooks"] {
            assert!(found.touches(&root.join(dir).join("pre-commit")), "{dir}: {found:?}");
        }
        assert!(found.touches(&root.join("inc.cfg")));
        assert!(!found.touches(&root.join("src/main.rs")));

        // GIT_CONFIG_GLOBAL replaces both default locations.
        let only = outer.path().join("only.cfg");
        fs::write(&only, "[core]\n\thooksPath = only-hooks\n").unwrap();
        let only_value = only.into_os_string();
        let home_value = home.into_os_string();
        let env = move |name: &str| match name {
            "GIT_CONFIG_GLOBAL" => Some(only_value.clone()),
            "HOME" => Some(home_value.clone()),
            _ => None,
        };
        let found = collect_for(&sb, sb.root(), &env);
        assert!(found.touches(&root.join("only-hooks/x")));
        assert!(!found.touches(&root.join("xdg-hooks/x")) && !found.touches(&root.join("inc.cfg")));
    }

    #[test]
    fn a_global_config_that_is_a_fifo_is_skipped_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("global");
        make_fifo(&fifo).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let root = dir.path().join("p");
            fs::create_dir_all(&root).unwrap();
            let sb = sandbox(&root);
            let value = fifo.into_os_string();
            let env = move |name: &str| (name == "GIT_CONFIG_GLOBAL").then(|| value.clone());
            let _ = tx.send(collect_for(&sb, sb.root(), &env).dirs.len());
        });
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(10)).expect("blocked"), 0);
    }
}
