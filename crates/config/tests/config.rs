use std::fs;
use std::path::{Path, PathBuf};

use ader_config::{Config, ConfigError};

const FULL: &str = r#"[model]
use = "openai/gpt-5"
effort = "high"
max_tokens = 16000

[allow]
read  = ["."]
write = ["src", "test"]
exec  = ["bun", "git", "rg"]

[budget]
max_file_kb = 512
script_s    = 30
tokens      = 150000

[hooks]
log = false
truncate_kb = 128
hint = false
"#;

fn parse(text: &str) -> Result<Config, ConfigError> {
    Config::parse(text, Path::new("ader.toml"))
}

fn parse_err(text: &str) -> ConfigError {
    match parse(text) {
        Ok(c) => panic!("expected an error, got {c:?}"),
        Err(e) => e,
    }
}

/// Asserts line and field exactly and returns the message for further checks.
fn assert_at(text: &str, line: Option<usize>, field: Option<&str>) -> String {
    let e = parse_err(text);
    assert_eq!((e.line, e.field.as_deref()), (line, field), "{e}");
    e.message
}

fn temp_project(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ader-config-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn defaults_when_no_file_exists() {
    let dir = temp_project("nofile");
    assert_eq!(Config::load(&dir).expect("load"), Config::default());
    fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn empty_file_gives_defaults() {
    assert_eq!(parse("").expect("parse"), Config::default());
}

#[test]
fn full_file_is_read_from_the_project_root() {
    let dir = temp_project("full");
    fs::write(dir.join("ader.toml"), FULL).expect("write");
    let global = dir.join("global.toml");
    fs::write(&global, "[allow]\nexec = [\"bun\", \"git\", \"rg\"]\n").expect("write");
    let c = Config::load_layered(Some(&global), &dir).expect("load");
    fs::remove_dir_all(dir).expect("cleanup");

    assert_eq!(c.model.use_, "openai/gpt-5");
    assert_eq!(c.model.effort.as_deref(), Some("high"));
    assert_eq!(c.model.max_tokens, 16_000);
    assert_eq!(c.allow.read, ["."]);
    assert_eq!(c.allow.write, ["src", "test"]);
    assert_eq!(c.allow.exec, ["bun", "git", "rg"]);
    assert_eq!((c.budget.max_file_kb, c.budget.script_s, c.budget.tokens), (512, 30, 150_000));
    assert_eq!((c.hooks.log, c.hooks.truncate_kb, c.hooks.hint), (false, 128, false));
}

#[test]
fn partial_file_keeps_other_defaults() {
    let c = parse("[budget]\nscript_s = 5\n").expect("parse");
    let d = Config::default();
    assert_eq!(c.budget.script_s, 5);
    assert_eq!(c.budget.tokens, d.budget.tokens);
    assert_eq!(c.model, d.model);
}

#[test]
fn declaration_budget_accepts_zero_without_changing_the_task_budget() {
    let c = parse("[budget]\ndeclaration_tokens = 0\n").unwrap();
    assert_eq!(c.budget.declaration_tokens, 0);
    assert_eq!(c.budget.tokens, Config::default().budget.tokens);
    assert_at("budget.declaration_tokens = -1", Some(1), Some("budget.declaration_tokens"));
    assert_at("budget.declaration_tokens = 'small'", Some(1), Some("budget.declaration_tokens"));
}

#[test]
fn dotted_keys_and_path_normalization() {
    let c = parse("budget.tokens = 9\nallow.write = [\"./src/\", \"src\", \".\"]\n").expect("parse");
    assert_eq!(c.budget.tokens, 9);
    assert_eq!(c.allow.write, ["src", "src", "."]);
}

#[test]
fn error_display_names_file_line_and_field() {
    let e = parse_err("[budget]\n\n\nmax_file_kb = \"big\"\n");
    assert_eq!(e.to_string(), "ader.toml:4: budget.max_file_kb: expected a positive integer, got \"big\"");
}

#[test]
fn unreadable_file_is_an_error_without_line() {
    let dir = temp_project("unreadable");
    fs::create_dir(dir.join("ader.toml")).expect("dir in place of file");
    let e = Config::load(&dir).expect_err("must fail");
    fs::remove_dir_all(dir).expect("cleanup");
    assert_eq!((e.line, e.field.as_deref()), (None, None));
    assert!(e.message.starts_with("cannot read file"), "{e}");
}

#[test]
fn toml_syntax_error_has_line_and_no_field() {
    assert_at("[model]\nuse = \"a/b\"\n[budget\ntokens = 1\n", Some(3), None);
}

#[test]
fn wrong_type_is_reported_per_field() {
    assert_at("[budget]\ntokens = \"lots\"\n", Some(2), Some("budget.tokens"));
    assert_at("[budget]\nscript_s = 1.5\n", Some(2), Some("budget.script_s"));
    assert_at("[hooks]\n\nlog = \"yes\"\n", Some(3), Some("hooks.log"));
    assert_at("[model]\nuse = 3\n", Some(2), Some("model.use"));
    assert_at("[allow]\nexec = \"git\"\n", Some(2), Some("allow.exec"));
    assert_at("[allow]\nexec = [\"git\", 1]\n", Some(2), Some("allow.exec"));
    assert_at("model = 3\n", Some(1), Some("model"));
}

#[test]
fn zero_negative_and_oversized_numbers_are_rejected() {
    assert_at("[budget]\nmax_file_kb = 0\n", Some(2), Some("budget.max_file_kb"));
    assert_at("[budget]\n\ntokens = -5\n", Some(3), Some("budget.tokens"));
    assert_at("[hooks]\ntruncate_kb = 0\n", Some(2), Some("hooks.truncate_kb"));
    assert_at("[model]\nmax_tokens = 0\n", Some(2), Some("model.max_tokens"));
    assert_at("[model]\nmax_tokens = 5000000000\n", Some(2), Some("model.max_tokens"));
}

#[test]
fn empty_strings_are_rejected() {
    assert_at("[model]\nuse = \"\"\n", Some(2), Some("model.use"));
    assert_at("[model]\n\neffort = \"\"\n", Some(3), Some("model.effort"));
    assert_at("[allow]\nexec = [\"git\", \"\"]\n", Some(2), Some("allow.exec"));
    assert_at("[allow]\nread = [\"\"]\n", Some(2), Some("allow.read"));
}

#[test]
fn model_use_needs_provider_and_model() {
    for bad in ["/claude", "anthropic/", "a b/c", "two words", "-role"] {
        let msg = assert_at(&format!("[model]\nuse = \"{bad}\"\n"), Some(2), Some("model.use"));
        assert!(msg.contains("provider/model"), "{msg}");
    }
    assert!(parse("[model]\nuse = \"openrouter/meta/llama\"\n").is_ok());
}

#[test]
fn the_cache_lifetime_is_five_minutes_unless_it_says_an_hour() {
    assert_eq!(Config::default().model.cache_ttl, "5m");
    let config = Config::parse("[model]\ncache_ttl = \"1h\"\n", Path::new("ader.toml")).unwrap();
    assert_eq!(config.model.cache_ttl, "1h");
    let message = assert_at("[model]\ncache_ttl = \"2h\"\n", Some(2), Some("model.cache_ttl"));
    assert!(message.contains("5m, 1h"), "{message}");
}

#[test]
fn unknown_effort_lists_the_valid_levels() {
    let msg = assert_at("[model]\neffort = \"extreme\"\n", Some(2), Some("model.effort"));
    assert!(msg.contains("low, medium, high, xhigh, max"), "{msg}");
    assert!(msg.contains("\"extreme\""), "{msg}");
}

#[test]
fn unknown_key_lists_the_valid_keys() {
    let msg = assert_at("[budget]\ntokens = 1\nmax_file_kbb = 3\n", Some(3), Some("budget.max_file_kbb"));
    assert!(msg.contains("unknown"), "{msg}");
    assert!(msg.contains("max_file_kb, script_s, tokens"), "{msg}");
}

#[test]
fn unknown_section_lists_the_valid_sections() {
    let msg = assert_at("[model]\n\n[budgit]\ntokens = 1\n", Some(3), Some("budgit"));
    assert!(msg.contains("unknown section"), "{msg}");
    assert!(msg.contains("model, allow, budget, hooks"), "{msg}");
}

#[test]
fn planned_keys_say_they_are_not_built_yet() {
    let cases = [("budget", "cost_usd", "cost_usd = 1")];
    for (section, key, line) in cases {
        let field = format!("{section}.{key}");
        let msg = assert_at(&format!("[{section}]\n{line}\n"), Some(2), Some(field.as_str()));
        assert!(msg.contains("planned but not built yet"), "{msg}");
        assert!(!msg.contains("unknown"), "{msg}");
    }
}

#[test]
fn allow_paths_must_be_relative_and_stay_inside() {
    let abs = assert_at("[allow]\nread = [\"/etc\"]\n", Some(2), Some("allow.read"));
    assert!(abs.contains("relative"), "{abs}");
    for bad in ["../x", "src/../../x", "a/.."] {
        let msg =
            assert_at(&format!("[allow]\nwrite = [\".\",\n  \"{bad}\"]\n"), Some(3), Some("allow.write"));
        assert!(msg.contains(".."), "{msg}");
    }
}

#[test]
fn prompt_section_ignores_section_key_and_list_order() {
    let a = FULL;
    let b = r#"[hooks]
hint = false
truncate_kb = 128
log = false

[budget]
tokens      = 150000
script_s    = 30
max_file_kb = 512

[allow]
exec  = ["rg", "bun", "git", "git"]
write = ["test", "./src/", "src"]
read  = ["."]

[model]
max_tokens = 16000
effort = "high"
use = "openai/gpt-5"
"#;
    let pa = parse(a).expect("a").prompt_section();
    let pb = parse(b).expect("b").prompt_section();
    assert_eq!(pa, pb);
    assert!(pa.contains("src, test"), "{pa}");
    assert!(pa.contains("bun, git, rg"), "{pa}");
}

#[test]
fn prompt_section_states_the_limits_in_a_short_stable_form() {
    let p = parse(FULL).expect("parse").prompt_section();
    assert!(!p.contains('\r'));
    assert!(p.ends_with('\n'));
    assert!((6..=10).contains(&p.lines().count()), "{p}");
    for needle in ["512 KB", "30 s", "150000"] {
        assert!(p.contains(needle), "{needle} missing in {p}");
    }
    let none = parse("[allow]\nread = []\nwrite = []\n").expect("parse").prompt_section();
    assert!(none.contains("readable paths: none"), "{none}");
    assert!(none.contains("programs exec may start: none"), "{none}");
}

#[test]
fn prompt_section_changes_when_a_value_changes() {
    let base = parse(FULL).expect("base").prompt_section();
    for (from, to) in [
        ("max_file_kb = 512", "max_file_kb = 513"),
        ("script_s    = 30", "script_s    = 31"),
        ("tokens      = 150000", "tokens      = 150001"),
        ("\"bun\", ", ""),
        ("[\"src\", \"test\"]", "[\"src\"]"),
    ] {
        assert_ne!(parse(&FULL.replace(from, to)).expect(to).prompt_section(), base, "{to}");
    }
}

#[test]
fn exec_entries_must_be_bare_program_names() {
    for bad in ["bin/git", "/usr/bin/git", "..", "a..b", "git\\x", "   ", "a\\u0000b"] {
        assert_at(&format!("[allow]\nexec = [\"ok\", \"{bad}\"]\n"), Some(2), Some("allow.exec"));
    }
    assert_eq!(parse("[allow]\nexec = [\"git\", \"cargo-fmt\", \"g++\"]\n").unwrap().allow.exec.len(), 3);
}

#[test]
fn allow_paths_reject_backslash_nul_and_blank() {
    for field in ["read", "write"] {
        for bad in ["a\\\\b", "a\\u0000b", "  "] {
            assert_at(&format!("[allow]\n{field} = [\"{bad}\"]\n"), Some(2), Some(&format!("allow.{field}")));
        }
    }
}

#[test]
fn budgets_have_upper_bounds() {
    assert_at("[budget]\nscript_s = 3601\n", Some(2), Some("budget.script_s"));
    assert_at("[budget]\nmax_file_kb = 1048577\n", Some(2), Some("budget.max_file_kb"));
    assert_at("[hooks]\ntruncate_kb = 65537\n", Some(2), Some("hooks.truncate_kb"));
    let ok =
        parse("[budget]\nscript_s = 3600\nmax_file_kb = 1048576\n[hooks]\ntruncate_kb = 65536\n").unwrap();
    assert_eq!((ok.budget.script_s, ok.budget.max_file_kb, ok.hooks.truncate_kb), (3600, 1_048_576, 65_536));
}

#[test]
fn duplicate_keys_and_integer_overflow_name_the_field() {
    assert_at("[budget]\nscript_s = 1\nscript_s = 2\n", Some(3), Some("budget.script_s"));
    assert_at("[budget]\ntokens = 99999999999999999999\n", Some(2), Some("budget.tokens"));
    // Without a field the error still carries the line.
    assert_at("a = 1\na = 2\n", Some(2), Some("a"));
}

#[test]
fn effort_levels_are_exported() {
    assert_eq!(ader_config::EFFORT_LEVELS, ["low", "medium", "high", "xhigh", "max"]);
}

/// `Config::load` on a worker thread, so that a hang is a test failure and not a stuck run.
fn load_within(dir: &Path, limit: std::time::Duration) -> Option<Result<Config, ConfigError>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let dir = dir.to_path_buf();
    std::thread::spawn(move || {
        let _ = tx.send(Config::load(&dir));
    });
    rx.recv_timeout(limit).ok()
}

#[test]
fn a_fifo_in_place_of_the_file_is_refused_without_blocking() {
    let dir = temp_project("fifo");

    // rustix has no `mknodat` on macOS; `mkfifo` exists on every Unix we support.
    let made = std::process::Command::new("mkfifo").arg("-m").arg("600").arg(dir.join("ader.toml")).status();
    if !made.is_ok_and(|s| s.success()) {
        eprintln!("skipped: cannot create a FIFO here");
        fs::remove_dir_all(dir).expect("cleanup");
        return;
    }
    let result = load_within(&dir, std::time::Duration::from_secs(5));
    fs::remove_dir_all(&dir).expect("cleanup");
    let e = result.expect("Config::load hung on a FIFO").expect_err("a FIFO is not a config file");
    assert!(e.message.contains("not a regular file"), "{e}");
    assert_eq!((e.line, e.field.as_deref()), (None, None));
}

#[test]
fn a_symlinked_file_is_refused() {
    let dir = temp_project("symlink");
    fs::write(dir.join("real.toml"), "[budget]\ntokens = 5\n").expect("write");
    std::os::unix::fs::symlink(dir.join("real.toml"), dir.join("ader.toml")).expect("symlink");
    let e = Config::load(&dir).expect_err("must fail");
    fs::remove_dir_all(dir).expect("cleanup");
    assert!(e.message.contains("symbolic link"), "{e}");
}

#[test]
fn a_file_above_one_mebibyte_is_refused() {
    let dir = temp_project("big");
    let comment = "# padding\n";
    let fits = comment.repeat(1024 * 1024 / comment.len());
    fs::write(dir.join("ader.toml"), &fits).expect("write");
    assert_eq!(Config::load(&dir).expect("just under the limit"), Config::default());
    fs::write(dir.join("ader.toml"), format!("{fits}{}", "#".repeat(1024 * 1024 - fits.len() + 1)))
        .expect("write");
    let e = Config::load(&dir).expect_err("must fail");
    fs::remove_dir_all(dir).expect("cleanup");
    assert!(e.message.contains("1 MiB"), "{e}");
}

#[test]
fn code_graph_path_is_a_normalized_project_relative_file() {
    assert_eq!(parse("").unwrap().code.graph, None);
    assert_eq!(
        parse("[code]\ngraph = \"./out//graph.json\"\n").unwrap().code.graph.as_deref(),
        Some("out/graph.json")
    );
    for (text, needle) in [
        ("[code]\ngraph = \"../graph.json\"\n", "must not contain \"..\""),
        ("[code]\ngraph = \"/etc/graph.json\"\n", "relative to the project root"),
        ("[code]\ngraph = \".\"\n", "must name a file"),
        ("[code]\ngraph = 3\n", "non-empty string"),
        ("[code]\nserver = \"x\"\n", "unknown key; valid keys: graph"),
    ] {
        let e = parse_err(text);
        assert!(e.message.contains(needle), "{text}: {e}");
        assert_eq!(e.line, Some(2), "{text}");
    }
}

#[test]
fn sandbox_backend_defaults_to_auto_and_accepts_the_four_values() {
    use ader_config::SandboxBackend::{Auto, Bwrap, Landlock, Off};
    assert_eq!(parse("").unwrap().sandbox.backend, Auto);
    for (value, want) in [("auto", Auto), ("landlock", Landlock), ("bwrap", Bwrap), ("off", Off)] {
        assert_eq!(parse(&format!("[sandbox]\nbackend = \"{value}\"\n")).unwrap().sandbox.backend, want);
    }
}

#[test]
fn sandbox_backend_rejects_unknown_values_and_keys() {
    let message = assert_at("[sandbox]\nbackend = \"docker\"\n", Some(2), Some("sandbox.backend"));
    assert!(message.contains("auto, landlock, bwrap, off"), "{message}");
    assert_at("[sandbox]\nbackend = 1\n", Some(2), Some("sandbox.backend"));
    assert_at("[sandbox]\nnetwork = true\n", Some(2), Some("sandbox.network"));
}

#[test]
fn sandbox_bwrap_path_must_be_absolute() {
    let c = parse("[sandbox]\nbwrap_path = \"/usr/bin/bwrap\"\n").unwrap();
    assert_eq!(c.sandbox.bwrap_path.as_deref(), Some(Path::new("/usr/bin/bwrap")));
    assert_eq!(parse("").unwrap().sandbox.bwrap_path, None);
    assert_at("[sandbox]\nbwrap_path = \"bwrap\"\n", Some(2), Some("sandbox.bwrap_path"));
}
