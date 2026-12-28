//! Shared by the sandbox tests: a `ToolHost` that sandboxes through the real `ader` binary
//! (the helper in production), and probes for what this machine can enforce.

#![allow(dead_code)]

pub mod repo;
pub mod task;

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use ader_config::{Config, SandboxBackend};
use ader_hooks::Redactor;
use ader_sandbox::{detect_bwrap, detect_landlock, validate_bwrap};
use ader_tools::ToolHost;

pub const HELPER: &str = env!("CARGO_BIN_EXE_ader");

/// Where the tests keep staged changes: not in the user's cache.
pub fn stage_root() -> PathBuf {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| std::env::temp_dir().join(format!("ader-test-stage-{}", std::process::id()))).clone()
}

/// `$ADER_BWRAP` (to test a bubblewrap that is not on `PATH`), else `bwrap` from the test's own
/// `PATH`. Only tests look at `PATH`; ader itself never does.
pub fn bwrap_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("ADER_BWRAP") {
        return Some(PathBuf::from(path));
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join("bwrap")).find(|p| p.is_file())
}

/// Why Landlock cannot be enforced here, if it cannot (kernel older than 6.2, not enabled).
pub fn landlock_problem() -> Option<&'static str> {
    static PROBLEM: OnceLock<Option<String>> = OnceLock::new();
    PROBLEM.get_or_init(|| detect_landlock(Path::new(HELPER)).err()).as_deref()
}

/// Why bubblewrap with overlays cannot run here, if it cannot (not installed, user namespaces
/// or overlayfs in them refused, the binary not trusted).
pub fn bwrap_problem() -> Option<&'static str> {
    static PROBLEM: OnceLock<Result<(), String>> = OnceLock::new();
    PROBLEM
        .get_or_init(|| {
            let path = bwrap_path().ok_or_else(|| "bubblewrap: `bwrap` was not found".to_owned())?;
            let real = validate_bwrap(&path, Path::new("/nonexistent-project"))?;
            std::fs::create_dir_all(stage_root()).map_err(|e| e.to_string())?;
            detect_bwrap(Path::new(HELPER), &real, &stage_root())
        })
        .as_ref()
        .err()
        .map(String::as_str)
}

/// The backends that work here, for tests that must hold for each of them.
pub fn working_backends() -> Vec<SandboxBackend> {
    let mut found = Vec::new();
    match landlock_problem() {
        None => found.push(SandboxBackend::Landlock),
        Some(why) => eprintln!("SKIPPED landlock backend: {why}"),
    }
    match bwrap_problem() {
        None => found.push(SandboxBackend::Bwrap),
        Some(why) => eprintln!("SKIPPED bwrap backend: {why}"),
    }
    found
}

/// A host for `config` whose helper is the `ader` binary. `search` replaces `PATH`.
pub fn tool_host(dir: &Path, config: &Config, redactor: Redactor, search: Option<&OsStr>) -> ToolHost {
    let search = search.map_or_else(|| std::env::var_os("PATH").unwrap_or_default(), OsStr::to_owned);
    let mut host = ToolHost::with_search_path(dir.to_path_buf(), config, redactor, &search)
        .unwrap()
        .with_sandbox_helper(HELPER.into())
        .with_stage_root(stage_root());
    if let Some(bwrap) = bwrap_path() {
        host = host.with_bwrap(bwrap);
    }
    host
}

// ---- shared by the sandbox test files ----

use std::fs;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use ader_engine::{CallContext, Host, HostError};
use serde_json::{json, Value};
use tempfile::TempDir;

pub const SECRET: &str = "PRIVATE-KEY-DATA-0123456789";
/// What the program may see: the sandbox's own variables and what a shell adds.
pub const ALLOWED_ENV: [&str; 17] = [
    "npm_config_fetch_retries",
    "pnpm_config_fetch_retries",
    "PATH",
    "HOME",
    "TMPDIR",
    "TERM",
    "PWD",
    "SHLVL",
    "_",
    "OLDPWD",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "LC_COLLATE",
    "LC_TIME",
    "TZ",
];

/// A project with a git directory, a config file and a source directory, and a directory
/// outside it that holds what must stay unreadable.
pub struct Fixture {
    pub project: TempDir,
    pub outside: TempDir,
}

