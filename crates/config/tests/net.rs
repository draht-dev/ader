//! `[allow] net`: what an entry means, how hosts are spelled, and how the two files layer.

use std::path::Path;

use ader_config::{Config, NetHost, NetRule};

fn host(raw: &str) -> NetHost {
    NetHost::parse(raw).unwrap_or_else(|e| panic!("{raw:?} {e}"))
}

fn allows(entry: &str, raw_host: &str, port: u16) -> bool {
    NetRule::parse(entry).unwrap_or_else(|e| panic!("{entry:?} {e}")).allows(&host(raw_host), port)
}

#[test]
fn an_entry_allows_its_host_on_its_ports_and_nothing_else() {
    for (entry, target, port, expected) in [
        ("example.com", "example.com", 443, true),
        ("example.com", "example.com", 80, true),
        ("example.com", "example.com", 8443, false),
        ("example.com:8443", "example.com", 8443, true),
        ("example.com:8443", "example.com", 443, false),
        ("example.com", "api.example.com", 443, false),
        ("example.com", "notexample.com", 443, false),
        ("example.com", "example.com.evil.net", 443, false),
        ("*.example.com", "api.example.com", 443, true),
        ("*.example.com", "a.b.example.com", 443, true),
        ("*.example.com", "example.com", 443, false),
        ("*.example.com", "notexample.com", 443, false),
        ("*.example.com:8080", "api.example.com", 443, false),
        ("*.example.com:8080", "api.example.com", 8080, true),
        ("192.0.2.7", "192.0.2.7", 443, true),
        ("192.0.2.7", "192.0.2.8", 443, false),
        ("[2001:db8::1]:8080", "[2001:0DB8:0::1]", 8080, true),
        ("2001:db8::1", "[2001:db8::1]", 443, true),
        ("::1", "[::1]", 80, true),
        ("127.0.0.1", "[::ffff:127.0.0.1]", 80, true),
    ] {
        assert_eq!(allows(entry, target, port), expected, "{entry} for {target}:{port}");
    }
}

#[test]
fn case_trailing_dot_and_idn_spellings_are_one_host() {
    for (a, b) in [
        ("Example.COM", "example.com"),
        ("example.com.", "example.com"),
        ("münchen.de", "xn--mnchen-3ya.de"),
        ("MÜNCHEN.de", "XN--MNCHEN-3YA.DE"),
        // The same letter as `u` and a combining diaeresis.
        ("mu\u{308}nchen.de", "münchen.de"),
        ("bücher.example", "xn--bcher-kva.example"),
        ("はじめよう。みんな", "xn--p8j9a0d9c9a.xn--q9jyb4c"),
        ("ドメイン名例", "xn--eckwd4c7cu47r2wf"),
        ("ｅｘａｍｐｌｅ．ｃｏｍ", "example.com"),
        ("faß.de", "xn--fa-hia.de"),
    ] {
        assert_eq!(host(a), host(b), "{a} and {b}");
    }
    assert!(allows("*.Bücher.example.", "shop.xn--bcher-kva.example", 443));
    // A look-alike (Cyrillic `а`) is another name.
    assert_ne!(host("ex\u{430}mple.com"), host("example.com"));
}

#[test]
fn a_spelling_that_only_the_resolver_would_take_for_an_address_is_no_host() {
    for raw in ["127.1", "2130706433", "0x7f000001", "0x7f.0.0.1", "0177.0.0.1", "127.0.0.0x1", "1.2.3.4.5"] {
        assert!(NetHost::parse(raw).is_err(), "{raw}");
    }
    assert_eq!(host("127.0.0.1."), host("127.0.0.1"));
}

#[test]
fn bad_entries_are_errors_with_line_and_field() {
    for bad in [
        "https://example.com",
        "example.com/path",
        "user@example.com",
        "*",
        "*.",
        "a.*.com",
        "*example.com",
        "*.127.0.0.1",
        "example.com:0",
        "example.com:65536",
        "example.com:",
        "example.com:https",
        "example.com:+80",
        "exa mple.com",
        "example..com",
        ".example.com",
        "-a.com",
        "a%2eb.com",
        "127.1",
        "[::1",
        "[fe80::1%eth0]",
        "example.com\\\\@evil.net",
    ] {
        let text = format!("[allow]\nnet = [\n  \"ok.example\",\n  \"{bad}\",\n]\n");
        let error = Config::parse(&text, Path::new("ader.toml")).expect_err(bad);
        assert_eq!((error.line, error.field.as_deref()), (Some(4), Some("allow.net")), "{bad}: {error}");
    }
    let error = Config::parse("[allow]\nnet = \"example.com\"\n", Path::new("ader.toml")).unwrap_err();
    assert_eq!((error.line, error.field.as_deref()), (Some(2), Some("allow.net")), "{error}");
}

