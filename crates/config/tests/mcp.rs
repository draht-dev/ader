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
    let cases: &[(&str, usize, &str)] = &[
        ("[mcp]\ndocs = 1\n", 2, "mcp.docs"),
        ("[mcp.docs]\ncommand = \"npx\"\n", 2, "mcp.docs.command"),
        ("[mcp.docs]\ncommand = []\n", 2, "mcp.docs.command"),
        ("[mcp.docs]\ncommand = [\"a\", 1]\n", 2, "mcp.docs.command"),
        ("[mcp.docs]\ncommand = [\"./server\"]\n", 2, "mcp.docs.command"),
        ("[mcp.docs]\ncommand = [\"a\", \"--key=$KEY\"]\n", 2, "mcp.docs.command"),
        ("[mcp.docs]\ncommand = [\"a\"]\ncwd = \"x\"\n", 3, "mcp.docs.cwd"),
        ("[mcp.docs]\ncommand = [\"a\"]\nenabled = \"no\"\n", 3, "mcp.docs.enabled"),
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
        ("[mcp.x-y]\ncommand = [\"b\"]\n", "[mcp.x_y]\ncommand = [\"b\"]\n", 1, "mcp.x_y"),
        // No sandbox, no program of a cloned repository.
        ("[sandbox]\nbackend = \"off\"\n", "[mcp.x]\ncommand = [\"a\"]\n", 2, "mcp.x.command"),
        ("", "[sandbox]\nbackend = \"off\"\n[mcp.x]\ncommand = [\"a\"]\n", 4, "mcp.x.command"),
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
    let global = "[mcp]\nproject_env = [\"TOKEN\"]\nproject_hosts = [\"MCP.example.com\", \"127.0.0.1:9000\"]\n\
                  [mcp.a]\ncommand = [\"a\"]\nenv = { K = \"$OPENAI_API_KEY\" }\n[mcp.b]\ncommand = [\"b\"]\n";
    let project = "[mcp.b]\nenabled = false\n[mcp.unknown]\nenabled = false\n\
                   [mcp.plain]\ncommand = [\"c\"]\nenv = { MODE = \"x\" }\n\
                   [mcp.remote]\nurl = \"https://mcp.example.com/mcp\"\nheaders = { Authorization = \"Bearer $TOKEN\" }\n\
                   [mcp.local]\nurl = \"http://127.0.0.1:9000/mcp\"\nheaders = { X = \"$TOKEN\" }\n";
    let config = load(global, project).unwrap();
    assert_eq!(names(&config), ["a", "local", "plain", "remote"]);
    // Off in the global file stays off.
    let off = "[mcp.a]\ncommand = [\"a\"]\nenabled = false\n";
    assert!(names(&load(off, "[mcp.a]\nenabled = false\n").unwrap()).is_empty());
    // Without a project file the global servers are the servers.
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("global.toml");
    fs::write(&file, global).unwrap();
    assert_eq!(names(&Config::load_layered(Some(&file), dir.path()).unwrap()), ["a", "b"]);
}
