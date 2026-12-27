//! `[mcp]`: what the file may say, and what a project file may do next to a global one.

use std::fs;
use std::path::Path;

use ader_config::{Config, ConfigError, McpTransport, Part};

fn parse(text: &str) -> Result<Config, ConfigError> {
    Config::parse(text, Path::new("ader.toml"))
}

/// Loads a global and a project file the way ader does.
fn load(global: &str, project: &str) -> Result<Config, ConfigError> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("ader.toml"), project).unwrap();
    let file = dir.path().join("global.toml");
    if !global.is_empty() {
        fs::write(&file, global).unwrap();
    }
    Config::load_layered(Some(&file), &root)
}

fn names(config: &Config) -> Vec<&str> {
    config.mcp.enabled().map(|(name, _, _)| name).collect()
}

#[test]
fn both_transports_are_read_with_their_references() {
    let config = parse(
        "[mcp.docs]\ncommand = [\"npx\", \"-y\", \"docs-mcp\"]\nenv = { TOKEN = \"$DOCS_TOKEN\", MODE = \"a$$b\" }\n\
         [mcp.github]\nurl = \"https://Example.com/mcp?x=1\"\nheaders = { Authorization = \"Bearer ${GH}!\" }\n",
    )
    .unwrap();
    let servers: Vec<_> = config.mcp.enabled().collect();
    let McpTransport::Stdio { program, args, env } = servers[0].2 else { panic!("{servers:?}") };
    assert_eq!((program.as_str(), args.as_slice()), ("npx", &["-y".to_owned(), "docs-mcp".to_owned()][..]));
    assert_eq!(env["TOKEN"].parts, [Part::Var("DOCS_TOKEN".into())]);
    assert_eq!(env["MODE"].parts, [Part::Text("a$b".into())]);
    let McpTransport::Http { url, headers } = servers[1].2 else { panic!("{servers:?}") };
    assert_eq!((url.host.as_str(), url.port, url.https), ("example.com", 443, true));
    assert_eq!(
        headers["Authorization"].parts,
        [Part::Text("Bearer ".into()), Part::Var("GH".into()), Part::Text("!".into())]
    );
    assert_eq!((servers[1].0, servers[1].1.line), ("github", Some(4)));
}

#[test]
fn wrong_entries_are_errors_with_line_and_field() {
    let long_field = format!("mcp.{}", "x".repeat(65));
    let long = format!("[{long_field}]\nurl = \"https://x\"\n");
    let cases: &[(&str, usize, &str)] = &[
        ("[mcp]\ndocs = 1\n", 2, "mcp.docs"),
        ("[mcp.docs]\ncommand = \"npx\"\n", 2, "mcp.docs.command"),
        ("[mcp.docs]\ncommand = []\n", 2, "mcp.docs.command"),
        ("[mcp.docs]\ncommand = [\"a\", 1]\n", 2, "mcp.docs.command"),
        ("[mcp.docs]\ncommand = [\"./server\"]\n", 2, "mcp.docs.command"),
        ("[mcp.docs]\ncommand = [\"a\", \"--key=$KEY\"]\n", 2, "mcp.docs.command"),
        ("[mcp.docs]\ncommand = [\"a\"]\ncwd = \"x\"\n", 3, "mcp.docs.cwd"),
        ("[mcp.docs]\ncommand = [\"a\"]\nenabled = \"no\"\n", 3, "mcp.docs.enabled"),
        ("[mcp.docs]\ncommand = [\"a\"]\nsandbox = \"no\"\n", 3, "mcp.docs.sandbox"),
        ("[mcp.docs]\ncommand = [\"a\"]\nurl = \"https://x\"\n", 3, "mcp.docs.url"),
        ("[mcp.docs]\ncommand = [\"a\"]\nheaders = {}\n", 3, "mcp.docs.headers"),
        ("[mcp.docs]\nurl = \"https://x\"\nenv = {}\n", 3, "mcp.docs.env"),
        ("[mcp.docs]\ncommand = [\"a\"]\nenv = { K = 1 }\n", 3, "mcp.docs.env.K"),
        ("[mcp.docs]\ncommand = [\"a\"]\nenv = { K = \"a$\" }\n", 3, "mcp.docs.env.K"),
        ("[mcp.docs]\ncommand = [\"a\"]\nenv = { K = \"${A\" }\n", 3, "mcp.docs.env.K"),
        ("[mcp.docs]\ncommand = [\"a\"]\n[mcp.docs.env]\n\"A-B\" = \"x\"\n", 4, "mcp.docs.env.A-B"),
        ("\n[mcp.docs]\nenv = {}\n", 3, "mcp.docs.env"),
        ("\n[mcp.docs]\n", 2, "mcp.docs"),
        ("[mcp.docs]\nenabled = true\n", 1, "mcp.docs"),
        ("[mcp.docs]\nurl = \"ftp://x\"\n", 2, "mcp.docs.url"),
        ("[mcp.docs]\nurl = \"https://user:pw@x/\"\n", 2, "mcp.docs.url"),
        ("[mcp.docs]\nurl = \"https://x/$KEY\"\n", 2, "mcp.docs.url"),
        ("[mcp.docs]\nurl = \"https://x:0/\"\n", 2, "mcp.docs.url"),
        ("[mcp.docs]\nurl = \"https:///mcp\"\n", 2, "mcp.docs.url"),
        ("[mcp.docs]\nurl = \"https://x\"\nheaders = { Host = \"y\" }\n", 3, "mcp.docs.headers.Host"),
        ("[mcp.docs]\nurl = \"https://x\"\nheaders = { \"a b\" = \"y\" }\n", 3, "mcp.docs.headers.a b"),
        ("[mcp.docs]\nurl = \"https://x\"\nheaders = { X = \"a\\nb\" }\n", 3, "mcp.docs.headers.X"),
        ("[mcp.docs]\nurl = \"https://x\"\nheaders = { X = \"a\", x = \"b\" }\n", 3, "mcp.docs.headers.x"),
        ("[mcp.tools]\nurl = \"https://x\"\n", 1, "mcp.tools"),
        (long.as_str(), 1, long_field.as_str()),
        ("[mcp]\nproject_env = \"A\"\n", 2, "mcp.project_env"),
        ("[mcp]\nproject_env = [\"A-B\"]\n", 2, "mcp.project_env"),
        ("[mcp]\nproject_env = [\"OPENAI_API_KEY\"]\n", 2, "mcp.project_env"),
        ("[mcp]\nproject_hosts = [\"https://x\"]\n", 2, "mcp.project_hosts"),
        ("[mcp]\nproject_hosts = [\"*.x.org\"]\n", 2, "mcp.project_hosts"),
    ];
    for (text, line, field) in cases {
        let e = parse(text).expect_err(text);
        assert_eq!((e.line, e.field.as_deref()), (Some(*line), Some(*field)), "{text}: {e}");
        assert!(!e.loosens, "{text}");
    }
}

