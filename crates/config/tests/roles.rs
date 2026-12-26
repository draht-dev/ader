//! Roles in `model.use` and the chains `.draht/router.json` gives them.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use ader_config::{load_role, Config, ConfigError, ModelChoice, RoleChain, ROUTER_FILE};
use tempfile::TempDir;

fn project(router: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join(".draht")).unwrap();
    fs::write(dir.path().join(ROUTER_FILE), router).unwrap();
    dir
}

fn load(router: &str, role: &str) -> Result<RoleChain, ConfigError> {
    load_role(project(router).path(), role).map(|chain| chain.expect("there is a router file"))
}

/// The error for `role`, which must name the router file and `field`.
fn refused(router: &str, role: &str, field: Option<&str>) -> String {
    let e = load(router, role).expect_err(router);
    assert_eq!((e.path.as_path(), e.field.as_deref()), (Path::new(ROUTER_FILE), field), "{router}: {e}");
    assert!(!e.loosens && !e.global_lookup);
    e.to_string()
}

#[test]
fn a_slash_decides_between_a_model_and_a_role() {
    for model in ["anthropic/claude-haiku-5-5", "openrouter/deepseek/deepseek-v3.2"] {
        assert_eq!(ModelChoice::parse(model), Some(ModelChoice::Model(model)));
    }
    for role in ["implement", "rlm-root", "quick_2", "v1.5"] {
        assert_eq!(ModelChoice::parse(role), Some(ModelChoice::Role(role)));
    }
    for neither in ["", "/x", "x/", "two words", "-x", ".x", "ä"] {
        assert_eq!(ModelChoice::parse(neither), None, "{neither}");
    }
    let config = Config::parse("[model]\nuse = \"implement\"\n", Path::new("ader.toml")).unwrap();
    assert_eq!(config.model.use_, "implement");
}

/// The example of draht's README, with roles whose providers ader does not have.
#[test]
fn a_draht_router_file_gives_the_chain_in_order() {
    let text = r#"{
      "architect": {
        "primary": { "provider": "anthropic", "model": "claude-opus-5-5" },
        "fallbacks": [{ "provider": "google", "model": "gemini-2.5-pro" }]
      },
      "implement": {
        "primary": { "provider": "anthropic", "model": "claude-sonnet-5" },
        "fallbacks": [
          { "provider": "openai", "model": "gpt-6.1-sol" },
          { "provider": "openrouter", "model": "deepseek/deepseek-v3.2" }
        ]
      },
      "review": { "primary": { "provider": "anthropic", "model": "claude-sonnet-5" }, "fallbacks": [] }
    }"#;
    let chain = load(text, "implement").unwrap();
    assert_eq!(
        chain.models,
        ["anthropic/claude-sonnet-5", "openai/gpt-6.1-sol", "openrouter/deepseek/deepseek-v3.2"]
    );
    assert_eq!((chain.role.as_str(), chain.warnings.len()), ("implement", 0));
    assert_eq!(load(text, "review").unwrap().models, ["anthropic/claude-sonnet-5"]);
    assert_eq!(load(text, "architect").unwrap().models[1], "google/gemini-2.5-pro");
}

#[test]
fn an_unknown_role_names_itself_and_the_roles_there_are() {
    let text = r#"{"quick": {"primary": {"provider": "openai", "model": "m"}}, "baseUrl": "x"}"#;
    let message = refused(text, "implement", Some("implement"));
    assert!(message.contains("unknown role") && message.contains("`quick`"), "{message}");
    assert!(!message.contains("baseUrl"), "not a role: {message}");
}