#[test]
fn a_project_entry_must_lie_inside_the_global_list() {
    let layered = |global: &str, project: &str| {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("global.toml");
        std::fs::write(&file, format!("[allow]\nnet = {global}\n")).unwrap();
        std::fs::write(dir.path().join("ader.toml"), format!("[allow]\nnet = {project}\n")).unwrap();
        Config::load_layered(Some(&file), dir.path())
    };
    for (global, project) in [
        (r#"["*.example.com"]"#, r#"["*.api.example.com", "a.example.com:80"]"#),
        (r#"["example.com:443", "example.com:80"]"#, r#"["EXAMPLE.com."]"#),
        (r#"["example.com:8080"]"#, r#"["example.com:8080"]"#),
    ] {
        layered(global, project).unwrap_or_else(|e| panic!("{project} under {global}: {e}"));
    }
    for (global, project) in [
        (r#"["*.example.com"]"#, r#"["example.com"]"#),
        (r#"["a.example.com"]"#, r#"["*.example.com"]"#),
        (r#"["example.com:443"]"#, r#"["example.com"]"#),
        (r#"["example.com"]"#, r#"["example.com:8080"]"#),
        (r#"["*.example.com"]"#, r#"["badexample.com"]"#),
        (r#"["*.com"]"#, r#"["127.0.0.1"]"#),
    ] {
        let error = layered(global, project).expect_err(&format!("{project} under {global}"));
        assert!(error.loosens && error.field.as_deref() == Some("allow.net"), "{error}");
    }
}

#[test]
fn a_project_file_cannot_open_the_network_by_itself() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global.toml");
    let project = "[allow]\nexec = [\"git\"]\nnet = [\"example.com\"]\n";
    std::fs::write(dir.path().join("ader.toml"), project).unwrap();
    let refused = |config: Result<Config, ader_config::ConfigError>| {
        let error = config.expect_err("a project opened the network");
        assert!(
            error.loosens && error.field.as_deref() == Some("allow.net") && error.line == Some(3),
            "{error}"
        );
    };
    refused(Config::load(dir.path()));
    refused(Config::load_layered(None, dir.path()));
    refused(Config::load_layered(Some(&global), dir.path()));
    std::fs::write(&global, "[allow]\nexec = [\"git\"]\n").unwrap();
    refused(Config::load_layered(Some(&global), dir.path()));
    // The global file alone is enough, and a project may say that it needs no network.
    std::fs::write(&global, "[allow]\nnet = [\"example.com\"]\n").unwrap();
    assert_eq!(Config::load_layered(Some(&global), dir.path()).unwrap().allow.net.len(), 1);
    std::fs::write(dir.path().join("ader.toml"), "[allow]\nnet = []\n").unwrap();
    let alone = Config::load_layered(None, dir.path()).unwrap();
    assert!(alone.allow.net.is_empty() && !alone.net_emptied);
    // It is told apart from a user who never limited the network.
    let emptied = Config::load_layered(Some(&global), dir.path()).unwrap();
    assert!(emptied.allow.net.is_empty() && emptied.net_emptied);
    std::fs::write(&global, "[allow]\nnet = []\n").unwrap();
    assert!(!Config::load_layered(Some(&global), dir.path()).unwrap().net_emptied);
}

#[test]
fn the_prompt_names_the_hosts_in_one_spelling_and_order() {
    let section = |list: &str| {
        let text = format!("[allow]\nnet = {list}\n");
        Config::parse(&text, Path::new("ader.toml")).unwrap().prompt_section()
    };
    let a = section(r#"["docs.rs", "*.Crates.io:443"]"#);
    assert_eq!(a, section(r#"["*.crates.io.:443", "DOCS.rs", "docs.rs"]"#));
    assert!(a.contains(": *.crates.io:443, docs.rs\n"), "{a}");
    // Without a host the text is what it was before there was a network.
    let line = a.lines().find(|l| l.contains("docs.rs")).unwrap();
    assert_eq!(section("[]"), a.replace(&format!("{line}\n"), ""));
}