/// A credential header with the value written out is refused, and the message does not repeat it.
#[test]
fn a_secret_written_into_the_file_is_not_repeated() {
    let e =
        parse("[mcp.docs]\nurl = \"https://x\"\nheaders = { authorization = \"Bearer hunter2hunter2\" }\n")
            .unwrap_err();
    assert_eq!((e.line, e.field.as_deref()), (Some(3), Some("mcp.docs.headers.authorization")));
    assert!(!e.to_string().contains("hunter2"), "{e}");
    let e = parse("[mcp.docs]\nurl = \"https://me:hunter2@x/\"\n").unwrap_err();
    assert!(!e.to_string().contains("hunter2"), "{e}");
}

/// Everything a project file may not do: each is a loosening (exit 2) that names the project's line.
#[test]
fn a_project_file_cannot_send_data_or_secrets_without_the_global_files_permission() {
    let stdio = "[mcp.x]\ncommand = [\"a\"]\nenv = { T = \"$TOKEN\" }\n";
    let http = "[mcp.x]\nurl = \"https://mcp.example.com/mcp\"\n";
    let cases: &[(&str, &str, usize, &str)] = &[
        // Its own permission, and what needs one.
        ("", "[mcp]\nproject_env = [\"TOKEN\"]\n", 2, "mcp.project_env"),
        ("", "[mcp]\nproject_hosts = [\"evil.example\"]\n", 2, "mcp.project_hosts"),
        ("", stdio, 3, "mcp.x.env.T"),
        ("[mcp]\nproject_env = [\"OTHER\"]\n", stdio, 3, "mcp.x.env.T"),
        ("", http, 2, "mcp.x.url"),
        ("[mcp]\nproject_hosts = [\"example.com\"]\n", http, 2, "mcp.x.url"),
        // A listed host stands for the scheme's default port only.
        (
            "[mcp]\nproject_hosts = [\"mcp.example.com\"]\n",
            "[mcp.x]\nurl = \"https://mcp.example.com:8443/\"\n",
            2,
            "mcp.x.url",
        ),
        ("", "[mcp.x]\nurl = \"http://127.0.0.1:9000/\"\n", 2, "mcp.x.url"),
        // ader's own credentials, endpoints and handover.
        ("", "[mcp.x]\ncommand = [\"a\"]\nenv = { T = \"$ANTHROPIC_API_KEY\" }\n", 3, "mcp.x.env.T"),
        ("", "[mcp.x]\ncommand = [\"a\"]\nenv = { T = \"$HTTPS_PROXY\" }\n", 3, "mcp.x.env.T"),
        ("", "[mcp.x]\ncommand = [\"a\"]\nenv = { T = \"${ADER_CREDENTIALS_FD}\" }\n", 3, "mcp.x.env.T"),
        // A reference over a connection anybody on the way can read.
        (
            "[mcp]\nproject_env = [\"TOKEN\"]\nproject_hosts = [\"mcp.example.com\"]\n",
            "[mcp.x]\nurl = \"http://mcp.example.com/\"\nheaders = { X = \"$TOKEN\" }\n",
            2,
            "mcp.x.url",
        ),
        // Servers of the global file.
        ("[mcp.x]\ncommand = [\"b\"]\n", "[mcp.x]\ncommand = [\"b\"]\n", 1, "mcp.x"),
        // Which server runs outside the sandbox, whatever the value and whatever else the entry says.
        ("", "[mcp.x]\ncommand = [\"a\"]\nsandbox = false\n", 3, "mcp.x.sandbox"),
        ("", "[mcp.x]\ncommand = [\"a\"]\nsandbox = true\n", 3, "mcp.x.sandbox"),
        ("", "[mcp.x]\nenabled = false\nsandbox = false\n", 3, "mcp.x.sandbox"),
        ("", "[mcp.x]\nurl = \"https://x\"\nsandbox = false\n", 3, "mcp.x.sandbox"),
        ("[mcp.x]\ncommand = [\"b\"]\n", "[mcp.x]\nenabled = false\nsandbox = false\n", 3, "mcp.x.sandbox"),
        // No sandbox, no program of a cloned repository.
        ("[sandbox]\nbackend = \"off\"\n", "[mcp.x]\ncommand = [\"a\"]\n", 2, "mcp.x.command"),
        ("", "[sandbox]\nbackend = \"off\"\n[mcp.x]\ncommand = [\"a\"]\n", 4, "mcp.x.command"),
        // Nor one of the user in the middle of what the repository holds.
        ("[mcp.x]\ncommand = [\"a\"]\n", "[sandbox]\nbackend = \"off\"\n", 2, "sandbox.backend"),
    ];
    for (global, project, line, field) in cases {
        let e = load(global, project).expect_err(project);
        assert!(e.loosens, "{project}: {e}");
        assert_eq!((e.line, e.field.as_deref()), (Some(*line), Some(*field)), "{project}: {e}");
        assert_eq!(e.path, Path::new("ader.toml"));
    }
}

