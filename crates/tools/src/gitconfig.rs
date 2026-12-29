//! Git configuration that can make `git` run programs from the project, so that the files and
//! directories it names can be protected from scripts.
//!
//! Git itself is never run. Discovery indexes directories once per task. Read their settings again
//! on each change so a user edit takes effect on the next call.
//!
//! Followed, for the project and every repository or submodule under it or an allowed root:
//! `.git/config`; a `.git` file (`gitdir: <path>`, worktrees and submodules) and the
//! `commondir` of that git directory with the config files there; the user's global config
//! (`$GIT_CONFIG_GLOBAL`, else `$XDG_CONFIG_HOME/git/config` or `~/.config/git/config`, and
//! `~/.gitconfig`); `include.path` entries, one level deep, relative to the including file.
//! Git follows a link in the place of any of these, of the `hooks` directory or of a hook in it,
//! so what it leads to counts, too.
//!
//! Known limits, not covered: `includeIf` sections; the system config (`/etc/gitconfig`,
//! `$GIT_CONFIG_SYSTEM`); includes inside an included file; `GIT_CONFIG_COUNT` and the other
//! `GIT_CONFIG_*` and `GIT_DIR` variables, which are the environment of whoever runs git;
//! `core.hooksPath` values that use `~user`; multi-line values (a backslash at the end of a
//! line).

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::ops::Bound;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use ader_hooks::{open_regular, Violation, ViolationKind};

use crate::paths::{git_lookup, Relocation, Sandbox};

/// A larger config file makes the search incomplete. A hook setting may follow the limit.
pub(crate) const MAX_CONFIG_BYTES: u64 = 16 << 20;

/// The repository search shares the native sandbox's default bound.
pub const SCAN_ENTRIES: usize = 1_000_000;

/// What scripts must not change.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct GitPaths {
    /// Hooks directories and the directories that matter next to them: protected with
    /// everything below them.
    pub dirs: BTreeSet<PathBuf>,
    /// Included files and each symbolic link on a lookup path (the link itself).
    pub files: BTreeSet<PathBuf>,
    /// Directories that keep their place, while what is in them is free. A lookup path enters such a
    /// one and leaves it again through `..`, so with something else there it would lead elsewhere. Or a
    /// link leads to it from where Git takes a file.
    pub crossed: BTreeSet<PathBuf>,
    /// What stopped parsing. Partial results must never authorize a change.
    pub incomplete: Option<String>,
}

impl GitPaths {
    pub fn extend(&mut self, other: Self) {
        self.dirs.extend(other.dirs);
        self.files.extend(other.files);
        self.crossed.extend(other.crossed);
        self.incomplete = self.incomplete.take().or(other.incomplete);
    }

    /// Whether a write, removal or rename at `path` touches one of them: the path itself, what
    /// is below a directory, or a directory above (moving it away would free the name).
    pub fn touches(&self, path: &Path) -> bool {
        self.incomplete.is_some()
            || covers(&self.dirs, path)
            || covers(&self.files, path)
            || self.crossed.contains(path)
            || self.any_below(path)
    }

    /// Whether `path` is one of them, or in one of the directories.
    pub fn hold(&self, path: &Path) -> bool {
        covers(&self.dirs, path) || self.files.contains(path)
    }

    /// Whether one of them is below `dir`.
    pub fn any_below(&self, dir: &Path) -> bool {
        [&self.dirs, &self.files, &self.crossed].into_iter().any(|paths| first_below(paths, dir).is_some())
    }

    /// Whether nothing was found.
    pub fn is_empty(&self) -> bool {
        self.dirs.is_empty() && self.files.is_empty() && self.crossed.is_empty()
    }
}

/// Whether `path` is one of `paths` or below one.
pub(crate) fn covers(paths: &BTreeSet<PathBuf>, path: &Path) -> bool {
    path.ancestors().any(|above| paths.contains(above))
}

/// One of `paths` that is below `dir`. They are in the order of their components, so nothing comes between `dir` and those.
pub(crate) fn first_below<'a>(paths: &'a BTreeSet<PathBuf>, dir: &Path) -> Option<&'a PathBuf> {
    let mut after = paths.range::<Path, _>((Bound::Excluded(dir), Bound::Unbounded));
    after.next().filter(|path| path.starts_with(dir))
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

pub(crate) fn refused(why: &str) -> Violation {
    Violation {
        kind: ViolationKind::Policy,
        rule: "sandbox".into(),
        limit: None,
        used: None,
        message: format!("cannot finish searching for Git repositories ({why})"),
        hint: "Check directory permissions and the size of the project and allowed roots.".into(),
    }
}

