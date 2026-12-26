//! What the user can write into which file when there is no bubblewrap that ader can use.

use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde_json::json;

/// The user's own file, and where a `bwrap` may be that ader does not use by itself.
#[derive(Debug)]
pub struct BwrapAdvice {
    /// As a message names it.
    pub file: String,
    /// `PATH` as it is set: where its links lead can change with the next update.
    search: Vec<PathBuf>,
}

impl Default for BwrapAdvice {
    fn default() -> Self {
        Self::new(None, OsStr::new(""))
    }
}

impl BwrapAdvice {
    pub fn new(global_file: Option<&Path>, search_path: &OsStr) -> Self {
        let home = env::var_os("HOME").map(PathBuf::from).filter(|home| home.is_absolute());
        let file = global_file.map_or("the global ader.toml".to_owned(), |file| {
            let below = home.and_then(|home| file.strip_prefix(home).ok().map(Path::to_owned));
            below.map_or(file.display().to_string(), |rest| format!("~/{}", rest.display()))
        });
        Self { file, search: env::split_paths(search_path).collect() }
    }

    /// `configured`: what `bwrap_path` says now.
    pub fn text(&self, configured: Option<&Path>, project_root: &Path) -> String {
        // Written as JSON does it, which TOML reads.
        let line =
            |(path, _): (PathBuf, PathBuf)| Some(format!(": `bwrap_path = {}`", json!(path.to_str()?)));
        let line = self.on_path(project_root).and_then(line).unwrap_or_default();
        let what = if configured.is_some() { "correct" } else { "install bubblewrap, or set" };
        format!("{what} `bwrap_path` under [sandbox] in {}{line}", self.file)
    }

    /// The same when `configured`, which is the file `real`, did not work: it may be another program. Nothing unless
    /// `PATH` leads to another file, because then bubblewrap itself does not work here.
    pub fn instead(&self, configured: Option<&Path>, real: &Path, project_root: &Path) -> Option<String> {
        let (_, other) = self.on_path(project_root).filter(|_| configured.is_some())?;
        (other != real).then(|| self.text(configured, project_root))
    }

    /// The first usable `bwrap` on `PATH` and the file it leads to. It is only looked at, never run.
    fn on_path(&self, project_root: &Path) -> Option<(PathBuf, PathBuf)> {
        self.search.iter().map(|dir| dir.join("bwrap")).find_map(|path| {
            let real = ader_sandbox::validate_bwrap(&path, project_root).ok()?;
            Some((path, real))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn a_bwrap_on_path_is_shown_as_the_line_to_copy_unless_the_project_could_have_put_it_there() {
        let (project, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        for dir in [&project, &other] {
            fs::write(dir.path().join("bwrap"), "").unwrap();
            fs::set_permissions(dir.path().join("bwrap"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = env::join_paths([project.path(), other.path()]).unwrap();
        let advice = BwrapAdvice::new(Some(Path::new("/etc/x/ader.toml")), &path);
        let line =
            format!("in /etc/x/ader.toml: `bwrap_path = \"{}\"`", other.path().join("bwrap").display());
        assert!(advice.text(None, project.path()).ends_with(&line), "{}", advice.text(None, project.path()));
        let none = BwrapAdvice::default().text(None, project.path());
        assert!(none.starts_with("install") && !none.contains('='), "{none}");

        // The line can be copied, whatever the folder is called.
        let quoted = other.path().join("a \"b\" \\c");
        fs::create_dir(&quoted).unwrap();
        fs::copy(other.path().join("bwrap"), quoted.join("bwrap")).unwrap();
        let text = BwrapAdvice::new(None, quoted.as_os_str()).text(None, project.path());
        assert!(text.ends_with("/a \\\"b\\\" \\\\c/bwrap\"`"), "{text}");
    }
}
