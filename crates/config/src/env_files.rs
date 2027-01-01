//! `[allow] env_files`: whether `.env` files are like other files (draht-dev/ader#67). Only the user's own file can
//! allow it, because a cloned repository or another branch would otherwise get the secrets in them by asking.

use std::path::Path;

use crate::{Config, ConfigError, Layer, SandboxBackend};

pub(crate) const KEY: &str = "allow.env_files";

/// A project file never opens them by itself, also where the global file does not mention them. Where it does,
/// [`no_more`] compares the two.
pub(crate) fn check(
    global: Option<&Layer>,
    global_path: Option<&Path>,
    project: &Layer,
    project_path: &Path,
) -> Result<(), ConfigError> {
    let decided = global.is_some_and(|g| g.set.contains_key(KEY));
    match project.set.get(KEY) {
        Some(line) if !decided && project.config.allow.env_files => Err(ConfigError {
            path: project_path.to_path_buf(),
            line: *line,
            field: Some(KEY.to_owned()),
            message: format!(
                "a project file cannot open `.env` files by itself: set `env_files = true` under [allow] in the \
                 global file{} instead",
                global_path.map_or(String::new(), |p| format!(" {}", p.display()))
            ),
            loosens: true,
            global_lookup: false,
        }),
        _ => Ok(()),
    }
}

pub(crate) fn no_more(global: &bool, project: &bool) -> Option<String> {
    (!*global && *project).then(|| "`true` opens `.env` files, but the global value is `false`".to_owned())
}

/// The line of [`Config::prompt_section`] about these files and about what programs see of denied ones.
pub(crate) fn prompt_line(config: &Config) -> &'static str {
    let held = !config.allow.exec.is_empty() && config.sandbox.backend != SandboxBackend::Off;
    let patterns = config.hooks.deny.iter().any(|rule| rule.path().is_some());
    match (config.allow.env_files, held) {
        (false, true) => {
            "- `.env` files are denied, `.env.example` and the like are not. Programs get denied files and folders as empty \
             or unreadable, whatever is really in them\n"
        }
        (false, false) => "- `.env` files are denied, `.env.example` and the like are not\n",
        (true, true) if patterns => {
            "- programs get denied files and folders as empty or unreadable, whatever is really in them\n"
        }
        _ => "",
    }
}
