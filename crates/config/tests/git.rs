//! `[sandbox] git`: who may set it, and what the model is told.

use std::fs;
use std::path::PathBuf;

use ader_config::{Config, ConfigError, GitAccess};

const COMMIT: &str = "[sandbox]\ngit = \"commit\"\n";
const READ: &str = "[sandbox]\ngit = \"read\"\n";

/// `None` stands for a file that does not exist.
fn load(global: Option<&str>, project: Option<&str>) -> Result<Config, ConfigError> {
    let dir = tempfile::tempdir().unwrap();
    let write = |path: PathBuf, text: Option<&str>| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        if let Some(text) = text {
            fs::write(path, text).unwrap();
        }
    };
    let file = dir.path().join("home/ader.toml");
    write(file.clone(), global);
    write(dir.path().join("project/ader.toml"), project);
    Config::load_layered(Some(&file), &dir.path().join("project"))
}

#[test]
fn only_the_global_file_lets_programs_commit() {
    for (global, project, expected) in [
        (None, None, GitAccess::Read),
        (None, Some(READ), GitAccess::Read),
        (Some(""), Some(""), GitAccess::Read),
        (Some(COMMIT), None, GitAccess::Commit),
        (Some(COMMIT), Some(""), GitAccess::Commit),
        (Some(COMMIT), Some(COMMIT), GitAccess::Commit),
        (Some(COMMIT), Some(READ), GitAccess::Read),
    ] {
        let config = load(global, project).unwrap();
        assert_eq!(config.sandbox.git, expected, "global {global:?}, project {project:?}");
    }
}

#[test]
fn a_project_file_cannot_switch_commits_on() {
    for global in [None, Some(""), Some("[sandbox]\nbackend = \"bwrap\"\n"), Some(READ)] {
        let error = load(global, Some(COMMIT)).unwrap_err();
        assert!(error.loosens, "global {global:?}: {error}");
        assert_eq!((error.field.as_deref(), error.line), (Some("sandbox.git"), Some(2)), "{error}");
    }
    // Without the place of a global file as well.
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("ader.toml"), COMMIT).unwrap();
    assert!(Config::load(dir.path()).unwrap_err().loosens);
    assert!(Config::load_layered(None, dir.path()).unwrap_err().loosens);
}

#[test]
fn another_value_is_an_error() {
    for value in ["\"write\"", "true", "\"\"", "\"Commit\""] {
        let error = load(Some(&format!("[sandbox]\ngit = {value}\n")), None).unwrap_err();
        assert_eq!(error.field.as_deref(), Some("sandbox.git"), "{value}: {error}");
    }
}

/// The section is part of the cached prompt prefix.
#[test]
fn the_prompt_changes_by_one_line_and_only_when_programs_can_commit() {
    let exec = "[allow]\nexec = [\"git\"]\n";
    let prompt = |text: String| load(Some(&text), None).unwrap().prompt_section();
    let before = prompt(exec.to_owned());
    assert_eq!(prompt(format!("{exec}{READ}")), before);
    assert_eq!(prompt(COMMIT.to_owned()), prompt(String::new()), "no program can start");
    let landlock = format!("{exec}{COMMIT}backend = \"landlock\"\n");
    assert_eq!(prompt(landlock), before, "commits need bubblewrap");

    let after = prompt(format!("{exec}{COMMIT}"));
    let added: Vec<&str> = after.lines().filter(|line| !before.contains(line)).collect();
    assert!(matches!(added[..], [line] if line.starts_with("- Git: programs can commit")), "{after}");
    // Otherwise a model makes one up now and then, and the commit does not carry the user's name.
    assert!(added[0].contains("do not set one"), "{after}");
    assert_eq!(after.replace(&format!("{}\n", added[0]), ""), before);
}
