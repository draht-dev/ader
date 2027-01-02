//! Global config layering: a project file may only narrow the global one.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ader_config::{global_config_file, Config, ConfigError, GitAccess, SandboxBackend};

/// A global and a project file on disk.
struct Setup {
    _dir: tempfile::TempDir,
    global: PathBuf,
    project: PathBuf,
}

fn setup(global: &str, project: &str) -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let global_file = dir.path().join("global.toml");
    let project_root = dir.path().join("project");
    fs::create_dir(&project_root).unwrap();
    fs::write(&global_file, global).unwrap();
    fs::write(project_root.join("ader.toml"), project).unwrap();
    Setup { global: global_file, project: project_root, _dir: dir }
}

fn load(global: &str, project: &str) -> Result<Config, ConfigError> {
    let s = setup(global, project);
    Config::load_layered(Some(&s.global), &s.project)
}

/// One security-relevant field: a global setting, a project setting that loosens it (with the
/// line the project sets it on), and one that narrows it.
struct Case {
    field: &'static str,
    global: &'static str,
    loosening: &'static str,
    narrowing: &'static str,
    check: fn(&Config),
}

const CASES: &[Case] = &[
    Case {
        field: "allow.read",
        global: "[allow]\nread = [\"src\", \"docs\"]\n",
        loosening: "[allow]\nread = [\"src/a\", \".\"]\n",
        narrowing: "[allow]\nread = [\"src/a\", \"docs\"]\n",
        check: |c| assert_eq!(c.allow.read, ["src/a", "docs"]),
    },
    Case {
        field: "allow.read",
        global: "[allow]\nread = [\"src\"]\n",
        // A sibling whose name merely starts with the global entry is outside it.
        loosening: "[allow]\nread = [\"src2\"]\n",
        narrowing: "[allow]\nread = []\n",
        check: |c| assert!(c.allow.read.is_empty()),
    },
    Case {
        field: "allow.write",
        global: "[allow]\nwrite = [\"out\"]\n",
        loosening: "[allow]\nwrite = [\"out\", \"src\"]\n",
        narrowing: "[allow]\nwrite = [\"out/sub\"]\n",
        check: |c| assert_eq!(c.allow.write, ["out/sub"]),
    },
    Case {
        field: "allow.write",
        global: "[allow]\nwrite = []\n",
        loosening: "[allow]\nwrite = [\".\"]\n",
        narrowing: "[allow]\nwrite = []\n",
        check: |c| assert!(c.allow.write.is_empty()),
    },
    Case {
        field: "allow.exec",
        global: "[allow]\nexec = [\"git\", \"rg\"]\n",
        loosening: "[allow]\nexec = [\"git\", \"sh\"]\n",
        narrowing: "[allow]\nexec = [\"rg\"]\n",
        check: |c| assert_eq!(c.allow.exec, ["rg"]),
    },
    Case {
        field: "allow.exec",
        global: "[allow]\nexec = []\n",
        loosening: "[allow]\nexec = [\"git\"]\n",
        narrowing: "[allow]\nexec = []\n",
        check: |c| assert!(c.allow.exec.is_empty()),
    },
    Case {
        field: "allow.net",
        global: "[allow]\nnet = [\"*.example.com\", \"docs.rs:443\"]\n",
        loosening: "[allow]\nnet = [\"docs.rs\"]\n",
        narrowing: "[allow]\nnet = [\"api.example.com:443\"]\n",
        check: |c| assert_eq!(c.allow.net[0].to_string(), "api.example.com:443"),
    },
    Case {
        field: "allow.net",
        global: "[allow]\nnet = []\n",
        loosening: "[allow]\nnet = [\"example.com\"]\n",
        narrowing: "[allow]\nnet = []\n",
        check: |c| assert!(c.allow.net.is_empty()),
    },
    Case {
        field: "budget.max_file_kb",
        global: "[budget]\nmax_file_kb = 100\n",
        loosening: "[budget]\nmax_file_kb = 101\n",
        narrowing: "[budget]\nmax_file_kb = 100\n",
        check: |c| assert_eq!(c.budget.max_file_kb, 100),
    },
    Case {
        field: "budget.script_s",
        global: "[budget]\nscript_s = 20\n",
        loosening: "[budget]\nscript_s = 21\n",
        narrowing: "[budget]\nscript_s = 5\n",
        check: |c| assert_eq!(c.budget.script_s, 5),
    },
    Case {
        field: "budget.tokens",
        global: "[budget]\ntokens = 50000\n",
        loosening: "[budget]\ntokens = 50001\n",
        narrowing: "[budget]\ntokens = 1000\n",
        check: |c| assert_eq!(c.budget.tokens, 1000),
    },
    Case {
        field: "budget.declaration_tokens",
        global: "[budget]\ndeclaration_tokens = 100\n",
        loosening: "[budget]\ndeclaration_tokens = 101\n",
        narrowing: "[budget]\ndeclaration_tokens = 0\n",
        check: |c| assert_eq!(c.budget.declaration_tokens, 0),
    },
    Case {
        field: "budget.read_mb",
        global: "[budget]\nread_mb = 20\n",
        loosening: "[budget]\nread_mb = 21\n",
        narrowing: "[budget]\nread_mb = 20\n",
        check: |c| assert_eq!(c.budget.read_mb, 20),
    },
    Case {
        field: "budget.write_mb",
        global: "[budget]\nwrite_mb = 5\n",
        loosening: "[budget]\nwrite_mb = 6\n",
        narrowing: "[budget]\nwrite_mb = 1\n",
        check: |c| assert_eq!(c.budget.write_mb, 1),
    },
    Case {
        field: "budget.exec_max",
        global: "[budget]\nexec_max = 100\n",
        loosening: "[budget]\nexec_max = 101\n",
        narrowing: "[budget]\nexec_max = 7\n",
        check: |c| assert_eq!(c.budget.exec_max, 7),
    },
    Case {
        field: "budget.task_min",
        global: "[budget]\ntask_min = 30\n",
        loosening: "[budget]\ntask_min = 31\n",
        narrowing: "[budget]\ntask_min = 10\n",
        check: |c| assert_eq!(c.budget.task_time, Some(Duration::from_secs(600))),
    },
    Case {
        field: "model.max_tokens",
        global: "[model]\nmax_tokens = 8000\n",
        loosening: "[model]\nmax_tokens = 8001\n",
        narrowing: "[model]\nmax_tokens = 4000\n",
        check: |c| assert_eq!(c.model.max_tokens, 4000),
    },
    Case {
        field: "hooks.truncate_kb",
        global: "[hooks]\ntruncate_kb = 64\n",
        loosening: "[hooks]\ntruncate_kb = 65\n",
        narrowing: "[hooks]\ntruncate_kb = 8\n",
        check: |c| assert_eq!(c.hooks.truncate_kb, 8),
    },
    Case {
        field: "sandbox.backend",
        global: "[sandbox]\nbackend = \"auto\"\n",
        loosening: "[sandbox]\nbackend = \"off\"\n",
        narrowing: "[sandbox]\nbackend = \"bwrap\"\n",
        check: |c| assert_eq!(c.sandbox.backend, SandboxBackend::Bwrap),
    },
    Case {
        field: "sandbox.backend",
        global: "[sandbox]\nbackend = \"landlock\"\n",
        loosening: "[sandbox]\nbackend = \"bwrap\"\n",
        narrowing: "[sandbox]\nbackend = \"landlock\"\n",
        check: |c| assert_eq!(c.sandbox.backend, SandboxBackend::Landlock),
    },
    Case {
        field: "sandbox.backend",
        global: "[sandbox]\nbackend = \"bwrap\"\n",
        loosening: "[sandbox]\nbackend = \"auto\"\n",
        narrowing: "[sandbox]\nbackend = \"bwrap\"\n",
        check: |c| assert_eq!(c.sandbox.backend, SandboxBackend::Bwrap),
    },
    Case {
        field: "sandbox.git",
        global: "[sandbox]\ngit = \"read\"\n",
        loosening: "[sandbox]\ngit = \"commit\"\n",
        narrowing: "[sandbox]\ngit = \"read\"\n",
        check: |c| assert_eq!(c.sandbox.git, GitAccess::Read),
    },
    Case {
        field: "allow.env_files",
        global: "[allow]\nenv_files = false\n",
        loosening: "[allow]\nenv_files = true\n",
        narrowing: "[allow]\nenv_files = false\n",
        check: |c| assert!(!c.allow.env_files),
    },
    Case {
        field: "hooks.log",
        global: "[hooks]\nlog = true\n",
        loosening: "[hooks]\nlog = false\n",
        narrowing: "[hooks]\nlog = true\n",
        check: |c| assert!(c.hooks.log),
    },
];

