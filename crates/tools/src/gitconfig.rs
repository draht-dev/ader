//! Git configuration that can make `git` run programs from the project, so that the files and
//! directories it names can be protected from scripts.
//!
//! Everything is a bounded text parse; git itself is never run. Read on every path check, so a
//! change by the user takes effect at once.
//!
//! Followed: `.git/config`; a `.git` file (`gitdir: <path>`, worktrees and submodules) and the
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
use std::io::Read;
use std::path::{Path, PathBuf};

use ader_hooks::open_regular;

use crate::paths::Sandbox;

/// A git config file larger than this is read only up to here.
const MAX_CONFIG_BYTES: u64 = 1 << 20;

/// What scripts must not change, all inside the project.
#[derive(Debug, Default)]
pub struct GitPaths {
    /// Hooks directories and the directories that matter next to them: protected with
    /// everything below them.
    pub dirs: Vec<PathBuf>,
    /// Config files that are included from a git config.
    pub files: Vec<PathBuf>,
}

impl GitPaths {
    /// Whether a write, removal or rename at `path` touches one of them: the path itself, what
    /// is below a directory, or a directory above (moving it away would free the name).
    pub fn touches(&self, path: &Path) -> bool {
        let related = |p: &PathBuf| path.starts_with(p) || p.starts_with(path);
        self.dirs.iter().any(related) || self.files.iter().any(related)
    }
}

pub fn collect(sb: &Sandbox, env: &dyn Fn(&str) -> Option<OsString>) -> GitPaths {
    let root = sb.root();
    let mut configs: Vec<PathBuf> = Vec::new();
    let mut found = GitPaths::default();

    // The project's own git directory.
    let dot_git = root.join(".git");
    let git_dir = match fs::metadata(&dot_git) {
        Ok(meta) if meta.is_dir() => Some(dot_git),
        Ok(meta) if meta.is_file() => read_text(&dot_git)
            .as_deref()
            .and_then(gitdir_line)
            .and_then(|line| resolve_in(sb, root, &line, env)),
        _ => None,
    };
    if let Some(dir) = git_dir {
        let common = read_text(&dir.join("commondir"))
            .and_then(|text| text.lines().next().map(|l| l.trim().to_owned()))
            .filter(|line| !line.is_empty())
            .and_then(|line| resolve_in(sb, &dir, &line, env))
            .unwrap_or_else(|| dir.clone());
        configs.push(common.join("config"));
        configs.push(dir.join("config"));
        configs.push(dir.join("config.worktree"));
        found.dirs.extend([dir, common].into_iter().filter(|d| d.starts_with(root)));
    }

    // The user's global config.
    configs.extend(global_configs(env));
    configs.dedup();

    let mut hooks_dirs = Vec::new();
    for config in configs {
        let Some(text) = read_text(&config) else { continue };
        hooks_dirs.extend(hooks_path_setting(&text).and_then(|v| resolve_in(sb, root, &v, env)));
        let base = config.parent().unwrap_or(root).to_path_buf();
        for include in include_paths(&text) {
            let Some(target) = resolve_in(sb, &base, &include, env) else { continue };
            // One level: what the included file includes is not followed.
            if let Some(text) = read_text(&target) {
                hooks_dirs.extend(hooks_path_setting(&text).and_then(|v| resolve_in(sb, root, &v, env)));
            }
            if target.starts_with(root) {
                found.files.push(target);
            }
        }
    }
    for dir in hooks_dirs.into_iter().filter(|d| d.starts_with(root)) {
        // husky keeps the hooks in `_` as stubs that run the scripts one level up.
        let parent = dir.parent().filter(|p| dir.file_name().is_some_and(|n| n == "_") && *p != root);
        found.dirs.extend(parent.map(Path::to_path_buf));
        found.dirs.push(dir);
    }
    found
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

/// Reads a config-like file without blocking on a FIFO and without following a final symlink;
/// at most [`MAX_CONFIG_BYTES`]. `None` when it is missing, not a regular file or unreadable.
fn read_text(path: &Path) -> Option<String> {
    let file = open_regular(OpenOptions::new().read(true), path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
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
        let found = collect(&sb, &env);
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
        let found = collect(&sb, &env);
        assert!(found.touches(&root.join("only-hooks/x")));
        assert!(!found.touches(&root.join("xdg-hooks/x")) && !found.touches(&root.join("inc.cfg")));
    }

    #[test]
    fn a_global_config_that_is_a_fifo_is_skipped_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("global");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let root = dir.path().join("p");
            fs::create_dir_all(&root).unwrap();
            let sb = sandbox(&root);
            let value = fifo.into_os_string();
            let env = move |name: &str| (name == "GIT_CONFIG_GLOBAL").then(|| value.clone());
            let _ = tx.send(collect(&sb, &env).dirs.len());
        });
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(10)).expect("blocked"), 0);
    }
}
