//! Programs that start a server and connect to it, as many tests do (draht-dev/ader#78). Under bubblewrap each call has
//! a network of its own, which nothing leads into or out of.

mod common;

use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::Duration;

use ader_config::{NetRule, SandboxBackend};
use ader_tools::ToolHost;
use common::{bwrap_problem, call, code, each_backend, host, on_path, sh, Fixture};
use serde_json::{json, Value};

/// Answers one request on port 3999 of `$ARGV[0]`, once it says that it listens.
const SERVER: &str = r#"
use IO::Socket::INET;
$| = 1;
my $l = IO::Socket::INET->new(Listen => 5, LocalAddr => $ARGV[0], LocalPort => 3999) or die "no server: $@";
print "listening\n";
my $c = $l->accept;
while (<$c>) { last if /^\r?\n$/ }
print $c "HTTP/1.0 200 OK\r\nContent-Length: 8\r\n\r\nby perl\n";
"#;

const CLIENT: &str = r#"
use IO::Socket::INET;
my $s = IO::Socket::INET->new(PeerAddr => $ARGV[0], PeerPort => 3999) or die "no connection: $@";
print $s "GET / HTTP/1.0\r\n\r\n";
print <$s>;
"#;

fn skip() -> bool {
    if let Some(why) = bwrap_problem() {
        eprintln!("SKIPPED bwrap backend: {why}");
        return true;
    }
    if !on_path("perl") {
        eprintln!("SKIPPED: `perl` is not on PATH");
    }
    !on_path("perl")
}

fn with_net(f: &Fixture, backend: SandboxBackend, net: &[&str]) -> ToolHost {
    host(f.root(), backend, |c| c.allow.net = net.iter().map(|r| NetRule::parse(r).unwrap()).collect())
}

/// Starts the server, waits for it and runs `client`, in one call.
fn serve(h: &ToolHost, listen: &str, client: &str) -> Value {
    let script = format!(
        "perl -e \"$0\" {listen} > src/log & n=0; until grep -q listening src/log; do n=$((n+1)); \
         [ $n -lt 100 ] || exit 9; sleep 0.05; done; {client}"
    );
    call(h, json!({"cmd": "sh", "args": ["-c", script, SERVER, CLIENT], "timeout_s": 20})).unwrap()
}

#[test]
fn a_program_reaches_the_server_it_started() {
    if skip() {
        return;
    }
    let f = Fixture::new();
    for net in [&[][..], &["example.com"]] {
        let h = with_net(&f, SandboxBackend::Bwrap, net);
        for address in ["localhost", "127.0.0.1"] {
            let mut clients = vec![format!("perl -e \"$1\" {address}")];
            if on_path("curl") {
                // It asks the proxy for every host that `NO_PROXY` does not name.
                clients.push(format!("curl -sSf http://{address}:3999/"));
            }
            for client in clients {
                let r = serve(&h, address, &client);
                assert!(r["stdout"].as_str().unwrap().contains("by perl"), "{net:?}: {client}: {r}");
                assert_eq!((code(&r), r.get("net_refused")), (0, None), "{net:?}: {client}: {r}");
            }
        }
    }
}

#[test]
fn a_server_of_a_program_cannot_be_reached_from_outside() {
    if skip() {
        return;
    }
    let f = Fixture::new();
    // A free port of this machine, and most likely still free in a second.
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    for net in [&[][..], &["example.com"]] {
        let h = with_net(&f, SandboxBackend::Bwrap, net);
        let script = format!(
            "use IO::Socket::INET; my $l = IO::Socket::INET->new(Listen => 5, LocalAddr => '0.0.0.0', \
             LocalPort => {port}) or exit 7; sleep 2; \
             IO::Socket::INET->new(PeerAddr => '127.0.0.1', PeerPort => {port}) or exit 8; exit 0"
        );
        let reached = thread::scope(|scope| {
            let program = scope.spawn(|| {
                call(&h, json!({"cmd": "sh", "args": ["-c", "perl -e \"$0\"", script], "timeout_s": 20}))
            });
            let mut reached = false;
            while !program.is_finished() {
                reached |= TcpStream::connect(("127.0.0.1", port)).is_ok();
                thread::sleep(Duration::from_millis(20));
            }
            let r = program.join().unwrap().unwrap();
            assert_eq!(code(&r), 0, "{net:?}: it did not listen the whole time: {r}");
            reached
        });
        assert!(!reached, "{net:?}");
    }
}

/// A server of this machine is behind the proxy, so a program has to ask there if one is listed.
#[test]
fn programs_ask_the_proxy_for_this_machine_only_if_it_is_listed() {
    if skip() {
        return;
    }
    let f = Fixture::new();
    for (net, expected) in [
        ("example.com", "localhost,127.0.0.1,::1"),
        ("localhost:3000", ""),
        ("app.localhost:3000", ""),
        ("127.0.0.1:8080", ""),
        ("[::1]:8080", ""),
    ] {
        let r = sh(&with_net(&f, SandboxBackend::Bwrap, &[net]), "echo \"$NO_PROXY $no_proxy\"");
        assert_eq!(r["stdout"], format!("{expected} {expected}\n"), "{net}: {r}");
    }
}

#[test]
fn the_address_of_localhost_is_known() {
    let f = Fixture::new();
    each_backend(|backend| {
        let r = sh(&with_net(&f, backend, &[]), "grep -c localhost /etc/hosts");
        assert_eq!(code(&r), 0, "{backend:?}: {r}");
    });
}