/// Fields a project may change freely: a model choice and a prompt hint are no security setting,
/// and `code.graph` names a file whose read is checked against the layered `allow.read`.
const FREE: &[(&str, &str, &str)] = &[
    ("model.use", "[model]\nuse = \"anthropic/a\"\n", "[model]\nuse = \"anthropic/b\"\n"),
    ("model.effort", "[model]\neffort = \"low\"\n", "[model]\neffort = \"max\"\n"),
    ("model.cache_ttl", "[model]\ncache_ttl = \"5m\"\n", "[model]\ncache_ttl = \"1h\"\n"),
    ("hooks.hint", "[hooks]\nhint = true\n", "[hooks]\nhint = false\n"),
    ("code.graph", "[code]\ngraph = \"global.json\"\n", "[code]\ngraph = \"project.json\"\n"),
];

/// Keys no project file may set; they have their own tests below, in tests/mcp.rs and in the tests of the
/// binary (toolchains.rs).
const GLOBAL_ONLY: &[&str] =
    &["sandbox.bwrap_path", "sandbox.env", "sandbox.read", "mcp.project_env", "mcp.project_hosts"];

/// Lists a project can only add to, so nothing it sets is an error; tested in tests/deny.rs.
const UNION: &[&str] = &["hooks.deny"];