/// What a program can have closed, if `e` says that this user may not use `path`: Landlock does not keep it from
/// changing the mode of what belongs to them. Git cannot use it now, but the program can open it again.
pub(crate) fn closed_to_owner(e: &io::Error, path: &Path) -> Option<PathBuf> {
    // The error for a mode. macOS has another one (`EPERM`) for what its privacy settings keep from ader.
    let denied = |e: &io::Error| e.raw_os_error() == Some(rustix::io::Errno::ACCESS.raw_os_error());
    if !denied(e) {
        return None;
    }
    for at in path.ancestors() {
        match fs::symlink_metadata(at) {
            Ok(meta) => return (meta.uid() == rustix::process::geteuid().as_raw()).then(|| at.to_owned()),
            // Nothing can be looked at below a closed directory.
            Err(e) if denied(&e) => {}
            // Somebody has removed it in the meantime.
            Err(_) => return None,
        }
    }
    None
}

pub(crate) fn how_to_open(sb: &Sandbox, path: &Path) -> String {
    let path = sb.display(path);
    format!("{path} is closed to its owner: check it before Git runs there, `chmod u+rwX` opens it")
}

/// Whether its owner still cannot look at what is in `dir` or list it.
pub(crate) fn is_closed(dir: &Path) -> bool {
    let closed = |looked: io::Result<()>| looked.is_err_and(|e| closed_to_owner(&e, dir).is_some());
    closed(fs::symlink_metadata(dir.join(".git")).map(drop))
        || closed(fs::read_dir(dir).and_then(|mut entries| entries.try_for_each(|entry| entry.map(drop))))
}

/// Why nobody knows what Git finds at `path`, where ader got `e`. Nothing if Git finds nothing there either: the file
/// is missing, another one is in its way, somebody else has closed it, or links lead in a circle.
fn doubt(sb: &Sandbox, e: &io::Error, path: &Path) -> Option<String> {
    // `Other` comes from the lookup of links. The standard library does not use it.
    use io::ErrorKind::{NotADirectory, NotFound, Other, PermissionDenied};
    if let Some(closed) = closed_to_owner(e, path) {
        return Some(how_to_open(sb, &closed));
    }
    let nothing = matches!(e.kind(), NotFound | NotADirectory | PermissionDenied | Other);
    (!nothing).then(|| format!("cannot examine {}", sb.display(path)))
}

/// Whether there is a `.git` in `dir`, or nobody knows.
fn has_git(sb: &Sandbox, dir: &Path) -> bool {
    let dot_git = dir.join(".git");
    fs::symlink_metadata(&dot_git).map_or_else(|e| doubt(sb, &e, &dot_git).is_some(), |_| true)
}

/// Read the known repositories and also check the ancestors of the actual targets. A user
/// can have added a repository there since the search, or the search may have hit its limit.
pub fn indexed(
    sb: &Sandbox,
    targets: &[&Path],
    moved: Option<Relocation<'_>>,
) -> Result<Repositories, Violation> {
    let mut found = Repositories::default();
    if sb.write_roots().is_empty() {
        return Ok(found);
    }
    let mut dirs = sb.git.directories();
    dirs.insert(sb.root().to_owned());
    for path in targets {
        dirs.extend(
            path.ancestors()
                .skip(1)
                .take_while(|p| p.starts_with(sb.root()) || sb.write_roots().iter().any(|r| p.starts_with(r)))
                .map(Path::to_owned),
        );
    }
    let env = |name: &str| std::env::var_os(name);
    let global = global_settings(sb, &env);
    for dir in dirs {
        let mut paths = GitPaths::default();
        if dir == sb.root() {
            paths.files.extend(global.files.iter().cloned());
            paths.crossed.extend(global.crossed.iter().cloned());
        }
        let moving = moved.filter(|m| dir.starts_with(m.from));
        if repo_paths(sb, &dir, &global, &env, &mut paths, moving) {
            return Err(Violation {
                kind: ViolationKind::Policy,
                rule: "protected".into(),
                limit: None,
                used: None,
                message: "fs.rename would change an external path named by a Git repository".into(),
                hint: "Keep the repository's hooks, includes and Git directory together or move it by hand."
                    .into(),
            });
        }
        if let Some(why) = &paths.incomplete {
            return Err(refused(why));
        }
        if !paths.is_empty() {
            found.0.push((dir, paths));
        }
    }
    Ok(found)
}

