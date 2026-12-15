//! Shared by the integration tests: a `ToolHost` that sandboxes through the crate's helper
//! binary, and probes for what this machine can enforce.

#![allow(dead_code)]

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use ader_config::{Config, SandboxBackend};
use ader_hooks::Redactor;
use ader_sandbox::{detect, Want};
use ader_tools::ToolHost;

pub const HELPER: &str = env!("CARGO_BIN_EXE_ader-sandbox-helper");

fn search_path() -> std::ffi::OsString {
    std::env::var_os("PATH").unwrap_or_default()
}

/// `$ADER_BWRAP` (to test a bubblewrap that is not on `PATH`), else `bwrap` from `PATH`.
pub fn bwrap_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("ADER_BWRAP") {
        return Some(PathBuf::from(path));
    }
    std::env::split_paths(&search_path()).map(|d| d.join("bwrap")).find(|p| p.is_file())
}

/// Why Landlock cannot be enforced here, if it cannot (kernel older than 6.2, not enabled).
pub fn landlock_problem() -> Option<&'static str> {
    static PROBLEM: OnceLock<Option<String>> = OnceLock::new();
    PROBLEM.get_or_init(|| detect(Want::Landlock, Path::new(HELPER), None, &search_path()).err()).as_deref()
}

/// Why bubblewrap cannot run here, if it cannot (not installed, user namespaces refused).
pub fn bwrap_problem() -> Option<&'static str> {
    static PROBLEM: OnceLock<Option<String>> = OnceLock::new();
    PROBLEM
        .get_or_init(|| match bwrap_path() {
            Some(path) => detect(Want::Bwrap, Path::new(HELPER), Some(&path), &search_path()).err(),
            None => Some("bubblewrap: `bwrap` was not found".into()),
        })
        .as_deref()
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

/// A host for `config` whose helper is the crate's binary. `search` replaces `PATH`.
pub fn tool_host(dir: &Path, config: &Config, redactor: Redactor, search: Option<&OsStr>) -> ToolHost {
    let search = search.map_or_else(search_path, OsStr::to_owned);
    let mut host = ToolHost::with_search_path(dir.to_path_buf(), config, redactor, &search)
        .unwrap()
        .with_sandbox_helper(HELPER.into());
    if let Some(bwrap) = bwrap_path() {
        host = host.with_bwrap(bwrap);
    }
    host
}

/// For the tests of general `exec` behaviour: the sandbox where one works (so that those tests
/// also run through it), else off, so that they do not fail on a machine without one.
pub fn general_backend() -> SandboxBackend {
    if landlock_problem().is_none() || bwrap_problem().is_none() {
        SandboxBackend::Auto
    } else {
        SandboxBackend::Off
    }
}
