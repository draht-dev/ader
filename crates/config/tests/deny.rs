//! `hooks.deny`: what is a path, what is a command, what is refused, and what a pattern covers.

use std::fs;
use std::path::Path;

use ader_config::{Config, DenyPattern, DenyRule};

fn rule(text: &str) -> DenyRule {
    text.parse().unwrap_or_else(|e| panic!("{text:?}: {e}"))
}

/// Whether the path pattern `text` covers `path`.
fn covers(text: &str, path: &str) -> bool {
    match rule(text).pattern() {
        DenyPattern::Path(p) => p.covers(0, path.split('/').filter(|c| !c.is_empty()).map(str::as_bytes)),
        DenyPattern::Command(_) => panic!("{text:?} was read as a command"),
    }
}

/// Whether the command pattern `text` matches `command`.
fn matches(text: &str, command: &str) -> bool {
    match rule(text).pattern() {
        DenyPattern::Command(c) => c.matches(command),
        DenyPattern::Path(_) => panic!("{text:?} was read as a path"),
    }
}

#[test]
fn path_patterns_cover_the_named_entry_and_everything_below_it() {
    for (pattern, path, expected) in [
        ("**/.env*", ".env", true),
        ("**/.env*", "a/b/.env.local", true),
        ("**/.env*", ".envs/prod/key", true),
        ("**/.env*", "a/env", false),
        ("**/.env*", "a.env", false),
        ("./.env", ".env", true),
        ("./.env", "a/.env", false),
        ("secrets/", "secrets/a/b", true),
        ("secrets/", "secrets2", false),
        ("secrets/**", "secrets/a", true),
        ("conf/*.pem", "conf/a.pem", true),
        ("conf/*.pem", "conf/sub/a.pem", false),
        ("conf/**/*.pem", "conf/a.pem", true),
        ("conf/**/*.pem", "conf/x/y/a.pem", true),
        ("conf/**/*.pem", "a.pem", false),
        ("**/key?", "keys", true),
        ("**/key?", "keyé", true),
        ("**/key?", "key", false),
        ("**/a*b*c", "aXbYbZc", true),
        ("**/a*b*c", "aXbYbZ", false),
        ("**/.env*", ".ENV", true),
        ("**/*", "anything", true),
        ("**/*", "", false),
        // A blank in a name needs the prefix.
        ("path:my files/*", "my files/a", true),
        ("path:id_rsa", "id_rsa", true),
        ("path:id_rsa", "x/id_rsa", false),
    ] {
        assert_eq!(covers(pattern, path), expected, "{pattern:?} on {path:?}");
    }
}

#[test]
fn command_patterns_match_the_whole_line() {
    for (pattern, command, expected) in [
        ("git push*", "git push", true),
        ("git push*", "git push origin main --force", true),
        ("git push*", "git pull", false),
        ("git push*", "xgit push", false),
        ("git push*", "GIT push", false),
        ("git push", "git push origin", false),
        ("git *push*", "git -C sub push", true),
        ("exec:rm", "rm", true),
        ("exec:rm", "rm x", false),
        ("exec:rm -rf /*", "rm -rf /etc", true),
        ("exec:*/etc/*", "cat /etc/passwd", true),
        ("npm run dep?oy", "npm run deploy", true),
    ] {
        assert_eq!(matches(pattern, command), expected, "{pattern:?} on {command:?}");
    }
}

#[test]
fn entries_that_are_ambiguous_or_can_never_match_are_errors_with_line_and_field() {
    for bad in [
        // Neither a slash nor a blank, or both.
        "git",
        ".env",
        "*.pem",
        "**",
        "rm -rf /*",
        "my files/*",
        // Never match.
        "",
        " git push",
        "git push ",
        "git  push",
        "git\tpush",
        "a\nb/c",
        "/etc/passwd",
        "~/.ssh/*",
        "../x",
        "a/../b",
        "a**/b",
        "./",
        "path:",
        "exec:",
        "exec:/usr/bin/git push*",
        // Wildcards of other tools.
        "**/*.{pem,key}",
        "app/[id]/x",
        "a\\*b/c",
    ] {
        let text = format!("[hooks]\ndeny = [\"**/ok\",\n  {bad:?}]\n");
        let e = Config::parse(&text, Path::new("ader.toml")).expect_err(bad);
        assert_eq!((e.line, e.field.as_deref()), (Some(3), Some("hooks.deny")), "{bad:?}: {e}");
    }
    let e = Config::parse("[hooks]\ndeny = \"**/x\"\n", Path::new("ader.toml")).unwrap_err();
    assert_eq!((e.line, e.field.as_deref()), (Some(2), Some("hooks.deny")), "{e}");
}

