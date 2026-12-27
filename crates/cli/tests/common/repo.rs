//! A real repository as the project, for the tests of programs that commit.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use ader_config::{Config, GitAccess, SandboxBackend};
use ader_tools::ToolHost;
use serde_json::Value;
use tempfile::TempDir;

/// Prints why, and says that the test cannot run here.
pub fn cannot_run() -> bool {
    let why = super::bwrap_problem().or((!super::on_path("git")).then_some("git was not found"));
    if let Some(why) = why {
        eprintln!("SKIPPED bwrap backend: {why}");
    }
    why.is_some()
}

/// `git` outside the sandbox, as the user runs it.
pub fn git_in(dir: &Path, args: &[&str]) -> Output {
    let mut command = Command::new("git");
    command.current_dir(dir).args(args);
    for (name, value) in identity() {
        command.env(name, value);
    }
    command.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().unwrap()
}

/// Its output, without the line end. It has to work.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = git_in(dir, args);
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
}

/// For the user and for programs: whoever runs the tests may have no name in their settings.
fn identity() -> Vec<(String, String)> {
    let name = |who: &str, what: &str, value: &str| (format!("GIT_{who}_{what}"), value.to_owned());
    let both = ["AUTHOR", "COMMITTER"]
        .map(|who| [name(who, "NAME", "Test"), name(who, "EMAIL", "test@example.org")]);
    both.into_iter().flatten().chain([("GIT_EDITOR".to_owned(), "true".to_owned())]).collect()
}

pub struct Repo {
    /// Holds the project and what a test puts next to it.
    pub base: TempDir,
    pub root: PathBuf,
}

impl Repo {
    /// An empty repository on `main`.
    pub fn empty(options: &[&str]) -> Self {
        let base = TempDir::new().unwrap();
        let root = base.path().canonicalize().unwrap().join("project");
        fs::create_dir(&root).unwrap();
        git(&root, &[&["init", "-q", "-b", "main"], options].concat());
        Self { base, root }
    }

    /// One with a commit of `a.txt` and `dir/b.txt`.
    pub fn new(options: &[&str]) -> Self {
        let repo = Self::empty(options);
        repo.write("a.txt", "one\n");
        repo.write("dir/b.txt", "two\n");
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", "first"]);
        repo
    }

    pub fn write(&self, name: &str, text: &str) {
        let path = self.root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    pub fn read(&self, name: &str) -> String {
        fs::read_to_string(self.root.join(name)).unwrap()
    }

    pub fn git(&self, args: &[&str]) -> String {
        git(&self.root, args)
    }

    /// Programs may commit.
    pub fn host(&self) -> ToolHost {
        host(&self.root, |_| {})
    }

    /// Runs `script` in a shell that may commit.
    pub fn sh(&self, script: &str) -> Value {
        super::sh(&self.host(), script)
    }

    /// Everything in `.git`, with what each file holds.
    pub fn listing(&self) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
        listing(&self.root.join(".git"))
    }
}

pub fn host(root: &Path, tweak: impl FnOnce(&mut Config)) -> ToolHost {
    super::host(root, SandboxBackend::Bwrap, |config| {
        config.sandbox.git = GitAccess::Commit;
        config.sandbox.env = identity();
        tweak(config);
    })
}

pub fn listing(dir: &Path) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
    let (mut found, mut pending) = (BTreeMap::new(), vec![dir.to_owned()]);
    while let Some(path) = pending.pop() {
        let meta = fs::symlink_metadata(&path).unwrap();
        let content = if meta.is_dir() {
            pending.extend(fs::read_dir(&path).unwrap().map(|entry| entry.unwrap().path()));
            Vec::new()
        } else if meta.is_symlink() {
            fs::read_link(&path).unwrap().into_os_string().into_encoded_bytes()
        } else {
            fs::read(&path).unwrap()
        };
        found.insert(path, (meta.mode(), content));
    }
    found
}