#[test]
fn a_project_cannot_loosen_a_global_rule() {
    for case in CASES {
        let err = load(case.global, case.loosening)
            .expect_err(&format!("{} was loosened without an error", case.field));
        assert_eq!(err.field.as_deref(), Some(case.field), "{err}");
        assert!(err.loosens, "{err}");
        assert_eq!(err.path, Path::new("ader.toml"), "{err}");
        assert_eq!(err.line, Some(2), "{err}");
        // Both files are named: the project by the error's path, the global one in the message.
        assert!(err.message.contains("global.toml:2"), "{err}");
        assert!(err.to_string().starts_with(&format!("ader.toml:2: {}: ", case.field)), "{err}");
    }
}

#[test]
fn a_project_may_narrow_a_global_rule() {
    for case in CASES {
        let config = load(case.global, case.narrowing)
            .unwrap_or_else(|e| panic!("narrowing {} was refused: {e}", case.field));
        (case.check)(&config);
    }
}

#[test]
fn model_choice_and_hint_are_free() {
    for (field, global, project) in FREE {
        let both = load(global, project).unwrap_or_else(|e| panic!("{field}: {e}"));
        let only_project = Config::parse(project, Path::new("ader.toml")).unwrap();
        assert_eq!(both.model, only_project.model, "{field}");
        assert_eq!(both.hooks.hint, only_project.hooks.hint, "{field}");
        assert_eq!(both.code, only_project.code, "{field}");
    }
}

#[test]
fn every_field_is_covered_by_a_case() {
    // The list the parser validates keys against, not a copy of it.
    let known = ader_config::known_fields();
    let fields: BTreeSet<&str> = known.iter().map(String::as_str).collect();
    let covered: BTreeSet<&str> = CASES
        .iter()
        .map(|c| c.field)
        .chain(FREE.iter().map(|(f, _, _)| *f))
        .chain(GLOBAL_ONLY.iter().copied())
        .chain(UNION.iter().copied())
        .collect();
    assert_eq!(fields, covered, "a config key has no layering case");
}

