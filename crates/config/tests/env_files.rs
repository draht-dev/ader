//! `[allow] env_files` (#67): who may set it, which files it is about, and what the model is told.

use std::fs;
use std::path::{Path, PathBuf};

use ader_config::{is_env_file, Config, ConfigError};

const OPEN: &str = "[allow]\nenv_files = true\n";
const CLOSED: &str = "[allow]\nenv_files = false\n";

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
fn only_the_global_file_opens_env_files() {
    for (global, project, expected) in [
        (None, None, false),
        (None, Some(CLOSED), false),
        (Some(OPEN), None, true),
        (Some(OPEN), Some(""), true),
        (Some(OPEN), Some(OPEN), true),
        (Some(OPEN), Some(CLOSED), false),
    ] {
        let config = load(global, project).unwrap();
        assert_eq!(config.allow.env_files, expected, "global {global:?}, project {project:?}");
    }
    for global in [None, Some(""), Some("[allow]\nread = [\".\"]\n"), Some(CLOSED)] {
        let error = load(global, Some(OPEN)).unwrap_err();
        assert!(error.loosens, "global {global:?}: {error}");
        assert_eq!((error.field.as_deref(), error.line), (Some("allow.env_files"), Some(2)), "{error}");
    }
    // Without the place of a global file as well.
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("ader.toml"), OPEN).unwrap();
    assert!(Config::load(dir.path()).unwrap_err().loosens);
    assert!(Config::load_layered(None, dir.path()).unwrap_err().loosens);
}

#[test]
fn a_name_says_whether_a_file_is_there_to_be_shared() {
    for name in [".env", ".ENV", ".env.local", ".env.production", ".env.example.local", ".env.", ".env.keys"]
    {
        assert!(is_env_file(name.as_bytes()), "{name}");
    }
    for name in [
        ".env.example",
        ".env.local.Example",
        ".env.sample",
        ".env.dist",
        ".envrc",
        "env",
        "a.env",
        ".environment",
    ] {
        assert!(!is_env_file(name.as_bytes()), "{name}");
    }
}

#[test]
fn the_prompt_says_what_is_denied_and_what_programs_see_of_it() {
    let prompt = |text: &str| Config::parse(text, Path::new("ader.toml")).unwrap().prompt_section();
    let (files, programs) = ("`.env` files are denied", "cannot read or change denied files");
    for (text, denied, seen) in [
        ("", true, false),
        ("[allow]\nexec = [\"sh\"]\n", true, true),
        ("[allow]\nexec = [\"sh\"]\n[sandbox]\nbackend = \"off\"\n", true, false),
        ("[allow]\nexec = [\"sh\"]\nenv_files = true\n", false, false),
        ("[allow]\nexec = [\"sh\"]\nenv_files = true\n[hooks]\ndeny = [\"git push*\"]\n", false, false),
        ("[allow]\nexec = [\"sh\"]\nenv_files = true\n[hooks]\ndeny = [\"a/b\"]\n", false, true),
    ] {
        let section = prompt(text);
        let lower = section.to_lowercase();
        assert_eq!(
            (section.contains(files), lower.contains(programs)),
            (denied, seen),
            "{text:?}: {section}"
        );
    }
}
