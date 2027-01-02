//! `[sandbox] git`: whether programs may commit (draht-dev/ader#53). Only the user's own file can allow it, because a
//! cloned repository would otherwise have commits made in the user's name by asking for them.

use std::path::Path;

use toml_edit::Item;

use crate::trust::HOW;
use crate::{describe, Config, ConfigError, Layer, SandboxBackend, Source};

pub(crate) const KEY: &str = "sandbox.git";
const VALUES: [&str; 2] = ["read", "commit"];

/// What programs in the sandbox may do with the project's Git folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GitAccess {
    /// They can look at it: `git status`, `git log`, `git diff`.
    #[default]
    Read,
    /// They can also commit and create or move branches. Settings, hooks and remotes stay as they are.
    Commit,
}

impl Source<'_> {
    pub(crate) fn sandbox_git(&self, item: &Item) -> Result<GitAccess, ConfigError> {
        match self.string(item, KEY)?.as_str() {
            "read" => Ok(GitAccess::Read),
            "commit" => Ok(GitAccess::Commit),
            _ => Err(self.error(
                item.span(),
                Some(KEY),
                format!("expected one of {}, got {}", VALUES.join(", "), describe(item)),
            )),
        }
    }
}

/// A project file never allows commits by itself, also where the global file does not mention them. Where it does,
/// [`no_more`] compares the two.
pub(crate) fn check(
    global: Option<&Layer>,
    global_path: Option<&Path>,
    project: &Layer,
    project_path: &Path,
) -> Result<(), ConfigError> {
    let decided = global.is_some_and(|g| g.set.contains_key(KEY));
    match project.set.get(KEY) {
        Some(line) if !decided && project.config.sandbox.git == GitAccess::Commit => Err(ConfigError {
            path: project_path.to_path_buf(),
            line: *line,
            field: Some(KEY.to_owned()),
            message: format!(
                "a project file cannot let programs commit by itself: set `git = \"commit\"` under [sandbox] in the \
                 global file{} instead. {HOW}",
                global_path.map_or(String::new(), |p| format!(" {}", p.display()))
            ),
            loosens: true,
            global_lookup: false,
        }),
        _ => Ok(()),
    }
}

pub(crate) fn no_more(global: &GitAccess, project: &GitAccess) -> Option<String> {
    (*global == GitAccess::Read && *project == GitAccess::Commit)
        .then(|| "`commit` lets programs change the repository, but the global value is `read`".to_owned())
}

/// The line of [`Config::prompt_section`] about this. Empty when these settings let no program commit, so that such a
/// task has the prefix it always had. Landlock cannot hold changes back until they are checked.
pub(crate) fn prompt_line(config: &Config) -> &'static str {
    let landlock = config.sandbox.backend == SandboxBackend::Landlock;
    if config.sandbox.git == GitAccess::Read || config.allow.exec.is_empty() || landlock {
        return "";
    }
    "- Git: programs can commit and create or switch branches. Do it only when the task or the project's instructions \
     ask for it. Git knows the author, so do not set one. Settings, hooks, remotes, existing tags and stashes stay as they are.\n"
}