impl Fixture {
    pub fn new() -> Self {
        let project = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let p = project.path();
        for dir in [".git/hooks", "src", "target"] {
            fs::create_dir_all(p.join(dir)).unwrap();
        }
        fs::write(p.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(p.join(".git/config"), "[core]\n").unwrap();
        fs::write(p.join("ader.toml"), "[allow]\n").unwrap();
        fs::write(p.join("src/a.txt"), "source\n").unwrap();
        fs::write(p.join("notes.txt"), "project file\n").unwrap();
        fs::create_dir_all(outside.path().join(".ssh")).unwrap();
        fs::write(outside.path().join(".ssh/id_rsa"), SECRET).unwrap();
        Self { project, outside }
    }

    pub fn root(&self) -> &Path {
        self.project.path()
    }

    pub fn outside(&self) -> &Path {
        self.outside.path()
    }

    pub fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.root().join(rel)).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        delete_removed(self.root());
    }
}

/// Deletes what ader took away and closed. A temporary directory cannot do that itself: it needs a permission for each
/// directory, and an open file for each level.
pub fn delete_removed(root: &Path) {
    let removed = root.join(".ader/removed");
    if removed.exists() {
        for (program, how) in [("chmod", ["-R", "u+rwX"]), ("rm", ["-r", "-f"])] {
            let _ = std::process::Command::new(program).args(how).arg(&removed).status();
        }
    }
}

pub fn host(dir: &Path, backend: SandboxBackend, tweak: impl FnOnce(&mut Config)) -> ToolHost {
    let mut config = Config::default();
    config.sandbox.backend = backend;
    // A test that starts its own test program again, to see that everything holds with commits as well.
    if std::env::var_os("ADER_TEST_COMMITS").is_some() {
        config.sandbox.git = ader_config::GitAccess::Commit;
    }
    config.allow.exec = vec!["sh".into()];
    tweak(&mut config);
    tool_host(dir, &config, Redactor::default(), None)
}

pub fn call(h: &ToolHost, args: Value) -> Result<Value, HostError> {
    call_tool(h, "exec", args)
}

pub fn call_tool(h: &ToolHost, tool: &str, args: Value) -> Result<Value, HostError> {
    let cancel = AtomicBool::new(false);
    h.call(tool, args, &CallContext::new(Instant::now() + Duration::from_secs(60), &cancel))
}

/// `sh -c script`; the result object. A refused call (a violation) is shown as code -2 with the
/// message, so that "did not work" assertions hold for it as well.
pub fn sh(h: &ToolHost, script: &str) -> Value {
    match call(h, json!({"cmd": "sh", "args": ["-c", script], "timeout_s": 20})) {
        Ok(result) => result,
        Err(e) => json!({"code": -2, "violation": e.message, "rule": e.fields.get("rule")}),
    }
}

pub fn code(result: &Value) -> i64 {
    result["code"].as_i64().unwrap_or(-1)
}

pub fn on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(program).is_file()))
}

/// Runs `body` once per working backend.
pub fn each_backend(body: impl Fn(SandboxBackend)) {
    let backends = working_backends();
    if backends.is_empty() {
        eprintln!("SKIPPED: neither Landlock nor bubblewrap works here; no sandbox test ran");
    }
    for backend in backends {
        eprintln!("backend {backend:?}");
        body(backend);
    }
}

/// The Landlock ABI of this kernel (0 when there is none), asked of the kernel directly and not of
/// ader: `landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)`, syscall 444 on every
/// architecture that has Landlock. `None` when perl cannot tell.
pub fn kernel_landlock_abi() -> Option<u8> {
    static ABI: OnceLock<Option<u8>> = OnceLock::new();
    *ABI.get_or_init(|| {
        let out = std::process::Command::new("perl")
            .args(["-e", "my $v = syscall(444, 0, 0, 1); print $v < 0 ? 0 : $v;"])
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    })
}

/// Whether a program under `backend` can create a pathname UNIX socket: bubblewrap leaves them
/// alone, native Landlock needs ABI 9 (at most `cap`, if one is forced) to scope them.
pub fn unix_sockets_expected(backend: SandboxBackend, cap: Option<u8>) -> bool {
    match backend {
        SandboxBackend::Landlock => {
            let abi = kernel_landlock_abi().expect("the kernel's Landlock ABI");
            cap.map_or(abi, |c| abi.min(c)) >= 9
        }
        _ => true,
    }
}