fn global_settings(sb: &Sandbox, env: &dyn Fn(&str) -> Option<OsString>) -> Settings<'static> {
    let mut global = Settings::default();
    for config in global_configs(env) {
        scan_config(sb, &config, env, &mut global);
    }
    global
}

/// The repository in one directory, if there is one, possibly outside the project root.
pub fn repository(sb: &Sandbox, dir: &Path) -> GitPaths {
    let env = |name: &str| std::env::var_os(name);
    let mut found = GitPaths::default();
    if has_git(sb, dir) {
        repo_paths(sb, dir, &global_settings(sb, &env), &env, &mut found, None);
    }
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
    found.crossed.extend(global.crossed.iter().cloned());

    let nested = target.ancestors().skip(1).take_while(|a| *a != root && a.starts_with(root));
    for repo in std::iter::once(root).chain(nested) {
        repo_paths(sb, repo, &global, env, &mut found, None);
    }
    found
}

/// `core.hooksPath` values (as written) and included files.
#[derive(Default)]
struct Settings<'a> {
    moved: Option<Relocation<'a>>,
    changed_external: bool,
    hooks: Vec<String>,
    files: BTreeSet<PathBuf>,
    crossed: BTreeSet<PathBuf>,
    incomplete: Option<String>,
}

/// A symlink in an allowlist can resolve to a write root outside the project. Its hooks may
/// lie at, above or below that root.
fn relevant(sb: &Sandbox, path: &Path) -> bool {
    sb.write_roots().iter().any(|r| path.starts_with(r) || r.starts_with(path))
}

/// Adds what the repository at `repo` protects. The root always counts (the global config
/// applies even without a `.git`); a nested level only if it has a `.git`.
/// Returns whether a proposed move would change any path outside the moved directory.
fn repo_paths(
    sb: &Sandbox,
    repo: &Path,
    global: &Settings,
    env: &dyn Fn(&str) -> Option<OsString>,
    found: &mut GitPaths,
    moved: Option<Relocation<'_>>,
) -> bool {
    let dot_git = repo.join(".git");
    let mut local = Settings { moved, ..Settings::default() };
    let git_dir = match fs::metadata(&dot_git) {
        Ok(meta) if meta.is_dir() => local.lookup(sb, repo, Path::new(".git")),
        Err(_) if repo != sb.root() && !has_git(sb, repo) => return false,
        // Also a link that leads nowhere yet.
        _ => local
            .read_text(sb, &dot_git)
            .as_deref()
            .and_then(gitdir_line)
            .and_then(|line| local.resolve(sb, repo, &line, env)),
    };
    if let Some(dir) = git_dir {
        let common = local
            .read_text(sb, &dir.join("commondir"))
            .and_then(|text| text.lines().next().map(|l| l.trim().to_owned()))
            .filter(|line| !line.is_empty())
            .and_then(|line| local.resolve(sb, &dir, &line, env))
            .unwrap_or_else(|| dir.clone());
        if common != dir {
            scan_config(sb, &common.join("config"), env, &mut local);
        }
        for config in [dir.join("config"), dir.join("config.worktree")] {
            scan_config(sb, &config, env, &mut local);
        }
        if let Some(hooks) = local.lookup(sb, &common, Path::new("hooks")) {
            local.follow_hooks(sb, &hooks);
            // Without a link it is protected with the directory it is in.
            if !hooks.starts_with(&common) && relevant(sb, &hooks) {
                found.dirs.insert(hooks);
            }
        }
        if common != dir && relevant(sb, &common) {
            found.dirs.insert(common);
        }
        if relevant(sb, &dir) {
            found.dirs.insert(dir);
        }
    }
    let hooks = std::mem::take(&mut local.hooks);
    for value in hooks.iter().chain(&global.hooks) {
        let Some(dir) = local.resolve(sb, repo, value, env) else { continue };
        // husky keeps the hooks in `_` as stubs that run the scripts one level up.
        let parent = dir.parent().filter(|p| dir.file_name().is_some_and(|n| n == "_") && *p != repo);
        for dir in std::iter::once(dir.as_path()).chain(parent) {
            local.follow_hooks(sb, dir);
        }
        found.dirs.extend(parent.filter(|p| relevant(sb, p)).map(Path::to_path_buf));
        if relevant(sb, &dir) {
            found.dirs.insert(dir);
        }
    }
    found.incomplete = found.incomplete.take().or_else(|| global.incomplete.clone()).or(local.incomplete);
    found.files.extend(local.files);
    // Nothing can take the place of one that holds the repository, because of the `.git` in it, or of one
    // that is in a `.git` itself.
    let replaceable = |p: &PathBuf| !repo.starts_with(p) && !sb.protected_by_name(p);
    found.crossed.extend(local.crossed.into_iter().filter(replaceable));
    local.changed_external
}

