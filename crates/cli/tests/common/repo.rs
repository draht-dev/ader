//! A real repository as the project, for the tests of programs that commit.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};

use ader_config::{Config, GitAccess, SandboxBackend};
use ader_hooks::Redactor;
use ader_tools::ToolHost;
use serde_json::{json, Value};
use tempfile::TempDir;

/// Prints why, and says that the test cannot run here.
pub fn cannot_run() -> bool {
    let why = super::bwrap_problem().or((!super::on_path("git")).then_some("git was not found"));
    if let Some(why) = why {
        eprintln!("SKIPPED bwrap backend: {why}");
    }
    why.is_some()
}

/// `git` in `dir`. A hook that runs the tests has `GIT_DIR` and others set, and they would lead to its repository.
pub fn git_command(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(dir);
    for (name, _) in env::vars_os().filter(|(name, _)| name.as_encoded_bytes().starts_with(b"GIT_")) {
        command.env_remove(name);
    }
    command
}

/// `git` outside the sandbox, as the user runs it.
pub fn git_in(dir: &Path, args: &[&str]) -> Output {
    let mut command = git_command(dir);
    command.args(args);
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

/// As a word of a shell script.
fn quoted(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', r"'\''"))
}

/// For the user and for programs: whoever runs the tests may have no name in their settings.
fn identity() -> Vec<(String, String)> {
    let name = |who: &str, what: &str, value: &str| (format!("GIT_{who}_{what}"), value.to_owned());
    let both = ["AUTHOR", "COMMITTER"]
        .map(|who| [name(who, "NAME", "Test"), name(who, "EMAIL", "test@example.org")]);
    both.into_iter().flatten().chain([("GIT_EDITOR".to_owned(), "true".to_owned())]).collect()
}

/// How a repository can keep its references and name its objects.
pub const FORMATS: [&[&str]; 4] = [
    &[],
    &["--ref-format=reftable"],
    &["--object-format=sha256"],
    &["--ref-format=reftable", "--object-format=sha256"],
];

/// Whether the installed Git can make a repository of that kind.
pub fn is_known(options: &[&str]) -> bool {
    let dir = TempDir::new().unwrap();
    let ok = git_in(dir.path(), &[&["init", "-q"], options].concat()).status.success();
    if !ok {
        eprintln!("SKIPPED {options:?}: this Git does not know it");
    }
    ok
}

/// Runs `test` with a repository of each kind that the installed Git knows, all at the same time.
pub fn in_every_format(test: impl Fn(&Repo) + Sync) {
    thread::scope(|scope| {
        for options in FORMATS.iter().filter(|options| is_known(options)) {
            let test = &test;
            scope.spawn(move || {
                eprintln!("format {options:?}");
                test(&Repo::new(options));
            });
        }
    });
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

    /// The same with a shell script in `dir` as `git`, for programs and for ader. It calls the installed one as `real`.
    pub fn host_with_git(&self, dir: &Path, script: &str) -> ToolHost {
        let path = env::var_os("PATH").unwrap();
        let real = env::split_paths(&path).map(|dir| dir.join("git")).find(|git| git.is_file()).unwrap();
        let script = format!("#!/bin/sh\nreal() {{ {} \"$@\"; }}\n{script}\n", quoted(&real));
        // Not written here: a program that another test starts at this moment would have it open, and then it cannot run.
        let write = ["-c", "printf %s \"$1\" > \"$2\" && chmod 755 \"$2\"", "sh", &script];
        assert!(Command::new("sh").args(write).arg(dir.join("git")).status().unwrap().success());
        let search = env::join_paths([dir.to_owned()].into_iter().chain(env::split_paths(&path))).unwrap();
        let mut config = Config::default();
        config.sandbox.backend = SandboxBackend::Bwrap;
        config.sandbox.git = GitAccess::Commit;
        config.sandbox.env = identity();
        config.allow.exec = vec!["sh".into()];
        super::tool_host(&self.root, &config, Redactor::default(), Some(&search))
    }

    /// Runs `script` in a shell that may commit.
    pub fn sh(&self, script: &str) -> Value {
        super::sh(&self.host(), script)
    }

    /// Runs `script`, which has to work and to be taken over.
    pub fn works(&self, script: &str) -> Value {
        let result = self.sh(script);
        assert_eq!((super::code(&result), result.get("discarded_changes")), (0, None), "{script}: {result}");
        self.is_sound();
        result
    }

    /// Runs `script`, and `edit` when it is done but before anything is taken over.
    pub fn during(&self, script: &str, edit: impl FnOnce()) -> Value {
        self.during_in(&self.root.join(".git"), script, edit)
    }

    /// The same for a worktree. `common` is the folder of its repository.
    pub fn during_in(&self, common: &Path, script: &str, edit: impl FnOnce()) -> Value {
        let stage = TempDir::new().unwrap();
        let host = self.host().with_stage_root(stage.path().to_owned());
        // Programs see this file as it is outside.
        let release = common.join("info/exclude");
        let wait = "touch ready.lock; until grep -q '# go' info/exclude; do sleep 0.02; done";
        let wait = format!("cd {}; {wait}", quoted(common));
        thread::scope(|scope| {
            let run = scope.spawn(|| super::sh(&host, &format!("{script}\n{wait}")));
            let start = Instant::now();
            let is_ready = || {
                let mut jobs = fs::read_dir(stage.path()).into_iter().flatten().flatten();
                jobs.any(|job| job.path().join("upper-git/ready.lock").exists())
            };
            while !is_ready() {
                assert!(!run.is_finished(), "{}", run.join().unwrap());
                assert!(start.elapsed() < Duration::from_secs(60), "the program never became ready");
                thread::sleep(Duration::from_millis(2));
            }
            edit();
            let text = fs::read_to_string(&release).unwrap_or_default();
            writeln!(OpenOptions::new().append(true).open(&release).unwrap(), "# go").unwrap();
            let result = run.join().unwrap();
            fs::write(&release, text).unwrap();
            result
        })
    }

    /// A repository that says who commits: the binary gets no variables from the test.
    pub fn with_identity() -> Self {
        let repo = Self::new(&[]);
        repo.git(&["config", "user.name", "Someone"]);
        repo.git(&["config", "user.email", "someone@example.org"]);
        repo.write(".git/info/exclude", "said-*\n");
        repo
    }

    /// Runs the real binary with a model that asks for one program. What `exec` said about it.
    pub fn binary(&self, name: &str, cmd: &str, args: &[&str]) -> Value {
        self.binary_with(name, cmd, args, "bwrap", |_| {}).0
    }

    /// The same with another backend and environment, and with what the binary printed.
    pub fn binary_with(
        &self,
        name: &str,
        cmd: &str,
        args: &[&str],
        backend: &str,
        tweak: impl FnOnce(&mut Command),
    ) -> (Value, Output) {
        let global = TempDir::new().unwrap();
        let settings = format!(
            "[allow]\nexec = [\"git\", \"sh\"]\n[sandbox]\nbackend = \"{backend}\"\ngit = \"commit\"\n"
        );
        fs::write(global.path().join("ader.toml"), settings).unwrap();
        let (call, said) = (json!({"cmd": cmd, "args": args}), format!("said-{name}"));
        let script = format!(
            "const r = await tools.exec({call}).catch((e) => ({{ violation: e.message }})); await tools.fs.write({{ path: '{said}', content: JSON.stringify(r) }});"
        );
        let out = super::task::run(&self.root, global.path(), &[&script], tweak);
        assert!(out.status.success(), "{out:?}");
        let said = self.root.join(said);
        let text = fs::read_to_string(&said).unwrap_or_else(|_| panic!("{out:?}"));
        fs::remove_file(said).unwrap();
        (serde_json::from_str(&text).unwrap(), out)
    }

    /// Git finds nothing wrong in the repository, and nothing is locked.
    pub fn is_sound(&self) {
        let checked = git_in(&self.root, &["fsck", "--strict", "--no-dangling"]);
        let said =
            String::from_utf8_lossy(&checked.stderr).into_owned() + &String::from_utf8_lossy(&checked.stdout);
        let wrong: Vec<_> = said.lines().filter(|l| !l.starts_with("notice:")).collect();
        assert!(checked.status.success() && wrong.is_empty(), "{said}");
        let left = self.listing().into_keys().find(|path| path.extension().is_some_and(|e| e == "lock"));
        // The one of the reftable format is always there in some versions.
        assert_eq!(left, None);
    }

    /// What `git status` prints for scripts.
    pub fn status(&self) -> String {
        self.git(&["status", "--porcelain"])
    }

    /// The subjects of the last commits, the last one first.
    pub fn log(&self) -> String {
        self.git(&["log", "--topo-order", "--format=%s"]).replace('\n', " ")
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