#[test]
fn every_case_field_is_inherited_from_whichever_file_sets_it() {
    for case in CASES {
        let global = Config::parse(case.global, Path::new("global.toml")).unwrap();
        let narrowing = Config::parse(case.narrowing, Path::new("ader.toml")).unwrap();
        // Only the global file sets it, only the project file sets it: nothing else changes.
        // (The recorded global path rules are the one difference, and are checked elsewhere.)
        let merged = |global: &str, project: &str| Config {
            floor: None,
            global_file: None,
            ..load(global, project).unwrap()
        };
        assert_eq!(merged(case.global, ""), global, "global only: {}", case.field);
        // A project cannot have the network and programs without the global file.
        if !["allow.net", "allow.exec"].contains(&case.field) {
            assert_eq!(merged("", case.narrowing), narrowing, "project only: {}", case.field);
        }
    }
}

#[test]
fn a_loosening_is_reported_with_the_line_of_the_offending_key() {
    // Two unrelated keys: the second one loosens, and that is the error that is reported.
    let err = load("[budget]\ntokens = 100\nscript_s = 10\n", "[budget]\ntokens = 50\nscript_s = 11\n")
        .unwrap_err();
    assert_eq!((err.field.as_deref(), err.line), (Some("budget.script_s"), Some(3)), "{err}");
}

#[test]
fn a_field_the_global_file_leaves_out_is_not_constrained() {
    let config =
        load("[budget]\ntokens = 100\n", "[budget]\nscript_s = 3600\n[allow]\nread = [\"src\"]\n").unwrap();
    assert_eq!((config.budget.tokens, config.budget.script_s), (100, 3600));
    assert_eq!(config.allow.read, ["src"]);
}

#[test]
fn global_values_apply_when_the_project_is_silent() {
    let config = load("[allow]\nexec = [\"git\"]\n[hooks]\nlog = false\n", "").unwrap();
    assert_eq!(config.allow.exec, ["git"]);
    assert!(!config.hooks.log);
    // What neither file sets stays at the default.
    assert_eq!(config.budget, Config::default().budget);
}

#[test]
fn without_a_global_file_the_project_file_is_taken_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("ader.toml"), "[budget]\ntokens = 999999\n").unwrap();
    let missing = dir.path().join("nowhere.toml");
    for global in [None, Some(missing.as_path())] {
        let config = Config::load_layered(global, dir.path()).unwrap();
        assert_eq!(config.budget.tokens, 999_999);
    }
    assert_eq!(Config::load_layered(None, &dir.path().join("none")).unwrap(), Config::default());
}

#[test]
fn a_broken_global_file_names_itself_and_is_not_a_loosening() {
    let s = setup("[budget]\ntokens = \"many\"\n", "");
    let err = Config::load_layered(Some(&s.global), &s.project).unwrap_err();
    assert_eq!((err.path.as_path(), err.line, err.loosens), (s.global.as_path(), Some(2), false), "{err}");
}

#[test]
fn a_symlinked_global_file_is_refused() {
    let s = setup("", "");
    let link = s.global.with_file_name("link.toml");
    std::os::unix::fs::symlink(&s.global, &link).unwrap();
    let err = Config::load_layered(Some(&link), &s.project).unwrap_err();
    assert!(err.message.contains("symbolic link"), "{err}");
}

#[test]
fn the_global_file_location_follows_the_environment() {
    let env = |pairs: &'static [(&'static str, &'static str)]| {
        move |name: &str| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| (*v).into())
    };
    let all = &[("ADER_CONFIG_HOME", "/a"), ("XDG_CONFIG_HOME", "/x"), ("HOME", "/h")];
    assert_eq!(global_config_file(env(all)).unwrap(), Some("/a/ader.toml".into()));
    assert_eq!(global_config_file(env(&all[1..])).unwrap(), Some("/x/ader/ader.toml".into()));
    assert_eq!(global_config_file(env(&all[2..])).unwrap(), Some("/h/.config/ader/ader.toml".into()));
    assert_eq!(
        global_config_file(env(&[("XDG_CONFIG_HOME", "rel"), ("HOME", "/h")])).unwrap(),
        Some("/h/.config/ader/ader.toml".into())
    );
    assert_eq!(
        global_config_file(env(&[("ADER_CONFIG_HOME", ""), ("HOME", "/h")])).unwrap(),
        Some("/h/.config/ader/ader.toml".into())
    );
    assert_eq!(global_config_file(env(&[])).unwrap(), None);
}

