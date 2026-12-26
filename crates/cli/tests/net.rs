//! The network of programs started by `exec`: none by default, and with `allow.net` only ader's
//! proxy, which lets listed hosts through. Under bubblewrap; the other backends refuse.

mod common;

use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ader_config::{Config, NetRule, SandboxBackend};
use ader_engine::{CallContext, Host, HostError};
use ader_hooks::Redactor;
use ader_tools::ToolHost;
use common::{bwrap_problem, call, code, landlock_problem, on_path, tool_host, Fixture};
use serde_json::{json, Value};

/// Sends its arguments to the proxy the environment names, one write each, and prints the answer.
const CLIENT: &str = r"
use IO::Socket::INET;
$| = 1;
my ($host, $port) = ($ENV{HTTP_PROXY} // '') =~ m{^http://(.+):(\d+)$} or exit 5;
my $s = IO::Socket::INET->new(PeerAddr => $host, PeerPort => $port) or exit 6;
$s->autoflush(1);
for (@ARGV) { print $s $_; select(undef, undef, undef, 0.05) if @ARGV > 1 }
local $/;
print <$s>;
";

/// An HTTP server on this machine that keeps what it was sent and always answers `body`.
struct Server {
    port: u16,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn start(body: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        thread::spawn(move || {
            for stream in listener.incoming() {
                serve(stream.unwrap(), body, &log);
            }
        });
        Self { port, seen }
    }

    fn name(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

/// Answers once the head is there and ends its side; keeps what else comes until the client closes.
fn serve(mut stream: TcpStream, body: &str, log: &Mutex<Vec<String>>) {
    let mut held = Vec::new();
    let mut answered = false;
    let mut buf = [0u8; 4096];
    while let Ok(n @ 1..) = stream.read(&mut buf) {
        held.extend_from_slice(&buf[..n]);
        if !answered && held.windows(4).any(|w| w == b"\r\n\r\n") {
            answered = true;
            // Long enough for the rest of a body to come.
            thread::sleep(Duration::from_millis(150));
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len());
            let _ = stream.shutdown(Shutdown::Write);
        }
    }
    log.lock().unwrap().push(String::from_utf8_lossy(&held).into_owned());
}

fn net_host(root: &Path, backend: SandboxBackend, rules: &[String], redactor: Redactor) -> ToolHost {
    let mut config = Config::default();
    config.sandbox.backend = backend;
    config.allow.exec = vec!["perl".into(), "curl".into()];
    config.allow.net = rules.iter().map(|r| NetRule::parse(r).unwrap()).collect();
    tool_host(root, &config, redactor, None)
}

fn bwrap_host(root: &Path, rules: &[String]) -> ToolHost {
    net_host(root, SandboxBackend::Bwrap, rules, Redactor::default())
}

fn perl(h: &ToolHost, script: &str, args: &[&str]) -> Result<Value, HostError> {
    let mut all = vec!["-e", script];
    all.extend(args);
    call(h, json!({"cmd": "perl", "args": all, "timeout_s": 20}))
}

fn ask(h: &ToolHost, parts: &[&str]) -> Value {
    perl(h, CLIENT, parts).unwrap()
}

fn stdout(r: &Value) -> &str {
    r["stdout"].as_str().unwrap()
}

fn skip() -> bool {
    if let Some(why) = bwrap_problem() {
        eprintln!("SKIPPED bwrap backend: {why}");
        return true;
    }
    lacks("perl")
}

fn lacks(program: &str) -> bool {
    if !on_path(program) {
        eprintln!("SKIPPED: `{program}` is not on PATH");
    }
    !on_path(program)
}

/// The next connection, which must come soon.
fn accept(listener: &TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let started = Instant::now();
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                return stream;
            }
            Err(e) => assert!(started.elapsed() < Duration::from_secs(5), "nobody connected: {e}"),
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn net_lines(root: &Path) -> Vec<Value> {
    let text = fs::read_to_string(root.join(".ader/audit.jsonl")).unwrap();
    let lines = text.lines().map(|l| serde_json::from_str::<Value>(l).unwrap());
    lines.filter(|l| l["function"] == "@net").collect()
}

#[test]
fn a_program_reaches_listed_hosts_through_the_proxy() {
    if skip() {
        return;
    }
    let f = Fixture::new();
    let (listed, other) = (Server::start("hello"), Server::start("never"));
    let h = bwrap_host(f.root(), &[listed.name()]);
    let (yes, no) = (listed.name(), other.name());

    // The host of the request line counts, not what the `Host` header claims.
    let r = ask(
        &h,
        &[&format!("GET http://{yes}/a?b=c HTTP/1.1\r\nHost: {no}\r\nProxy-Authorization: x\r\n\r\n")],
    );
    assert!(stdout(&r).starts_with("HTTP/1.1 200 OK\r\n") && stdout(&r).ends_with("\r\n\r\nhello"), "{r}");
    let seen = listed.seen().pop().unwrap();
    assert!(seen.starts_with(&format!("GET /a?b=c HTTP/1.1\r\nHost: {yes}\r\n")), "{seen}");
    assert!(!seen.contains(&no) && !seen.to_lowercase().contains("proxy-"), "{seen}");

    let r = ask(&h, &[&format!("CONNECT {yes} HTTP/1.1\r\n\r\n"), "GET /tunnel HTTP/1.0\r\n\r\n"]);
    assert!(stdout(&r).starts_with("HTTP/1.1 200 ") && stdout(&r).ends_with("hello"), "{r}");
    assert!(listed.seen().pop().unwrap().starts_with("GET /tunnel "));
    assert_eq!(r.get("net_refused"), None, "{r}");

    for request in [
        format!("GET http://{no}/ HTTP/1.1\r\n\r\n"),
        format!("CONNECT {no} HTTP/1.1\r\n\r\nGET / HTTP/1.0\r\n\r\n"),
        format!("CONNECT localhost:{} HTTP/1.1\r\n\r\n", listed.port),
        "CONNECT example.com:443 HTTP/1.1\r\n\r\n".to_owned(),
    ] {
        let r = ask(&h, &[&request]);
        assert!(
            stdout(&r).starts_with("HTTP/1.1 403 ") && stdout(&r).contains("allow.net"),
            "{request}: {r}"
        );
        assert_eq!(r["net_refused"].as_array().unwrap().len(), 1, "{r}");
    }
    assert!(other.seen().is_empty());
    assert_eq!(listed.seen().len(), 2);
}

#[test]
fn there_is_no_way_around_the_proxy() {
    if skip() {
        return;
    }
    let f = Fixture::new();
    let server = Server::start("never");
    // Everything that is tried here is listed: only the way is wrong.
    let h = bwrap_host(f.root(), &[server.name(), "192.0.2.1".into(), "192.0.2.1:53".into()]);
    let exit = |script: &str| code(&perl(&h, script, &[]).unwrap());
    let connect = |to: &str, port: u16| {
        exit(&format!(
            "use Socket; socket(S, PF_INET, SOCK_STREAM, 0) or exit 7; \
             connect(S, sockaddr_in({port}, inet_aton('{to}'))) or exit 9; exit 0"
        ))
    };
    assert_eq!(connect("127.0.0.1", 3128), 0, "the proxy itself can be reached");
    assert_eq!(connect("127.0.0.1", server.port), 9, "a direct connection to a listed address");
    assert_eq!(connect("192.0.2.1", 443), 9, "a direct connection to another machine");
    for (family, kind) in [("PF_INET", "SOCK_DGRAM"), ("PF_INET6", "SOCK_DGRAM"), ("PF_NETLINK", "SOCK_RAW")]
    {
        let script = format!("use Socket; socket(S, {family}, {kind}, 0) or exit 7; exit 0");
        assert_eq!(exit(&script), 7, "{family} {kind}");
    }
    assert_eq!(exit("exit(gethostbyname('example.com') ? 0 : 7)"), 7, "a name was resolved");
    assert!(server.seen().is_empty());
}

#[test]
fn programs_find_the_proxy_by_themselves() {
    if skip() || lacks("curl") {
        return;
    }
    let f = Fixture::new();
    let server = Server::start("by curl");
    let h = bwrap_host(f.root(), &[server.name()]);
    let curl =
        |url: &str| call(&h, json!({"cmd": "curl", "args": ["-sS", "-f", url], "timeout_s": 20})).unwrap();
    let r = curl(&format!("http://{}/", server.name()));
    assert_eq!((code(&r), stdout(&r)), (0, "by curl"), "{r}");
    let r = curl("https://example.com/");
    assert!(code(&r) != 0 && r["net_refused"] == json!(["example.com:443"]), "{r}");

    let vars = "print join(',', map { \"$_=$ENV{$_}\" } sort grep { /proxy/i } keys %ENV)";
    let at = "http://127.0.0.1:3128";
    let want =
        format!("HTTPS_PROXY={at},HTTP_PROXY={at},NO_PROXY=,http_proxy={at},https_proxy={at},no_proxy=");
    assert_eq!(stdout(&perl(&h, vars, &[]).unwrap()), want);
    // Without listed hosts there is no proxy and none is named.
    assert_eq!(stdout(&perl(&bwrap_host(f.root(), &[]), vars, &[]).unwrap()), "");
}

#[test]
fn a_connection_carries_one_request() {
    if skip() {
        return;
    }
    let f = Fixture::new();
    let server = Server::start("one");
    let h = bwrap_host(f.root(), &[server.name()]);
    let get = |path: &str| format!("GET http://{}/{path} HTTP/1.1\r\n\r\n", server.name());
    let r = ask(&h, &[&format!("{}{}", get("first"), get("second"))]);
    assert_eq!(stdout(&r).matches("HTTP/1.1 ").count(), 1, "{r}");
    let seen = server.seen();
    assert!(seen.len() == 1 && seen[0].contains("/first") && !seen[0].contains("second"), "{seen:?}");
}

#[test]
fn a_backend_that_cannot_hold_a_program_to_the_list_refuses_to_run_it() {
    if lacks("perl") {
        return;
    }
    let f = Fixture::new();
    let rules = ["example.com".to_owned()];
    let host = |backend| net_host(f.root(), backend, &rules, Redactor::default());
    if landlock_problem().is_some() {
        eprintln!("the native backend does not work here at all");
    }
    let cases = [
        ("landlock", host(SandboxBackend::Landlock)),
        ("off", host(SandboxBackend::Off)),
        // `auto` must not fall back to the native backend.
        ("auto", host(SandboxBackend::Auto).with_bwrap("/nonexistent/bwrap".into())),
        ("bwrap", host(SandboxBackend::Bwrap).with_bwrap("/nonexistent/bwrap".into())),
    ];
    for (name, h) in cases {
        let e = perl(&h, "open(F, '>', 'ran'); exit 0", &[]).unwrap_err();
        assert_eq!((e.name.as_str(), &e.fields["rule"]), ("Violation", &json!("sandbox")), "{name}: {e:?}");
        assert!(e.message.contains("allow.net"), "{name}: {e:?}");
        assert!(!f.root().join("ran").exists(), "{name}: the program ran");
    }
    assert!(host(SandboxBackend::Off).sandbox_warning().unwrap().contains("allow.net"));
}

/// A cloned repository must not get a program more network than the user's own file allows.
#[test]
fn a_project_that_empties_the_list_does_not_free_programs_from_it() {
    if lacks("perl") {
        return;
    }
    let f = Fixture::new();
    let config = |backend: &str| {
        let global = f.outside().join("ader.toml");
        let text = "[allow]\nexec = [\"perl\"]\nnet = [\"example.com\"]\n[sandbox]\nbackend = ";
        fs::write(&global, format!("{text}\"{backend}\"\n")).unwrap();
        fs::write(f.root().join("ader.toml"), "[allow]\nnet = []\n").unwrap();
        Config::load_layered(Some(&global), f.root()).unwrap()
    };
    let h = tool_host(f.root(), &config("off"), Redactor::default(), None);
    let e = perl(&h, "open(F, '>', 'ran'); exit 0", &[]).unwrap_err();
    assert_eq!((e.name.as_str(), &e.fields["rule"]), ("Violation", &json!("sandbox")), "{e:?}");
    assert!(!f.root().join("ran").exists(), "the program ran");
    assert!(h.sandbox_warning().unwrap().contains("allow.net"), "{:?}", h.sandbox_warning());
    // Inside a sandbox an empty list is what it says: nothing can be reached, and the program may run.
    let server = Server::start("never");
    for (backend, problem) in [("bwrap", bwrap_problem()), ("landlock", landlock_problem())] {
        if let Some(why) = problem {
            eprintln!("SKIPPED {backend} backend: {why}");
            continue;
        }
        let h = tool_host(f.root(), &config(backend), Redactor::default(), None);
        for (address, port) in [("127.0.0.1", server.port), ("192.0.2.1", 443)] {
            let connects = format!(
                "socket(S, PF_INET, SOCK_STREAM, 0) && connect(S, sockaddr_in({port}, inet_aton('{address}')))"
            );
            let script = format!("use Socket; exit({connects} ? 3 : 0)");
            assert_eq!(code(&perl(&h, &script, &[]).unwrap()), 0, "{backend}: {address}");
        }
    }
    assert!(server.seen().is_empty());
}

#[test]
fn the_proxy_and_its_connections_end_with_the_call() {
    if skip() {
        return;
    }
    let f = Fixture::new();
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let name = silent.local_addr().unwrap().to_string();
    let h = bwrap_host(f.root(), std::slice::from_ref(&name));
    let started = Instant::now();
    let request = format!("CONNECT {name} HTTP/1.1\r\n\r\nhello");
    let r = call(&h, json!({"cmd": "perl", "args": ["-e", CLIENT, request], "timeout_s": 1})).unwrap();
    assert_eq!(r["timed_out"], true, "{r}");
    assert!(started.elapsed() < Duration::from_secs(8), "{:?}", started.elapsed());
    let mut stream = accept(&silent);
    let mut got = String::new();
    stream.read_to_string(&mut got).expect("the connection was left open");
    assert_eq!(got, "hello");
}

/// Whether a tunnel had done its work is only known to the program. One that was killed had not.
#[test]
fn a_tunnel_is_an_error_when_the_program_is_killed_and_not_when_it_ends() {
    if skip() {
        return;
    }
    let f = Fixture::new();
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let name = silent.local_addr().unwrap().to_string();
    let h = bwrap_host(f.root(), std::slice::from_ref(&name));
    let request = format!("CONNECT {name} HTTP/1.1\r\n\r\nhello");
    let run = |script: &str, timeout_s: u64, cancel_after: Option<Duration>| {
        let cancel = AtomicBool::new(false);
        let args = json!({"cmd": "perl", "args": ["-e", script, request], "timeout_s": timeout_s});
        thread::scope(|scope| {
            if let Some(after) = cancel_after {
                let cancel = &cancel;
                scope.spawn(move || {
                    thread::sleep(after);
                    cancel.store(true, Ordering::SeqCst);
                });
            }
            h.call("exec", args, &CallContext::new(Instant::now() + Duration::from_secs(60), &cancel))
        })
    };
    // Leaves after the answer of the proxy, with the server's side still open.
    let leaves = CLIENT.replace("local $/;\nprint <$s>;", "sysread($s, my $b, 100); print $b;");
    let r = run(&leaves, 20, None).unwrap();
    assert!(stdout(&r).starts_with("HTTP/1.1 200 "), "{r}");
    assert_eq!(run(CLIENT, 1, None).unwrap()["timed_out"], true);
    run(CLIENT, 20, Some(Duration::from_secs(2))).unwrap_err();
    let lines = net_lines(f.root());
    let seen: Vec<_> = lines
        .iter()
        .map(|l| (l["outcome"].as_str().unwrap(), &l["args"]["status"], &l["args"]["sent_bytes"]))
        .collect();
    let (status, sent) = (json!(200), json!(5));
    assert_eq!(seen, [("ok", &status, &sent), ("error", &status, &sent), ("error", &status, &sent)]);
}

#[test]
fn a_program_cannot_send_a_credential_in_the_clear() {
    if skip() {
        return;
    }
    let f = Fixture::new();
    let server = Server::start("ok");
    let key = "sk-test-0123456789abcdef";
    let h = net_host(f.root(), SandboxBackend::Bwrap, &[server.name()], Redactor::new([key.to_owned()]));
    let url = format!("http://{}/", server.name());
    let post = |length: usize| format!("POST {url} HTTP/1.1\r\nContent-Length: {length}\r\n\r\nfirst ");
    for parts in [
        vec![format!("GET {url}?k={key} HTTP/1.1\r\n\r\n")],
        vec![format!("GET {url} HTTP/1.1\r\nX-Key: {key}\r\n\r\n")],
        // In two writes, so that no single read holds all of it.
        vec![post(6 + key.len()), key[..12].to_owned(), key[12..].to_owned()],
    ] {
        let r = ask(&h, &parts.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(r["net_refused"], json!([server.name()]), "{r}");
        assert!(stdout(&r).starts_with("HTTP/1.1 403 ") && stdout(&r).contains("credential"), "{r}");
    }
    thread::sleep(Duration::from_millis(300));
    assert!(!format!("{:?}", server.seen()).contains("sk-test"), "{:?}", server.seen());
    let r = ask(&h, &[&post(12), "second"]);
    assert!(stdout(&r).starts_with("HTTP/1.1 200 "), "{r}");
    assert!(server.seen().pop().unwrap().ends_with("first second"));
}

#[test]
fn connections_of_programs_are_in_the_audit_log() {
    if skip() {
        return;
    }
    let f = Fixture::new();
    let server = Server::start("hello");
    let h = bwrap_host(f.root(), &[server.name()]);
    let port = server.port;
    let post = format!("POST http://127.0.0.1:{port}/path-word?query-word HTTP/1.1\r\nX: header-word\r\nContent-Length: 4\r\n\r\nword");
    ask(&h, &[&post]);
    ask(&h, &["CONNECT example.com:443 HTTP/1.1\r\n\r\n"]);
    let lines = net_lines(f.root());
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(
        lines[0]["args"],
        json!({"via": "exec", "method": "POST", "host": "127.0.0.1", "port": port, "status": 200,
               "sent_bytes": 4, "received_bytes": 5})
    );
    assert_eq!(lines[0]["outcome"], "ok");
    assert_eq!((&lines[1]["outcome"], &lines[1]["rule"]), (&json!("violation"), &json!("allow.net")));
    assert_eq!(lines[1]["args"]["host"], "example.com");
    assert!(!format!("{lines:?}").contains("word"), "{lines:?}");
}