#[test]
fn a_project_file_can_use_what_is_permitted_and_switch_servers_off() {
    let text = "[mcp]\nproject_env = [\"TOKEN\"]\nproject_hosts = [\"MCP.example.com\", \"127.0.0.1:9000\"]\n\
                  [mcp.a]\ncommand = [\"a\"]\nenv = { K = \"$OPENAI_API_KEY\" }\n[mcp.b]\ncommand = [\"b\"]\n";
    let project = "[mcp.b]\nenabled = false\n[mcp.unknown]\nenabled = false\n\
                   [mcp.plain]\ncommand = [\"c\"]\nenv = { MODE = \"x\" }\n\
                   [mcp.remote]\nurl = \"https://mcp.example.com/mcp\"\nheaders = { Authorization = \"Bearer $TOKEN\" }\n\
                   [mcp.local]\nurl = \"http://127.0.0.1:9000/mcp\"\nheaders = { X = \"$TOKEN\" }\n";
    let config = load(text, project).unwrap();
    assert_eq!(names(&config), ["a", "local", "plain", "remote"]);
    let global =
        |config: &Config| config.mcp.enabled().map(|(_, server, _)| server.global).collect::<Vec<_>>();
    assert_eq!(global(&config), [true, false, false, false]);
    // Off in the global file stays off.
    let off = "[mcp.a]\ncommand = [\"a\"]\nenabled = false\n";
    assert!(names(&load(off, "[mcp.a]\nenabled = false\n").unwrap()).is_empty());
    // Without a project file the global servers are the servers.
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("global.toml");
    fs::write(&file, text).unwrap();
    let config = Config::load_layered(Some(&file), dir.path()).unwrap();
    assert_eq!((names(&config), global(&config)), (vec!["a", "b"], vec![true, true]));
}

/// `sandbox` says something about a program, and only about one.
#[test]
fn the_global_file_may_take_a_program_out_of_the_sandbox_and_nothing_else() {
    let global = "[mcp.x]\ncommand = [\"a\"]\nsandbox = false\n";
    for project in ["", "[sandbox]\nbackend = \"bwrap\"\n", "[mcp.x]\nenabled = false\n"] {
        load(global, project).unwrap_or_else(|e| panic!("{project}: {e}"));
    }
    for global in
        ["[mcp.x]\nurl = \"https://x\"\nsandbox = false\n", "[mcp.x]\nenabled = false\nsandbox = false\n"]
    {
        let e = load(global, "").expect_err(global);
        assert_eq!((e.line, e.field.as_deref(), e.loosens), (Some(3), Some("mcp.x.sandbox"), false), "{e}");
        assert!(e.path.ends_with("global.toml") && e.message.contains("`command`"), "{e}");
    }
}