/// Reads one config file: its hooks path, and the files it includes (one level deep: their own
/// includes are not followed) with their hooks paths.
fn scan_config(sb: &Sandbox, config: &Path, env: &dyn Fn(&str) -> Option<OsString>, out: &mut Settings) {
    let Some(text) = out.read_text(sb, config) else { return };
    out.hooks.extend(hooks_path_setting(&text));
    let base = config.parent().unwrap_or(sb.root());
    for include in include_paths(&text) {
        let Some(target) = out.resolve(sb, base, &include, env) else { continue };
        if let Some(text) = out.read_text(sb, &target) {
            out.hooks.extend(hooks_path_setting(&text));
        }
        out.keep(sb, target);
    }
}

pub(crate) fn global_configs(env: &dyn Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let set = |name: &str| env(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(path) = env("GIT_CONFIG_GLOBAL") {
        // Set but empty means "no global config".
        return if path.is_empty() { Vec::new() } else { vec![PathBuf::from(path)] };
    }
    let home = set("HOME");
    let xdg = set("XDG_CONFIG_HOME").or_else(|| home.as_ref().map(|h| h.join(".config")));
    xdg.map(|x| x.join("git/config")).into_iter().chain(home.map(|h| h.join(".gitconfig"))).collect()
}

impl Settings<'_> {
    /// Where the value of a setting leads.
    fn resolve(
        &mut self,
        sb: &Sandbox,
        base: &Path,
        value: &str,
        env: &dyn Fn(&str) -> Option<OsString>,
    ) -> Option<PathBuf> {
        let expanded = match value.strip_prefix("~/") {
            Some(rest) => PathBuf::from(env("HOME").filter(|h| !h.is_empty())?).join(rest),
            None => PathBuf::from(value),
        };
        self.lookup(sb, base, &expanded)
    }

    /// Where `path`, seen from `base`, leads. The links on the way are protected.
    /// Compare the same path at both locations before filtering to writable paths. Relative
    /// links within a moved tree travel too. A target that travels inside the tree is safe.
    fn lookup(&mut self, sb: &Sandbox, base: &Path, path: &Path) -> Option<PathBuf> {
        let (mut links, mut crossed) = (Vec::new(), Vec::new());
        let before = sb.root().join(base).join(path);
        let target = self.end(sb, git_lookup(&before, None, &mut links, &mut crossed));
        self.crossed.extend(crossed);
        self.files.extend(links.into_iter().filter(|p| relevant(sb, p)));
        if let Some(m) = self.moved {
            let after = m.destination(base).join(path);
            let mut crossed = Vec::new();
            let after = self.end(sb, git_lookup(&after, Some(m), &mut Vec::new(), &mut crossed));
            // Even an unchanged absolute name can become external if it stays behind.
            let old_external = target.as_ref().filter(|p| !p.starts_with(m.from));
            let new_external = after.as_ref().filter(|p| !p.starts_with(m.to));
            // It can also lead through the old place, and then it leads nowhere.
            let through = crossed.iter().any(|p| p.starts_with(m.from));
            self.changed_external |= through || old_external != new_external;
        }
        target
    }

    /// Where a lookup ends. With a file in the way, or a directory that somebody else has closed, Git gets no further.
    /// But a program could remove the file or move the directory away, and put a directory of its own there.
    fn end(&mut self, sb: &Sandbox, lookup: Result<PathBuf, (PathBuf, io::Error)>) -> Option<PathBuf> {
        let stopped = |(entry, e): (PathBuf, io::Error)| {
            self.failed(sb, &e, &entry);
            // Links in a circle lead nowhere, and each of them is protected.
            (e.kind() != io::ErrorKind::Other).then_some(entry)
        };
        lookup.map_or_else(stopped, Some)
    }

    /// Protects what the links in a hooks directory lead to, whatever their names are: the `pre-commit`
    /// tool, for one, runs a `pre-commit.legacy`.
    fn follow_hooks(&mut self, sb: &Sandbox, dir: &Path) {
        let entries = fs::read_dir(dir).and_then(|entries| entries.collect::<io::Result<Vec<_>>>());
        if let Err(e) = &entries {
            // Git finds a hook by its name. For that it only has to get into the directory.
            if fs::metadata(dir.join(".")).is_ok() {
                self.incomplete = Some(format!("cannot list the Git hooks directory {}", sb.display(dir)));
            }
            self.failed(sb, e, dir);
        }
        for entry in entries.into_iter().flatten() {
            if !entry.file_type().is_ok_and(|kind| !kind.is_symlink()) {
                if let Some(target) = self.lookup(sb, dir, Path::new(&entry.file_name())) {
                    self.keep(sb, target);
                }
            }
        }
    }

    fn failed(&mut self, sb: &Sandbox, e: &io::Error, path: &Path) {
        if let Some(why) = doubt(sb, e, path) {
            self.incomplete = Some(why);
        }
    }

    /// Protects what a link or a setting leads to where Git takes a file. A directory does nothing there,
    /// so what is in it stays free. It only keeps its place, because Git would take a file that is there.
    fn keep(&mut self, sb: &Sandbox, target: PathBuf) {
        if relevant(sb, &target) {
            let paths = if target.is_dir() { &mut self.crossed } else { &mut self.files };
            paths.insert(target);
        }
    }

    /// The text of the file that Git finds at `path`, which is protected if a link leads there.
    /// Missing and non-regular files (including FIFOs) are skipped.
    /// Refuse a partial read instead of treating it as the entire configuration.
    fn read_text(&mut self, sb: &Sandbox, path: &Path) -> Option<String> {
        let target = self.lookup(sb, path.parent()?, Path::new(path.file_name()?))?;
        if target != path {
            self.keep(sb, target.clone());
        }
        let path = &target;
        let file = match open_regular(OpenOptions::new().read(true), path) {
            Ok(file) => file,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory | io::ErrorKind::PermissionDenied
                ) =>
            {
                self.failed(sb, &e, path);
                return None;
            }
            Err(_) if fs::symlink_metadata(path).is_ok_and(|m| !m.is_file()) => return None,
            Err(_) => {
                self.incomplete =
                    Some(format!("cannot open the Git configuration file {}", sb.display(path)));
                return None;
            }
        };
        let mut bytes = Vec::new();
        if file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut bytes).is_err() {
            self.incomplete = Some(format!("cannot read the Git configuration file {}", sb.display(path)));
            return None;
        }
        if bytes.len() as u64 > MAX_CONFIG_BYTES {
            self.incomplete = Some(format!("the Git configuration file {} exceeds 16 MiB", sb.display(path)));
            return None;
        }
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }
}