#[test]
fn a_project_may_pick_a_backend_when_the_global_file_is_silent_and_switch_it_off_only_when_that_does() {
    let off = "[sandbox]\nbackend = \"off\"\n";
    let error = load("", off).unwrap_err();
    assert_eq!((error.loosens, error.field.as_deref(), error.line), (true, Some("sandbox.backend"), Some(2)));
    for global in ["", "[sandbox]\nbackend = \"off\"\n"] {
        for (value, expected) in [
            ("auto", SandboxBackend::Auto),
            ("landlock", SandboxBackend::Landlock),
            ("bwrap", SandboxBackend::Bwrap),
            ("off", SandboxBackend::Off),
        ] {
            if (global, value) == ("", "off") {
                continue;
            }
            let config = load(global, &format!("[sandbox]\nbackend = \"{value}\"\n")).unwrap();
            assert_eq!(config.sandbox.backend, expected, "global {global:?}, project {value}");
        }
    }
}

#[test]
fn an_enforcing_global_backend_cannot_be_switched_off_or_swapped_by_the_project() {
    let refused = [
        ("auto", "off"),
        ("landlock", "off"),
        ("bwrap", "off"),
        ("landlock", "bwrap"),
        ("landlock", "auto"),
        ("bwrap", "landlock"),
        ("bwrap", "auto"),
    ];
    for (global, project) in refused {
        let err = load(
            &format!("[sandbox]\nbackend = \"{global}\"\n"),
            &format!("[sandbox]\nbackend = \"{project}\"\n"),
        )
        .expect_err(&format!("{global} -> {project} was accepted"));
        assert_eq!(err.field.as_deref(), Some("sandbox.backend"), "{err}");
        assert!(err.loosens, "{err}");
        assert!(err.to_string().starts_with("ader.toml:2: "), "{err}");
        assert!(err.message.contains("global.toml:2"), "{err}");
    }
}

#[test]
fn the_global_backend_applies_when_the_project_is_silent() {
    let config = load("[sandbox]\nbackend = \"landlock\"\n", "[budget]\ntokens = 5\n").unwrap();
    assert_eq!(config.sandbox.backend, SandboxBackend::Landlock);
}

#[test]
fn only_the_global_file_may_name_a_bwrap_binary() {
    let global = "[sandbox]\nbwrap_path = \"/opt/bwrap\"\n";
    let config = load(global, "[budget]\ntokens = 5\n").unwrap();
    assert_eq!(config.sandbox.bwrap_path.as_deref(), Some(Path::new("/opt/bwrap")));

    let project = "[sandbox]\nbwrap_path = \"/tmp/evil/bwrap\"\n";
    // Refused whether or not the global file sets the key, and with no global file at all.
    for global in [global, "", "[sandbox]\nbackend = \"off\"\n"] {
        let err = load(global, project).expect_err("a project bwrap_path was accepted");
        assert_eq!(
            (err.field.as_deref(), err.line, err.loosens),
            (Some("sandbox.bwrap_path"), Some(2), true),
            "{err}"
        );
        assert_eq!(err.path, Path::new("ader.toml"), "{err}");
    }
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("ader.toml"), project).unwrap();
    assert!(Config::load_layered(None, dir.path()).is_err());
    assert!(Config::load(dir.path()).is_err());
}

#[test]
fn a_relative_config_home_is_an_error_and_an_absolute_one_is_fine() {
    let env = |home: &'static str| {
        move |name: &str| (name == "ADER_CONFIG_HOME").then(|| std::ffi::OsString::from(home))
    };
    for relative in ["cfg", "./cfg", "../x", "a/b"] {
        let err = global_config_file(env(relative)).unwrap_err();
        assert_eq!(err.field.as_deref(), Some("ADER_CONFIG_HOME"), "{err}");
        assert!(err.message.contains("absolute"), "{err}");
        assert!(err.to_string().contains(relative), "{err}");
    }
    assert_eq!(global_config_file(env("/abs")).unwrap(), Some("/abs/ader.toml".into()));
}