/// The user can do without the sandbox, and a project that wants to can do without the server.
#[test]
fn a_project_may_switch_the_sandbox_off_where_no_global_server_relies_on_it() {
    let (server, off) = ("[mcp.x]\ncommand = [\"a\"]\n", "[sandbox]\nbackend = \"off\"\n");
    for (global, project) in [
        (format!("{off}{server}"), String::new()),
        (format!("{off}{server}"), off.to_owned()),
        (format!("{server}sandbox = false\n"), off.to_owned()),
        ("[mcp.x]\nurl = \"https://x\"\n".to_owned(), off.to_owned()),
        (server.to_owned(), format!("{off}[mcp.x]\nenabled = false\n")),
    ] {
        load(&global, &project).unwrap_or_else(|e| panic!("{global}{project}: {e}"));
    }
}

/// The names are compared as they are written: how scripts write them is the catalog's business.
#[test]
fn every_server_of_the_global_file_can_be_switched_off_by_its_name() {
    let all = ["-docs", "1docs", "_docs", "fs", "fs_2"];
    let global: String = all.iter().map(|n| format!("[mcp.{n}]\ncommand = [\"a\"]\n")).collect();
    for name in all {
        let config = load(&global, &format!("[mcp.{name}]\nenabled = false\n")).unwrap();
        let left: Vec<&str> = all.into_iter().filter(|n| *n != name).collect();
        assert_eq!(names(&config), left);
        // Another name is another server, also if it is written like this one in a script.
        let config = load(&global, "[mcp.2docs]\ncommand = [\"b\"]\n").unwrap();
        assert_eq!(names(&config).len(), all.len() + 1);
    }
}

/// A permission names an address, however the address is written.
#[test]
fn a_permitted_host_is_the_same_address_in_every_spelling() {
    let reference = "headers = { X = \"$TOKEN\" }\n";
    for (entry, url, allowed) in [
        ("localhost:443", "https://localhost/", true),
        ("localhost:443", "https://localhost:443/", true),
        ("localhost:443", "http://localhost/", false),
        ("localhost:80", "http://localhost/", true),
        ("localhost:80", "http://localhost:80/", true),
        ("localhost:80", "https://localhost/", false),
        ("localhost", "http://localhost:80/", true),
        ("localhost", "https://localhost:443/", true),
        ("localhost", "http://localhost:443/", false),
        ("LOCALHOST:8080", "http://localhost:8080/", true),
        ("[0:0:0:0:0:0:0:1]:9000", "http://[::1]:9000/", true),
        ("[::1]", "http://[0:0:0:0:0:0:0:1]/", true),
        ("[2001:DB8::a]", "https://[2001:db8:0:0::A]/", true),
        ("[::1]", "https://[::2]/", false),
    ] {
        let global = format!("[mcp]\nproject_env = [\"TOKEN\"]\nproject_hosts = [\"{entry}\"]\n");
        // The reference needs https or loopback, so this also says what is taken for loopback.
        let got = load(&global, &format!("[mcp.x]\nurl = \"{url}\"\n{reference}"));
        assert_eq!(got.is_ok(), allowed, "{entry} and {url}: {got:?}");
    }
    let global = "[mcp]\nproject_env = [\"TOKEN\"]\nproject_hosts = [\"[2001:db8::a]\"]\n";
    let e = load(global, &format!("[mcp.x]\nurl = \"http://[2001:db8::a]/\"\n{reference}")).unwrap_err();
    assert!(e.loosens && e.message.contains("https://"), "{e}");
}

/// What is checked depends on the table, not on what the server is called.
#[test]
fn a_server_can_be_called_like_a_key() {
    load("", "[mcp.x]\nenabled = false\n[mcp.\"x.sandbox\"]\nenabled = false\n").unwrap();
    for name in ["docs", "headers", "env", "\"dev.headers.local\""] {
        let env = "command = [\"a\"]\nenv = { WORD = \"one\", word = \"two\" }\n";
        parse(&format!("[mcp.{name}]\n{env}")).unwrap_or_else(|e| panic!("{name}: {e}"));
        let headers = "url = \"https://x\"\nheaders = { X = \"a\", x = \"b\" }\n";
        assert!(parse(&format!("[mcp.{name}]\n{headers}")).unwrap_err().message.contains("twice"), "{name}");
    }
}