pub(crate) fn gitdir_line(text: &str) -> Option<String> {
    let line = text.lines().find_map(|l| l.trim().strip_prefix("gitdir:"))?.trim();
    (!line.is_empty()).then(|| line.to_owned())
}

/// `(section, key, value)` of every assignment. Parsed textually: `#` and `;` start comments, quotes around a value are
/// dropped.
fn entries(config: &str) -> Vec<(String, String, String)> {
    let value = |raw: &str| {
        let raw = raw.trim();
        let value = match raw.strip_prefix('"') {
            Some(quoted) => quoted.split('"').next().unwrap_or(""),
            None => raw.split(['#', ';']).next().unwrap_or("").trim(),
        };
        value.to_owned()
    };
    assignments(config).map(|(section, key, raw)| (section, key, value(raw))).collect()
}

/// The same with the value as written. The names are case-insensitive, and lowercase here, but not what a section header
/// has in quotes. A header may share its line with an assignment. A key by itself is one that is true.
pub(crate) fn assignments(config: &str) -> impl Iterator<Item = (String, String, &str)> {
    let mut section = String::new();
    // Git skips the mark that some editors write at the start.
    config.strip_prefix('\u{feff}').unwrap_or(config).lines().filter_map(move |line| {
        let mut rest = line.trim();
        if let Some(header) = rest.strip_prefix('[') {
            let (name, after) = header.split_at(header_end(header));
            let after = after.strip_prefix(']').unwrap_or(after);
            let (name, quoted) = name.split_at(name.find('"').unwrap_or(name.len()));
            section = format!("{}{quoted}", name.trim_start().to_ascii_lowercase()).trim_end().to_owned();
            rest = after.trim();
        }
        let (key, after) = rest.split_at(rest.find(['=', '#', ';']).unwrap_or(rest.len()));
        let value = after.strip_prefix('=').unwrap_or("true");
        (!key.is_empty()).then(|| (section.clone(), key.trim().to_ascii_lowercase(), value))
    })
}

