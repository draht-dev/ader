//! Programs that start a server and connect to it, as many tests do (draht-dev/ader#78). Under bubblewrap each call has
//! a network of its own, which nothing leads into or out of. Under Landlock there is none, and the result says so.

mod common;

use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::Duration;

use ader_config::{NetRule, SandboxBackend};
use ader_tools::ToolHost;
use common::{bwrap_problem, call, code, each_backend, host, landlock_problem, on_path, sh, Fixture};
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
    // A log in the project could still be the one of the call before.
    let script = format!(
        "log=$TMPDIR/log; perl -e \"$0\" {listen} > \"$log\" & n=0; until grep -qs listening \"$log\"; do \
         n=$((n+1)); [ $n -lt 300 ] || exit 9; sleep 0.05; done; {client}"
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
    // A free port that stays free: below the range from which Linux gives ports to the servers of other tests.
    let first = 20_000 + (std::process::id() % 10_000) as u16;
    let port = (first..).find(|port| TcpListener::bind(("127.0.0.1", *port)).is_ok()).unwrap();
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

fn hint(result: &Value) -> &str {
    result["sandbox_hint"].as_str().unwrap_or_default()
}

/// A program that prints `text` and fails.
fn failed(h: &ToolHost, text: &str) -> Value {
    let args = json!(["-c", "printf '%s\\n' \"$0\" >&2; exit 1", text]);
    call(h, json!({"cmd": "sh", "args": args})).unwrap()
}

/// Seen under Landlock: Node 24 with `listen`, `connect` and `fetch`, Bun 1.4 with `serve` and `fetch`, Python 3.13, Rust 1.99, Go 1.26 with
/// `httptest` and as a client, curl 8 and wget 1.
const NO_SOCKET: [&str; 12] = [
    "Error: listen EPERM: operation not permitted 127.0.0.1",
    "Error: connect EPERM 127.0.0.1:5432 - Local (undefined:undefined)",
    "[TypeError: fetch failed] {\n  [cause]: AggregateError [EPERM]: ",
    "error: EPERM: operation not permitted, listen\n syscall: \"listen\",",
    "TypeError: EPERM: Was there a typo in the url or port?\n  path: \"http://127.0.0.1:3999/\",",
    "    _socket.socket.__init__(self, family, type, proto, fileno)\nPermissionError: [Errno 1] Operation not permitted",
    "called `Result::unwrap()` on an `Err` value: Os { code: 1, kind: PermissionDenied, message: \"Operation not permitted\" }",
    "Error: cannot start the server: Operation not permitted (os error 1)",
    "panic: httptest: failed to listen on a port: listen tcp6 [::1]:0: socket: operation not permitted",
    "Get \"http://localhost:3999/\": dial tcp 127.0.0.1:3999: socket: operation not permitted",
    "curl: (7) Failed to connect to localhost:3999 after 0 ms: Could not connect to server",
    "Connecting to 127.0.0.1:3999... failed: Operation not permitted.",
];

#[test]
fn a_program_that_gets_no_socket_is_told_that_the_project_is_not_at_fault() {
    if let Some(why) = landlock_problem() {
        eprintln!("SKIPPED landlock backend: {why}");
        return;
    }
    let f = Fixture::new();
    let h = with_net(&f, SandboxBackend::Landlock, &[]);
    for text in NO_SOCKET {
        let r = failed(&h, text);
        for part in ["no network sockets", "local server", "bubblewrap", "tell"] {
            assert!(hint(&r).contains(part), "{text}: no `{part}` in {r}");
        }
        assert!(!hint(&r).contains("tools.fs") && !hint(&r).contains("[allow]"), "{text}: {r}");
    }
    // Another call that the filter refuses has nothing to do with a folder either.
    let r = failed(&h, "unshare: unshare failed: Operation not permitted");
    assert_eq!(hint(&r), "", "{r}");
    if on_path("perl") {
        let r = sh(&h, "perl -MSocket -e 'socket(S, PF_INET, SOCK_STREAM, 0) or die qq(connect EPERM\\n)'");
        assert!(hint(&r).contains("no network sockets"), "{r}");
    }
}

/// Seen under bubblewrap, from the same programs, psql 17 and netcat.
const NOBODY_LISTENS: [&str; 10] = [
    "Error: connect ECONNREFUSED 127.0.0.1:5432",
    "      Error: connect ECONNREFUSED ::1:3999",
    "TypeError: ECONNREFUSED: Unable to connect. Is the computer able to access the url?\n  path: \"http://localhost:3999/x\",",
    "error: Unable to connect. Is the computer able to access the url?\n  path: \"http://127.0.0.1:3999/\",\n errno: 0,",
    "ConnectionRefusedError: [Errno 111] Connection refused",
    "called `Result::unwrap()` on an `Err` value: Os { code: 111, kind: ConnectionRefused, message: \"Connection refused\" }",
    "Get \"http://localhost:3999/\": dial tcp 127.0.0.1:3999: connect: connection refused",
    "curl: (7) Failed to connect to localhost:3999 after 0 ms: Could not connect to server",
    "Connecting to localhost (localhost)|::1|:3999... failed: Connection refused.",
    "psql: error: connection to server at \"127.0.0.1\", port 5432 failed: Connection refused",
];

#[test]
fn a_program_that_finds_nobody_on_this_machine_is_told_whom_it_can_reach() {
    if skip() {
        return;
    }
    let f = Fixture::new();
    for net in [&[][..], &["example.com"]] {
        let h = with_net(&f, SandboxBackend::Bwrap, net);
        for text in NOBODY_LISTENS {
            let r = failed(&h, text);
            for part in ["127.0.0.1", "same call", "earlier call"] {
                assert!(hint(&r).contains(part), "{net:?}: {text}: no `{part}` in {r}");
            }
        }
        for other in [
            "curl: (7) Failed to connect to 192.0.2.1:443 after 0 ms: Could not connect to server",
            "Error: connect ECONNREFUSED 10.0.0.5:80",
            "Error: connect ECONNREFUSED 2001:db8::1:80",
            "cannot connect to `127.0.0.1:8080`: Connection refused (os error 111)",
            "(pass) tries again after ECONNREFUSED",
        ] {
            assert_eq!(hint(&failed(&h, other)), "", "{net:?}: {other}");
        }
        let fine = sh(&h, "echo 'connect ECONNREFUSED 127.0.0.1:5432' >&2");
        assert_eq!((code(&fine), hint(&fine)), (0, ""), "{fine}");
    }
    // One hint, even if there is a reason for two.
    let h = with_net(&f, SandboxBackend::Bwrap, &[]);
    let both = format!("getaddrinfo EAI_AGAIN registry.npmjs.org\n{}", NOBODY_LISTENS[0]);
    let r = failed(&h, &both);
    assert!(hint(&r).contains("no network here") && !hint(&r).contains("same call"), "{r}");
}

/// A server of this machine is behind the proxy, so a program has to ask there if one is listed.
#[test]
fn programs_ask_the_proxy_for_this_machine_only_if_it_is_listed() {
    if skip() {
        return;
    }
    let f = Fixture::new();
    for (net, expected) in [
        ("example.com", "localhost,127.0.0.1,::1,[::1]"),
        // Nobody calls their own server that, so both can be reached.
        ("0.0.0.0:3000", "localhost,127.0.0.1,::1,[::1]"),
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
