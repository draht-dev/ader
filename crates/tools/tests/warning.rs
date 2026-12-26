//! What the user is told about programs that run without a sandbox.

use ader_config::Config;
use ader_hooks::Redactor;
use ader_tools::ToolHost;

/// The warning names what runs with the user's rights, and what `allow.net` keeps from running.
#[test]
fn the_warning_names_what_the_sandbox_does_not_hold() {
    let off = "sandbox.backend = \"off\"\n";
    let exec = "allow.exec = [\"sh\"]\n";
    let net = "allow.net = [\"docs.example\"]\n";
    let server = "[mcp.docs]\ncommand = [\"sh\"]\n";
    let outside = "[mcp.own]\ncommand = [\"sh\"]\nsandbox = false\n";
    let remote = "[mcp.web]\nurl = \"https://docs.example/mcp\"\n";
    let switched_off = "[mcp.docs]\ncommand = [\"sh\"]\nenabled = false\n";
    let (commands, servers, own) = ("by exec", "MCP servers that are programs", "with `sandbox = false`");
    // The configuration, what runs and what does not.
    let cases: [(&[&str], &[&str], &[&str]); 13] = [
        (&[off], &[], &[]),
        (&[off, exec], &[commands], &[]),
        (&[off, server], &[servers], &[]),
        (&[off, outside], &[own], &[]),
        (&[off, exec, server, outside], &[commands, servers], &[]),
        (&[off, remote], &[], &[]),
        (&[off, switched_off], &[], &[]),
        (&[off, net, exec], &[], &[commands]),
        (&[off, net, server], &[], &[servers]),
        (&[off, net, exec, server, outside], &[own], &[commands, servers]),
        (&[off, net, outside], &[own], &[]),
        // The user took it out of the sandbox by its name.
        (&[outside], &[], &[]),
        (&[exec, server], &[], &[]),
    ];
    let dir = tempfile::tempdir().unwrap();
    for (parts, runs, refused) in cases {
        let config = Config::parse(&parts.concat(), dir.path()).unwrap();
        let host = ToolHost::new(dir.path().to_path_buf(), &config, Redactor::default()).unwrap();
        let warning = host.sandbox_warning().unwrap_or_default();
        assert_eq!(warning.is_empty(), runs.is_empty() && refused.is_empty(), "{parts:?}: {warning}");
        let (no, yes) = match warning.split_once("are refused") {
            Some((no, yes)) => (no, yes),
            None => ("", warning.as_str()),
        };
        for what in [commands, servers, own] {
            assert_eq!(yes.contains(what), runs.contains(&what), "{parts:?}: {what}: {warning}");
            assert_eq!(no.contains(what), refused.contains(&what), "{parts:?}: {what}: {warning}");
        }
    }
}