/// An entry can hold a credential, and quoting it would hide it from the redaction.
#[test]
fn an_error_names_the_entry_by_number_and_never_repeats_it() {
    for bad in
        ["to\"ken", "to\\ken", "to\"ken/a b", "to\"ken  x", "/to\"ken", "path:to\"ken/..", "exec:to\"ken/x a"]
    {
        let text = format!("[hooks]\ndeny = [\"**/ok\", {bad:?}]\n");
        let e = Config::parse(&text, Path::new("ader.toml")).expect_err(bad).to_string();
        assert!(e.contains("entry 2") && !e.contains("ken"), "{bad:?}: {e}");
    }
    for bad in ["\"to\\\"ken\"", "[[\"to\\\"ken\"]]", "[{ a = \"to\\\"ken\" }]"] {
        let text = format!("[hooks]\ndeny = {bad}\n");
        let e = Config::parse(&text, Path::new("ader.toml")).expect_err(bad);
        assert_eq!((e.line, e.field.as_deref()), (Some(2), Some("hooks.deny")), "{e}");
        assert!(!e.to_string().contains("ken"), "{bad}: {e}");
    }
}

/// A pattern from a cloned repository must not make every file access slow.
#[test]
fn a_pattern_full_of_wildcards_is_matched_quickly() {
    let started = std::time::Instant::now();
    assert!(!covers(&format!("**/{}b", "a*".repeat(100)), &"a".repeat(255)));
    assert!(!covers(&format!("{}b/x", "**/a*/".repeat(100)), &"a/".repeat(1000)));
    assert!(!matches(&format!("x {}b", "a*".repeat(100)), &format!("x {}", "a".repeat(100_000))));
    // The same runs with an end that is found last.
    assert!(covers(&format!("**/{}b", "a*".repeat(100)), &format!("{}b", "a".repeat(254))));
    assert!(covers(&format!("{}b/x", "**/a*/".repeat(100)), &format!("{}b/x", "a/".repeat(1000))));
    assert!(matches(&format!("x {}b", "a*".repeat(100)), &format!("x {}b", "a".repeat(100_000))));
    assert!(started.elapsed().as_secs() < 10, "{:?}", started.elapsed());
}

#[test]
fn a_project_adds_patterns_and_never_removes_a_global_one() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global.toml");
    fs::write(&global, "[hooks]\ndeny = [\"**/.env*\", \"git push*\"]\n").unwrap();
    for (project, expected) in [
        ("", &["**/.env*", "git push*"][..]),
        ("[hooks]\ndeny = []\n", &["**/.env*", "git push*"]),
        ("[hooks]\ndeny = [\"git push*\", \"keys/\"]\n", &["**/.env*", "git push*", "keys/"]),
    ] {
        fs::write(dir.path().join("ader.toml"), project).unwrap();
        let config = Config::load_layered(Some(&global), dir.path()).unwrap();
        let deny: Vec<String> = config.hooks.deny.iter().map(ToString::to_string).collect();
        assert_eq!(deny, expected, "{project:?}");
    }
    // Without a global list the project's own is the list.
    fs::write(&global, "").unwrap();
    let config = Config::load_layered(Some(&global), dir.path()).unwrap();
    assert_eq!(config.hooks.deny.len(), 2);
}

#[test]
fn the_prompt_names_the_limits_and_patterns_whatever_their_order() {
    let section = |text: &str| Config::parse(text, Path::new("ader.toml")).unwrap().prompt_section();
    let a = section("[budget]\nread_mb = 7\ntask_min = 9\n[hooks]\ndeny = [\"git push*\", \"**/.env*\"]\n");
    let b = section("[hooks]\ndeny = [\"**/.env*\", \"git push*\"]\n[budget]\ntask_min = 9\nread_mb = 7\n");
    assert_eq!(a, b);
    for needle in ["7 MB", "9 min", "\"**/.env*\", \"git push*\""] {
        assert!(a.contains(needle), "{needle} missing in {a}");
    }
}