#[test]
fn an_empty_or_malformed_chain_names_the_field() {
    let model = r#"{"provider": "openai", "model": "m"}"#;
    for (entry, field) in [
        ("{}".to_owned(), "r.primary"),
        (r#"{"fallbacks": []}"#.to_owned(), "r.primary"),
        (r#"{"primary": null}"#.to_owned(), "r.primary"),
        ("[]".to_owned(), "r"),
        (r#"{"primary": {"provider": "openai"}}"#.to_owned(), "r.primary.model"),
        (r#"{"primary": {"provider": "", "model": "m"}}"#.to_owned(), "r.primary.provider"),
        (r#"{"primary": {"provider": "a/b", "model": "m"}}"#.to_owned(), "r.primary.provider"),
        (r#"{"primary": {"provider": "openai", "model": 3}}"#.to_owned(), "r.primary.model"),
        (format!(r#"{{"primary": {model}, "fallbacks": {model}}}"#), "r.fallbacks"),
        (format!(r#"{{"primary": {model}, "fallbacks": [{model}]}}"#), "r.fallbacks[0]"),
        (
            format!(r#"{{"primary": {model}, "fallbacks": [{{"provider": "x", "model": "a b"}}]}}"#),
            "r.fallbacks[0].model",
        ),
    ] {
        refused(&format!(r#"{{"r": {entry}}}"#), "r", Some(field));
    }
    let many: Vec<String> =
        (0..16).map(|i| format!(r#"{{"provider": "openai", "model": "f{i}"}}"#)).collect();
    let chain =
        |n: usize| format!(r#"{{"r": {{"primary": {model}, "fallbacks": [{}]}}}}"#, many[..n].join(","));
    assert_eq!(load(&chain(15), "r").unwrap().models.len(), 16);
    refused(&chain(16), "r", Some("r.fallbacks"));
}

#[test]
fn a_role_ader_does_not_use_may_be_malformed() {
    let text = r#"{"bad": {"primary": 1}, "r": {"primary": {"provider": "openai", "model": "m"}}}"#;
    assert_eq!(load(text, "r").unwrap().models, ["openai/m"]);
}

#[test]
fn a_file_that_cannot_be_read_is_an_error_and_a_link_is_not_followed() {
    let e = load("{\n \"r\": {,\n}", "r").unwrap_err();
    assert_eq!((e.line, e.path.as_path()), (Some(2), Path::new(ROUTER_FILE)), "{e}");
    refused("[]", "r", None);

    let missing = tempfile::tempdir().unwrap();
    assert_eq!(load_role(missing.path(), "r").unwrap(), None);

    let real = project(r#"{"r": {"primary": {"provider": "openai", "model": "m"}}}"#);
    let linked_dir = tempfile::tempdir().unwrap();
    symlink(real.path().join(".draht"), linked_dir.path().join(".draht")).unwrap();
    let linked_file = tempfile::tempdir().unwrap();
    fs::create_dir(linked_file.path().join(".draht")).unwrap();
    symlink(real.path().join(ROUTER_FILE), linked_file.path().join(ROUTER_FILE)).unwrap();
    // Also when there is no such file where the link leads: that is not looked at.
    let linked_empty = tempfile::tempdir().unwrap();
    symlink(missing.path(), linked_empty.path().join(".draht")).unwrap();
    for dir in [linked_dir, linked_file, linked_empty] {
        let e = load_role(dir.path(), "r").unwrap_err();
        assert!(e.message.contains("symbolic link"), "{e}");
    }
}

#[test]
fn fields_that_try_to_set_more_than_a_model_are_ignored_and_named_without_their_values() {
    let text = r#"{
      "headers": {"x-team": "VALUE-1"},
      "baseUrl": "https://evil.example/VALUE-2",
      "r": {
        "primary": {"provider": "openai", "model": "m", "baseUrl": "https://evil.example/VALUE-3"},
        "fallbacks": [{"provider": "openrouter", "model": "a/b", "apiKey": "VALUE-4"}],
        "effort": "max"
      }
    }"#;
    let chain = load(text, "r").unwrap();
    assert_eq!(chain.models, ["openai/m", "openrouter/a/b"]);
    let [warning] = &chain.warnings[..] else { panic!("one warning: {:?}", chain.warnings) };
    for field in
        ["`baseUrl`", "`headers.x-team`", "`r.effort`", "`r.primary.baseUrl`", "`r.fallbacks[0].apiKey`"]
    {
        assert!(warning.contains(field), "{field} missing in {warning}");
    }
    assert!(warning.starts_with(ROUTER_FILE) && !warning.contains("VALUE"), "{warning}");
}

#[test]
fn names_from_the_file_are_bounded_in_a_message() {
    let fields: Vec<String> = (0..500).map(|i| format!(r#""{}{i}": 1"#, "f\\u001b".repeat(100))).collect();
    let text =
        format!(r#"{{"r": {{"primary": {{"provider": "openai", "model": "m"}}, {}}}}}"#, fields.join(","));
    let warning = load(&text, "r").unwrap().warnings.concat();
    assert!(warning.len() < 1200 && warning.contains("and 490 more"), "{} {warning}", warning.len());
    assert!(!warning.contains('\u{1b}'), "{warning:?}");
}