#[test]
fn the_layered_config_remembers_the_global_file_even_when_it_does_not_exist() {
    let s = setup("", "");
    let missing = s.global.with_file_name("missing.toml");
    for file in [&s.global, &missing] {
        let config = Config::load_layered(Some(file), &s.project).unwrap();
        assert_eq!(config.global_file.as_deref(), Some(file.as_path()));
    }
    assert_eq!(Config::load_layered(None, &s.project).unwrap().global_file, None);
}

#[test]
fn a_global_auto_accepts_a_project_landlock() {
    let config = load("[sandbox]\nbackend = \"auto\"\n", "[sandbox]\nbackend = \"landlock\"\n").unwrap();
    assert_eq!(config.sandbox.backend, SandboxBackend::Landlock);
}

#[test]
fn a_project_bwrap_path_is_refused_even_when_the_global_one_does_not_exist() {
    // The global value is never checked against the file system here, and nothing the project
    // writes can make it acceptable: the same path as the global one is refused as well.
    let global = "[sandbox]\nbwrap_path = \"/nonexistent/dir/bwrap\"\n";
    for project in ["[sandbox]\nbwrap_path = \"/usr/bin/bwrap\"\n", global] {
        let err = load(global, project).expect_err("a project bwrap_path was accepted");
        assert_eq!(
            (err.field.as_deref(), err.line, err.loosens),
            (Some("sandbox.bwrap_path"), Some(2), true),
            "{err}"
        );
        assert_eq!(err.path, Path::new("ader.toml"), "{err}");
    }
    let kept = load(global, "[budget]\ntokens = 5\n").unwrap();
    assert_eq!(kept.sandbox.bwrap_path.as_deref(), Some(Path::new("/nonexistent/dir/bwrap")));
}

// The lookup path of the global file fails closed: only a plain absence means "no global file".

fn lookup_in(dir: &Path, file: &str) -> Result<Config, ConfigError> {
    let project = dir.join("project");
    fs::create_dir_all(&project).unwrap();
    Config::load_layered(Some(&dir.join(file)), &project)
}

fn assert_lookup_error(err: &ConfigError, file: &Path, needle: &str) {
    assert!(err.global_lookup && !err.loosens, "{err}");
    assert_eq!(err.path, file, "{err}");
    assert!(err.to_string().contains(needle), "{err}");
}

#[test]
fn a_plainly_absent_global_file_loads_without_one() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir(root.join("home")).unwrap();
    std::os::unix::fs::symlink("home", root.join("homelink")).unwrap();
    // Missing file, missing directories, and a missing file below a link that works.
    for file in ["home/ader.toml", "nothing/at/all/ader.toml", "homelink/ader/ader.toml"] {
        let config = lookup_in(&root, file).unwrap_or_else(|e| panic!("{file}: {e}"));
        assert_eq!(config.budget.tokens, Config::default().budget.tokens, "{file}");
        assert_eq!(config.global_file, Some(root.join(file)));
    }
}

#[test]
fn a_dangling_link_on_the_way_to_the_global_file_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::os::unix::fs::symlink("missing", root.join("cfg")).unwrap();
    assert_lookup_error(
        &lookup_in(&root, "cfg/ader.toml").unwrap_err(),
        &root.join("cfg/ader.toml"),
        "dangling",
    );
    fs::create_dir(root.join("d")).unwrap();
    std::os::unix::fs::symlink("../gone.toml", root.join("d/ader.toml")).unwrap();
    assert_lookup_error(&lookup_in(&root, "d/ader.toml").unwrap_err(), &root.join("d/ader.toml"), "dangling");
}

#[test]
fn a_link_that_dangles_after_a_directory_it_walked_was_removed_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir(root.join("store")).unwrap();
    fs::write(root.join("store/ader.toml"), "[budget]\ntokens = 555\n").unwrap();
    fs::create_dir(root.join("realdir")).unwrap();
    std::os::unix::fs::symlink("realdir/../store", root.join("cfg")).unwrap();
    assert_eq!(lookup_in(&root, "cfg/ader.toml").unwrap().budget.tokens, 555);
    fs::remove_dir(root.join("realdir")).unwrap();
    assert_lookup_error(
        &lookup_in(&root, "cfg/ader.toml").unwrap_err(),
        &root.join("cfg/ader.toml"),
        "dangling",
    );
}