/// Where the `]` of a section's header is, or the end. A name in quotes can hold one, too.
fn header_end(header: &str) -> usize {
    let (mut quoted, mut escaped) = (false, false);
    let ends = |(_, c): &(usize, char)| {
        let plain = !std::mem::take(&mut escaped);
        match c {
            '\\' if quoted && plain => escaped = true,
            '"' if plain => quoted = !quoted,
            _ => {}
        }
        *c == ']' && !quoted
    };
    header.char_indices().find(ends).map_or(header.len(), |(at, _)| at)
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

    /// Git skips a mark at the start, and a `]` in quotes belongs to the name.
    #[test]
    fn the_name_of_a_section_can_hold_a_bracket() {
        let text = "\u{feff}[core] a = 1\n[x \"b]\\\"]\"] c = 2\n\td = 3\n[Y ] e = 4\n[z \"open]\nf = 5\n";
        let found: Vec<_> = assignments(text).map(|(section, key, _)| format!("{section}.{key}")).collect();
        assert_eq!(found, ["core.a", "x \"b]\\\"]\".c", "x \"b]\\\"]\".d", "y.e", "z \"open].f"]);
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
    fn a_directory_that_a_path_enters_and_leaves_again_is_kept_but_not_what_is_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandbox(dir.path());
        let root = sb.root();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("a/b/c")).unwrap();
        std::os::unix::fs::symlink("a/b/c", root.join("link")).unwrap();
        for (setting, kept) in [
            ("[core]\nhooksPath = a/b/../../hooks", &["a", "a/b"][..]),
            ("[core]\nhooksPath = link/../../hooks", &["a", "a/b", "a/b/c"]),
            ("[core]\nhooksPath = none/../hooks", &["none"]),
            ("[include]\npath = ../a/../settings", &["a"]),
            ("[core]\nhooksPath = hooks", &[]),
        ] {
            fs::write(root.join(".git/config"), setting).unwrap();
            let found = collect_for(&sb, &root.join("src/file"), &no_env);
            for path in ["a", "a/b", "a/b/c", "none"] {
                assert_eq!(
                    found.touches(&root.join(path)),
                    kept.contains(&path),
                    "{setting}, {path}: {found:?}"
                );
                assert!(!found.touches(&root.join(path).join("file")), "{setting}, in {path}: {found:?}");
            }
        }
    }

    /// Git follows links wherever it reads or runs something.
    #[test]
    fn what_a_link_in_the_folder_of_a_repository_leads_to_is_protected() {
        use std::os::unix::fs::symlink;
        let check = |links: &[(&str, &str)], kept: &[&str]| {
            let dir = tempfile::tempdir().unwrap();
            let sb = sandbox(dir.path());
            let root = sb.root();
            for folder in
                [".git/hooks", ".husky/_", "tools/hooks", "tools/named", "tools/data", "real", "src"]
            {
                fs::create_dir_all(root.join(folder)).unwrap();
            }
            fs::write(root.join("tools/check"), "").unwrap();
            fs::write(root.join("tools/settings"), "[core]\n hooksPath = tools/named\n").unwrap();
            fs::write(root.join("tools/husky"), "[core]\n hooksPath = .husky/_\n").unwrap();
            fs::write(root.join("tools/include"), "[include]\n path = ../tools/data\n").unwrap();
            for (at, to) in links {
                let _ = fs::remove_dir_all(root.join(at));
                symlink(to, root.join(at)).unwrap();
            }
            let found = collect_for(&sb, &root.join("src/file"), &no_env);
            let all = [
                "tools/hooks/pre-commit",
                "tools/check",
                "tools/missing",
                "tools/settings",
                "tools/named/pre-commit",
                "tools/data",
                "tools/data/x",
                "tools/way",
                "real/config",
                "real/refs/heads/main",
                "src/file",
            ];
            let touched: Vec<&str> = all.into_iter().filter(|path| found.touches(&root.join(path))).collect();
            assert_eq!(touched, kept, "{links:?}");
        };
        check(&[], &[]);
        check(&[(".git", "real")], &["real/config", "real/refs/heads/main"]);
        check(&[(".git", "tools/missing")], &["tools/missing"]);
        check(&[("src/.git", "../tools/missing")], &["tools/missing"]);
        check(&[(".git/config", "../tools/settings")], &["tools/settings", "tools/named/pre-commit"]);
        check(
            &[(".git/config", "../tools/settings"), ("tools/named/pre-commit", "../check")],
            &["tools/check", "tools/settings", "tools/named/pre-commit"],
        );
        check(&[(".git/hooks", "../tools/hooks")], &["tools/hooks/pre-commit"]);
        check(
            &[(".git/hooks", "../tools/way"), ("tools/way", "hooks")],
            &["tools/hooks/pre-commit", "tools/way"],
        );
        check(&[(".git/hooks/pre-commit", "../../tools/check")], &["tools/check"]);
        check(&[(".git/hooks/pre-push", "../../tools/missing")], &["tools/missing"]);
        // The `pre-commit` tool keeps the hook that was there before under this name and runs it.
        check(&[(".git/hooks/pre-commit.legacy", "../../tools/check")], &["tools/check"]);
        // Git would take a file in the place of a directory. What is in it is free.
        check(&[(".git/hooks/data", "../../tools/data")], &["tools/data"]);
        check(&[(".git/config", "../tools/data")], &["tools/data"]);
        check(&[(".git/config", "../tools/include")], &["tools/data"]);
        // husky's own scripts are one level up.
        check(
            &[(".git/config", "../tools/husky"), (".husky/pre-commit", "../tools/check")],
            &["tools/check"],
        );
    }

    /// Git finds nothing behind a file. But a program can remove the file and make a directory in its place.
    #[test]
    fn what_a_file_is_in_the_way_of_is_protected() {
        let check = |at: &str, put: &dyn Fn(&Path)| {
            let dir = tempfile::tempdir().unwrap();
            let sb = sandbox(dir.path());
            let root = sb.root();
            for folder in [".git/hooks", "tools"] {
                fs::create_dir_all(root.join(folder)).unwrap();
            }
            fs::write(root.join("tools/file"), "").unwrap();
            let _ = fs::remove_dir_all(root.join(at));
            put(&root.join(at));
            let found = collect_for(&sb, &root.join("src/file"), &no_env);
            assert_eq!(found.incomplete, None, "{at}");
            for (path, protected) in [("tools/file/a", true), ("tools/file", true), ("tools/free", false)] {
                assert_eq!(found.touches(&root.join(path)), protected, "{at}, {path}: {found:?}");
            }
        };
        for (at, to) in [
            (".git", "tools/file/a/b"),
            (".git/config", "../tools/file/a/b"),
            (".git/hooks", "../tools/file/a/b"),
            (".git/hooks/pre-commit", "../../tools/file/a/b"),
        ] {
            check(at, &|at| std::os::unix::fs::symlink(to, at).unwrap());
        }
        for (at, text) in [
            (".git", "gitdir: tools/file/a/b\n"),
            (".git/commondir", "../tools/file/a/b\n"),
            (".git/config", "[core]\n hooksPath = tools/file/a/b\n"),
            (".git/config", "[include]\n path = ../tools/file/a/b\n"),
        ] {
            check(at, &|at| fs::write(at, text).unwrap());
        }
    }

    /// Git cannot use it either. But Landlock does not keep a program from closing it, planting a hook in the
    /// next call and opening it again.
    #[test]
    fn what_is_closed_to_its_owner_stops_the_search() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        if rustix::process::geteuid().is_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let sb = sandbox(dir.path());
        let root = sb.root();
        for folder in [".git/hooks", "tools/hooks", "closed", "src/.git", "home"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        let settings = "[core]\n hooksPath = tools/hooks\n[include]\n path = ../more\n";
        for (file, text) in
            [(".git/config", settings), ("more", ""), ("src/.git/config", ""), ("home/.gitconfig", "")]
        {
            fs::write(root.join(file), text).unwrap();
        }
        let env = |name: &str| (name == "HOME").then(|| root.join("home").into());
        symlink("../../closed/check", root.join(".git/hooks/pre-commit")).unwrap();
        let why = || collect_for(&sb, &root.join("src/file"), &env).incomplete;
        assert_eq!(why(), None);
        for (path, mode) in [
            (".git", 0o000),
            // Its names can be read, but nobody gets into it.
            (".git", 0o600),
            (".git/config", 0o200),
            ("more", 0o000),
            (".git/hooks", 0o000),
            // Git finds a hook by its name, so it need not list them.
            (".git/hooks", 0o300),
            (".git/hooks", 0o600),
            ("tools", 0o000),
            ("tools/hooks", 0o000),
            ("tools/hooks", 0o300),
            ("closed", 0o600),
            ("src", 0o600),
            ("src/.git", 0o000),
            ("src/.git/config", 0o000),
            ("home", 0o600),
            ("home/.gitconfig", 0o000),
        ] {
            let at = root.join(path);
            let before = fs::metadata(&at).unwrap().permissions();
            fs::set_permissions(&at, fs::Permissions::from_mode(mode)).unwrap();
            let why = why();
            fs::set_permissions(&at, before).unwrap();
            let expected = format!(
                "{path} is closed to its owner: check it before Git runs there, `chmod u+rwX` opens it"
            );
            assert_eq!(why, Some(expected), "{path} {mode:o}");
        }
    }

    #[test]
    fn only_what_is_there_and_lacks_a_mode_is_closed() {
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path();
        let (denied, elsewhere) = (rustix::io::Errno::ACCESS.into(), rustix::io::Errno::PERM.into());
        assert_eq!(closed_to_owner(&denied, here), Some(here.to_owned()));
        // Somebody has cleaned up in the meantime. The directory it was in is open.
        assert_eq!(closed_to_owner(&denied, &here.join("gone")), None);
        // The privacy settings of macOS, for one. No program can bring it about.
        assert_eq!(closed_to_owner(&elsewhere, here), None);
    }

    /// No program can open it, because it belongs to root. But one can move it away if it is in a write root.
    #[test]
    fn what_somebody_else_has_closed_is_passed_over_and_keeps_its_place() {
        let denied = |e: io::Error| e.kind() == io::ErrorKind::PermissionDenied;
        if !fs::File::open("/etc/shadow").is_err_and(denied) || !fs::metadata("/root/x").is_err_and(denied) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/root", dir.path().join("out")).unwrap();
        let mut allow = Config::default().allow;
        allow.write.push("out".into());
        let sb = Sandbox::new(dir.path(), &allow).unwrap();
        fs::create_dir_all(sb.root().join(".git/hooks")).unwrap();
        let settings = "[core]\n hooksPath = /root/hooks\n[include]\n path = /etc/shadow\n";
        fs::write(sb.root().join(".git/config"), settings).unwrap();
        std::os::unix::fs::symlink("/root/check", sb.root().join(".git/hooks/pre-commit")).unwrap();
        let found = collect_for(&sb, &sb.root().join("src/file"), &no_env);
        assert_eq!(found.incomplete, None);
        assert!(found.touches(Path::new("/root/hooks/x")) && found.touches(Path::new("/root/check")));
        assert!(!found.touches(Path::new("/root/free")));
        // A repository that nobody can use has no hooks, not even those that the global configuration names.
        assert!(!has_git(&sb, Path::new("/root")));
    }

    /// A disk or a network drive can fail. Here a name is too long, which is easier to get.
    #[test]
    fn after_an_unexpected_error_nobody_knows_where_the_hooks_are() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandbox(dir.path());
        let long = "x".repeat(300);
        fs::create_dir_all(sb.root().join(".git/hooks")).unwrap();
        let why = |settings: &str| {
            fs::write(sb.root().join(".git/config"), settings).unwrap();
            collect_for(&sb, &sb.root().join("src/file"), &no_env).incomplete
        };
        for (settings, reason) in [
            (format!("[core]\n hooksPath = {long}\n"), "cannot examine"),
            (format!("[include]\n path = ../{long}\n"), "cannot open the Git configuration file"),
        ] {
            assert_eq!(why(&settings), Some(format!("{reason} {long}")), "{settings}");
        }
        assert!(repository(&sb, &sb.root().join(&long)).incomplete.is_some());
        // Links in a circle lead nowhere, and each of them is protected.
        for (link, target) in [("a", "b"), ("b", "a")] {
            std::os::unix::fs::symlink(target, sb.root().join(".git/hooks").join(link)).unwrap();
        }
        assert_eq!(why("[core]\n hooksPath = .git/hooks/a\n"), None);
    }

    /// Whoever manages dotfiles has a link there. What it includes is looked up beside the link.
    #[test]
    fn a_global_config_that_is_a_link_is_read() {
        let outer = tempfile::tempdir().unwrap();
        let (root, home) = (outer.path().join("proj"), outer.path().join("home"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&home).unwrap();
        let text = "[core]\n hooksPath = tools/hooks\n[include]\n path = more\n";
        fs::write(outer.path().join("dotfile"), text).unwrap();
        fs::write(home.join("more"), "[core]\n hooksPath = other\n").unwrap();
        std::os::unix::fs::symlink("../dotfile", home.join(".gitconfig")).unwrap();
        let sb = sandbox(&root);
        let env = |name: &str| (name == "HOME").then(|| home.clone().into_os_string());
        let found = collect_for(&sb, sb.root(), &env);
        for hook in ["tools/hooks/pre-commit", "other/pre-commit"] {
            assert!(found.touches(&sb.root().join(hook)), "{hook}: {found:?}");
        }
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
        fs::write(
            home.join(".gitconfig"),
            "[include]\n\tpath = ~/shared.cfg\n\tpath = ../proj/step/../inc.cfg\n",
        )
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
        assert!(found.touches(&root.join("step")) && !found.touches(&root.join("step/file")));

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