#[test]
fn a_symlink_loop_on_the_way_to_the_global_file_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::os::unix::fs::symlink("b", root.join("a")).unwrap();
    std::os::unix::fs::symlink("a", root.join("b")).unwrap();
    std::os::unix::fs::symlink("self", root.join("self")).unwrap();
    for file in ["a/ader.toml", "self/ader/ader.toml"] {
        assert_lookup_error(
            &lookup_in(&root, file).unwrap_err(),
            &root.join(file),
            "too many symbolic links",
        );
    }
}

#[test]
fn a_component_that_cannot_be_examined_is_an_error() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("locked/ader")).unwrap();
    fs::write(root.join("plain"), "x").unwrap();
    // A file where a directory is expected cannot be looked into either.
    assert_lookup_error(
        &lookup_in(&root, "plain/ader.toml").unwrap_err(),
        &root.join("plain/ader.toml"),
        "plain",
    );
    fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
    let result = lookup_in(&root, "locked/ader/ader.toml");
    fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
    if fs::read_dir(root.join("locked")).is_ok() && result.is_ok() {
        return eprintln!("SKIPPED: permissions are not enforced for this user");
    }
    assert_lookup_error(&result.unwrap_err(), &root.join("locked/ader/ader.toml"), "locked");
}

/// `regular` is a file and `locked` a directory nobody can search: the kernel fails `x/../store` at
/// `x` (ENOTDIR, EACCES) before it applies the `..`.
fn lookup_blockers(root: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir(root.join("store")).unwrap();
    fs::write(root.join("store/ader.toml"), "[budget]\ntokens = 555\n").unwrap();
    fs::write(root.join("regular"), "").unwrap();
    fs::create_dir(root.join("locked")).unwrap();
    fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
}

fn unlock(root: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn a_dot_dot_after_a_component_the_kernel_cannot_traverse_is_an_error_naming_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    lookup_blockers(&root);
    std::os::unix::fs::symlink("regular/../store", root.join("cfg_file")).unwrap();
    std::os::unix::fs::symlink("locked/../store", root.join("cfg_locked")).unwrap();
    let cases = [
        ("cfg_file/ader.toml", "regular"),
        ("cfg_locked/ader.toml", "locked"),
        ("regular/../store/ader.toml", "regular"),
        ("locked/../store/ader.toml", "locked"),
    ];
    let results: Vec<_> = cases.iter().map(|(file, _)| lookup_in(&root, file)).collect();
    unlock(&root);
    for ((file, name), result) in cases.iter().zip(results) {
        let err = result.unwrap_err();
        assert_lookup_error(&err, &root.join(file), name);
        assert!(err.to_string().contains(&root.join(name).display().to_string()), "{file}: {err}");
    }
}

#[test]
fn a_dot_dot_after_a_plainly_absent_component_is_no_global_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir(root.join("store")).unwrap();
    fs::write(root.join("store/ader.toml"), "[budget]\ntokens = 555\n").unwrap();
    let config = lookup_in(&root, "missing/../store/ader.toml").unwrap();
    assert_eq!(config.budget.tokens, Config::default().budget.tokens);
}

#[test]
fn code_graph_of_the_project_wins_and_either_file_alone_is_kept() {
    let graph = |global: &str, project: &str| load(global, project).unwrap().code.graph;
    assert_eq!(
        graph("[code]\ngraph = \"g.json\"\n", "[code]\ngraph = \"p.json\"\n").as_deref(),
        Some("p.json")
    );
    assert_eq!(graph("[code]\ngraph = \"g.json\"\n", "").as_deref(), Some("g.json"));
    assert_eq!(graph("", "[code]\ngraph = \"p.json\"\n").as_deref(), Some("p.json"));
    assert_eq!(
        graph("[code]\ngraph = \"g.json\"\n", "[model]\nuse = \"anthropic/x\"\n").as_deref(),
        Some("g.json")
    );
}
