//! `net.fetch` against servers on this machine: what `allow.net` lets through, redirects, addresses,
//! complete answers, limits, credentials and the audit log.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ader_config::{Config, NetRule};
use ader_engine::{CallContext, Host, HostError};
use ader_hooks::Redactor;
use ader_tools::ToolHost;
use serde_json::{json, Value};
use tempfile::TempDir;

/// An HTTP server on 127.0.0.1 that answers each request with what `answer` makes of it. It ends with
/// the test process.
struct Server {
    port: u16,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn start(answer: impl Fn(&str) -> Vec<u8> + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let request = read_request(&mut stream);
                log.lock().unwrap().push(request.clone());
                let _ = stream.write_all(&answer(&request));
            }
        });
        Self { port, seen }
    }

    fn text(body: &'static str) -> Self {
        Self::start(move |_| ok(body))
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn rule(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

fn read_request(stream: &mut TcpStream) -> String {
    let mut held = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let text = String::from_utf8_lossy(&held).to_lowercase();
        if let Some(end) = text.find("\r\n\r\n") {
            let length = text
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "))
                .map_or(0, |n| n.trim().parse::<usize>().unwrap());
            if held.len() >= end + 4 + length {
                break;
            }
        }
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => held.extend_from_slice(&buf[..n]),
        }
    }
    String::from_utf8_lossy(&held).into_owned()
}

fn ok(body: &str) -> Vec<u8> {
    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).into_bytes()
}

fn moved(status: u16, to: &str) -> Vec<u8> {
    format!("HTTP/1.1 {status} Moved\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n").into_bytes()
}

struct Project {
    dir: TempDir,
    host: ToolHost,
}

fn project_with(rules: &[String], redactor: Redactor) -> Project {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.allow.net = rules.iter().map(|r| NetRule::parse(r).unwrap()).collect();
    let host = ToolHost::new(dir.path().to_path_buf(), &config, redactor).unwrap();
    Project { dir, host }
}

fn project(rules: &[String]) -> Project {
    project_with(rules, Redactor::default())
}

impl Project {
    fn fetch(&self, args: Value) -> Result<Value, HostError> {
        let cancel = AtomicBool::new(false);
        self.host.call(
            "net.fetch",
            args,
            &CallContext::new(Instant::now() + Duration::from_secs(20), &cancel),
        )
    }

    fn get(&self, url: &str) -> Result<Value, HostError> {
        self.fetch(json!({ "url": url }))
    }

    fn audit(&self) -> Vec<Value> {
        audit(self.dir.path())
    }
}

fn audit(root: &Path) -> Vec<Value> {
    let text = fs::read_to_string(root.join(".ader/audit.jsonl")).unwrap();
    text.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

fn assert_refused(e: &HostError, rule: &str, host: &str) {
    assert_eq!(
        (e.name.as_str(), &e.fields["rule"], &e.fields["kind"]),
        ("Violation", &json!(rule), &json!("policy")),
        "{e:?}"
    );
    assert!(e.message.contains(host), "the refused host is named: {e:?}");
}

#[test]
fn a_request_reaches_listed_hosts_only() {
    let (listed, other) = (Server::text("hello"), Server::text("never"));
    let p = project(&[listed.rule()]);
    let r = p.get(&listed.url("/a?b=c")).unwrap();
    assert_eq!(
        (&r["status"], &r["body"], &r["truncated"]),
        (&json!(200), &json!("hello"), &json!(false)),
        "{r}"
    );
    assert_eq!(r["headers"]["content-length"], "5");
    assert_eq!(r["url"], listed.url("/a?b=c"));
    assert!(listed.seen()[0].starts_with("GET /a?b=c HTTP/1.1\r\n"), "{:?}", listed.seen());

    assert_refused(&p.get(&other.url("/")).unwrap_err(), "allow.net", &other.rule());
    // The same machine under another name, and a host that only looks like the listed one.
    let e = p.get(&format!("http://localhost:{}/", listed.port)).unwrap_err();
    assert_refused(&e, "allow.net", &format!("localhost:{}", listed.port));
    assert_refused(&p.get("https://127.0.0.1/").unwrap_err(), "allow.net", "127.0.0.1:443");
    assert_refused(&p.get("https://example.com/").unwrap_err(), "allow.net", "example.com:443");
    assert!(other.seen().is_empty());
    assert_eq!(listed.seen().len(), 1);
}

#[test]
fn without_listed_hosts_there_is_no_net_fetch() {
    let p = project(&[]);
    assert!(!p.host.functions().contains(&"net.fetch".to_owned()));
    assert!(p.get("https://example.com/").unwrap_err().message.contains("unknown host function"));
    let declared = p.host.catalog().declarations(100_000);
    assert!(!declared.contains("fetch") && !declared.contains("net_refused"), "{declared}");

    let p = project(&["example.com".to_owned()]);
    assert!(p.host.functions().contains(&"net.fetch".to_owned()));
    let declared = p.host.catalog().declarations(100_000);
    assert!(declared.contains("fetch") && declared.contains("net_refused?: Array<string>"), "{declared}");
}

#[test]
fn an_allowed_name_does_not_open_a_private_address() {
    let server = Server::text("inside");
    let name = format!("localhost:{}", server.port);
    let url = format!("http://{name}/");
    let e = project(std::slice::from_ref(&name)).get(&url).unwrap_err();
    assert_refused(&e, "allow.net", &name);
    assert!(e.message.contains("not a public address"), "{e:?}");
    // The address listed for another port does not count.
    let e = project(&[name.clone(), "127.0.0.1".into(), "[::1]".into()]).get(&url).unwrap_err();
    assert_refused(&e, "allow.net", &name);
    assert!(server.seen().is_empty());

    let p = project(&[name, server.rule(), format!("[::1]:{}", server.port)]);
    assert_eq!(p.get(&url).unwrap()["body"], "inside");
    assert!(server.seen()[0].to_lowercase().contains(&format!("host: localhost:{}\r\n", server.port)));
}

#[test]
fn every_redirect_is_checked_again() {
    let secret = Server::text("never");
    let goal = Server::text("goal");
    let (to_secret, to_goal) = (secret.url("/x"), goal.url("/y"));
    let by_name = format!("http://localhost:{}/", goal.port);
    let first = Server::start(move |request| match request.split(' ').nth(1).unwrap() {
        "/secret" => moved(302, &to_secret),
        "/goal" => moved(307, &to_goal),
        "/name" => moved(302, &by_name),
        "/file" => moved(302, "file:///etc/passwd"),
        "/here" => moved(302, "there?q"),
        "/post" => moved(302, "/there"),
        "/loop" => moved(302, "/loop"),
        _ => ok("there"),
    });
    let p = project(&[first.rule(), goal.rule(), format!("localhost:{}", goal.port + 1)]);
    let e = p.get(&first.url("/secret")).unwrap_err();
    assert_refused(&e, "allow.net", &secret.rule());
    assert_refused(&p.get(&first.url("/name")).unwrap_err(), "allow.net", "localhost");
    assert!(p.get(&first.url("/file")).unwrap_err().message.contains("only http and https"));
    assert!(p.get(&first.url("/loop")).unwrap_err().message.contains("more than 10 redirects"));
    assert!(secret.seen().is_empty() && goal.seen().is_empty());

    // Same host: relative, and the credentials of the script go along. Another host: they do not.
    let headers = json!({"authorization": "Bearer mine", "cookie": "a=b", "x-other": "1"});
    let r = p.fetch(json!({"url": first.url("/here"), "headers": headers})).unwrap();
    assert_eq!((&r["body"], &r["url"]), (&json!("there"), &json!(first.url("/there?q"))));
    let last = first.seen().pop().unwrap();
    assert!(last.starts_with("GET /there?q ") && last.contains("Bearer mine"), "{last}");
    let r = p
        .fetch(json!({"url": first.url("/goal"), "method": "POST", "body": "data", "headers": headers}))
        .unwrap();
    assert_eq!((&r["body"], &r["url"]), (&json!("goal"), &json!(goal.url("/y"))));
    let last = goal.seen().pop().unwrap();
    assert!(
        last.starts_with("POST /y ") && last.ends_with("\r\n\r\ndata") && last.contains("x-other: 1"),
        "{last}"
    );
    assert!(!last.contains("Bearer") && !last.contains("a=b"), "{last}");
    // A form that was sent and moved on is then read, without its body.
    p.fetch(json!({"url": first.url("/post"), "method": "POST", "body": "data"})).unwrap();
    let last = first.seen().pop().unwrap();
    assert!(last.starts_with("GET /there ") && last.ends_with("\r\n\r\n"), "{last}");
}

#[test]
fn an_answer_is_complete_or_an_error() {
    let server = Server::start(|request| match request.split(' ').nth(1).unwrap() {
        "/short" => b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhalf".to_vec(),
        "/cut-chunk" => b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nhalf\r\n".to_vec(),
        "/chunked" => b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nfull\r\n0\r\n\r\n".to_vec(),
        "/binary" => b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\na\xff\xfe".to_vec(),
        "/gzip" => b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 2\r\n\r\nhi".to_vec(),
        "/open" => b"HTTP/1.1 200 OK\r\n\r\nuntil close".to_vec(),
        "/none" => b"HTTP/1.1 204 No Content\r\n\r\n".to_vec(),
        "/huge" => b"HTTP/1.1 200 OK\r\nContent-Length: 99999999\r\n\r\n".to_vec(),
        "/missing" => {
            b"HTTP/1.1 404 Not Found\r\nSet-Cookie: a\r\nSet-Cookie: b\r\nContent-Length: 4\r\n\r\ngone"
                .to_vec()
        }
        _ => ok("ok"),
    });
    let p = project(&[server.rule()]);
    for path in ["/short", "/cut-chunk"] {
        let e = p.get(&server.url(path)).unwrap_err();
        assert!(e.message.contains("broke off"), "{path}: {e:?}");
    }
    for path in ["/binary", "/gzip"] {
        let e = p.get(&server.url(path)).unwrap_err();
        assert_eq!(e.fields["status"], 200, "{path}: {e:?}");
    }
    let e = p.get(&server.url("/huge")).unwrap_err();
    assert_eq!((&e.fields["kind"], &e.fields["used"]), (&json!("budget"), &json!(99_999_999)), "{e:?}");
    assert_eq!(p.get(&server.url("/chunked")).unwrap()["body"], "full");
    // The end of this one is only the end of the connection, and the result says so.
    let r = p.get(&server.url("/open")).unwrap();
    assert_eq!((&r["body"], &r["length_unknown"]), (&json!("until close"), &json!(true)));
    let r = p.get(&server.url("/none")).unwrap();
    assert_eq!((&r["status"], &r["body"], r.get("length_unknown")), (&json!(204), &json!(""), None));
    // A status is an answer, not an error.
    let r = p.get(&server.url("/missing")).unwrap();
    assert_eq!(
        (&r["status"], &r["body"], &r["headers"]["set-cookie"]),
        (&json!(404), &json!("gone"), &json!("a, b"))
    );

    let r = p
        .fetch(json!({"url": server.url("/"), "method": "PUT", "headers": {"Content-Type": "text/x"}, "body": "ü"}))
        .unwrap();
    assert_eq!(r["body"], "ok");
    let sent = server.seen().pop().unwrap();
    assert!(
        sent.starts_with("PUT / ") && sent.contains("content-type: text/x") && sent.ends_with("\r\n\r\nü"),
        "{sent}"
    );
    for method in ["DELETE", "POST"] {
        p.fetch(json!({"url": server.url("/"), "method": method})).unwrap();
        assert!(server.seen().pop().unwrap().starts_with(method));
    }
}

#[test]
fn a_large_body_is_cut_like_the_output_of_exec() {
    let text: &'static str = Box::leak("0123456789abcdef\n".repeat(65_536).into_boxed_str());
    let server = Server::text(text);
    let p = project(&[server.rule()]);
    let r = p.get(&server.url("/")).unwrap();
    let kept = r["body"].as_str().unwrap();
    assert_eq!(r["truncated"], true);
    assert_eq!(kept.len() + r["omitted_bytes"].as_u64().unwrap() as usize, text.len());
    let full = fs::read_to_string(p.dir.path().join(r["full_output"].as_str().unwrap())).unwrap();
    assert!(full == text && text.starts_with(kept));
}

/// The files for whole results share a limit. A body that has no room there and is too long for the result is
/// not handed over as if it could still be read.
#[test]
fn a_body_that_can_be_kept_nowhere_is_an_error() {
    let text: &'static str = Box::leak("0123456789abcdef\n".repeat(65_536).into_boxed_str());
    let server =
        Server::start(move |request| ok(if request.starts_with("GET /small") { "small" } else { text }));
    let mut p = project(&[server.rule()]);
    p.host = p.host.with_spill_budget(text.len() as u64 + 1000);
    let r = p.get(&server.url("/")).unwrap();
    assert!(r["truncated"] == true && r["full_output"].is_string(), "{r}");
    let e = p.get(&server.url("/")).unwrap_err();
    assert_eq!(
        (e.name.as_str(), &e.fields["kind"], &e.fields["used"], &e.fields["status"]),
        ("Violation", &json!("budget"), &json!(text.len()), &json!(200)),
        "{e:?}"
    );
    assert!(e.fields["hint"].as_str().unwrap().contains("truncate_kb"), "{e:?}");
    // What fits in the result needs no file.
    assert_eq!(p.get(&server.url("/small")).unwrap()["body"], "small");
    let calls: Vec<_> = p.audit().into_iter().filter(|l| l["function"] == "net.fetch").collect();
    let outcomes: Vec<_> = calls.iter().map(|l| l["outcome"].as_str().unwrap()).collect();
    assert_eq!(outcomes, ["ok", "violation", "ok"]);
}

/// A part of a secret must not stay behind where the body is cut.
#[test]
fn a_body_is_masked_before_it_is_cut() {
    let key = "sk-test-0123456789abcdef";
    let limit = 256 * 1024;
    let text = format!("{}{key}{}", "x".repeat(limit - 10), "y".repeat(100));
    let server = Server::start(move |_| ok(&text));
    let p = project_with(&[server.rule()], Redactor::new([key.to_owned()]));
    let r = p.get(&server.url("/")).unwrap();
    let full = fs::read_to_string(p.dir.path().join(r["full_output"].as_str().unwrap())).unwrap();
    for text in [r["body"].as_str().unwrap(), &full] {
        assert!(text.contains("x[redacted") && !text.contains("sk-test"), "{}", &text[limit - 20..]);
    }
}

#[test]
fn a_request_that_is_cut_off_is_logged_with_what_was_seen() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let rule = server.local_addr().unwrap().to_string();
    thread::spawn(move || {
        let (mut stream, _) = server.accept().unwrap();
        read_request(&mut stream);
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nabc").unwrap();
        thread::sleep(Duration::from_secs(30));
    });
    let p = project(std::slice::from_ref(&rule));
    let cancel = AtomicBool::new(false);
    let ctx = CallContext::new(Instant::now() + Duration::from_secs(60), &cancel);
    thread::scope(|scope| {
        scope.spawn(|| {
            thread::sleep(Duration::from_millis(500));
            cancel.store(true, Ordering::SeqCst);
        });
        p.host.call("net.fetch", json!({"url": format!("http://{rule}/")}), &ctx).unwrap_err()
    });
    let line = p.audit().into_iter().find(|l| l["function"] == "@net").unwrap();
    assert_eq!(
        (&line["outcome"], &line["args"]["status"], &line["args"]["received_bytes"]),
        (&json!("error"), &json!(200), &json!(3)),
        "{line}"
    );
}

#[test]
fn a_request_ends_with_the_script_or_a_cancel() {
    // Accepts and never answers.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let rule = silent.local_addr().unwrap().to_string();
    let p = project(std::slice::from_ref(&rule));
    let args = json!({"url": format!("http://{rule}/")});
    let cancel = AtomicBool::new(false);
    let started = Instant::now();
    let ctx = CallContext::new(started + Duration::from_millis(300), &cancel);
    let e = p.host.call("net.fetch", args.clone(), &ctx).unwrap_err();
    assert!(e.message.contains("time limit"), "{e:?}");
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());

    let started = Instant::now();
    let ctx = CallContext::new(started + Duration::from_secs(60), &cancel);
    let e = thread::scope(|scope| {
        scope.spawn(|| {
            thread::sleep(Duration::from_millis(200));
            cancel.store(true, Ordering::SeqCst);
        });
        p.host.call("net.fetch", args.clone(), &ctx).unwrap_err()
    });
    assert!(e.message.contains("cancelled"), "{e:?}");
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
}

#[test]
fn a_request_with_a_credential_is_not_sent() {
    let key = "sk-test-0123456789abcdef";
    let server = Server::start(move |_| ok(&format!("echo {key}")));
    let p = project_with(&[server.rule()], Redactor::new([key.to_owned()]));
    let basic = "Basic dTpzay10ZXN0LTAxMjM0NTY3ODlhYmNkZWY=";
    for args in [
        json!({"url": server.url(&format!("/?k={key}"))}),
        json!({"url": server.url("/%73k-test-0123456789abcdef")}),
        json!({"url": server.url("/"), "headers": {"authorization": format!("Bearer {key}")}}),
        json!({"url": server.url("/"), "headers": {"authorization": basic}}),
        json!({"url": server.url("/"), "method": "POST", "body": format!("{{\"k\":\"{key}\"}}")}),
    ] {
        let e = p.fetch(args.clone()).unwrap_err();
        assert_refused(&e, "credential", &server.rule());
        assert!(!format!("{e:?}").contains(key));
    }
    assert!(server.seen().is_empty(), "{:?}", server.seen());
    // What a server says goes through the redactor like every other result.
    assert_eq!(p.get(&server.url("/")).unwrap()["body"], "echo [redacted]");
    assert!(!fs::read_to_string(p.dir.path().join(".ader/audit.jsonl")).unwrap().contains(key));
}

/// Under a wildcard the name itself can carry something, to whoever answers the DNS query.
#[test]
fn a_host_name_cannot_carry_a_credential() {
    let key = "sk-Test-0123456789abcdef";
    let p = project_with(&["*.example.com".to_owned()], Redactor::new([key.to_owned()]));
    let e = p.get(&format!("https://{key}.example.com/")).unwrap_err();
    assert_eq!((e.name.as_str(), &e.fields["rule"]), ("Violation", &json!("credential")), "{e:?}");
}

#[test]
fn what_belongs_to_the_connection_cannot_be_set() {
    let server = Server::text("ok");
    let p = project(&[server.rule()]);
    let url = server.url("/");
    for args in [
        json!({"url": url, "headers": {"Host": "other.example"}}),
        json!({"url": url, "headers": {"Content-Length": "3"}}),
        json!({"url": url, "headers": {"Proxy-Authorization": "x"}}),
        json!({"url": url, "headers": {"x": "a\r\nHost: other.example"}}),
        json!({"url": url, "headers": {"x y": "a"}}),
        json!({"url": url, "headers": ["a"]}),
        json!({"url": url, "method": "CONNECT"}),
        json!({"url": url, "method": "get"}),
        json!({"url": url, "body": "GET with a body"}),
        json!({"url": url, "timeout": 5}),
        json!({"url": format!("http://user@{}/", server.rule())}),
        json!({"url": "ftp://example.com/"}),
        json!({}),
    ] {
        let e = p.fetch(args.clone()).unwrap_err();
        assert!(e.name != "Violation" && e.message.starts_with("net.fetch: "), "{args}: {e:?}");
    }
    assert!(server.seen().is_empty());
}

#[test]
fn the_audit_log_has_every_connection_without_what_was_said() {
    let goal = Server::text("answer-body");
    let to = goal.url("/path-word?query-word");
    let first = Server::start(move |_| moved(307, &to));
    let p = project(&[first.rule(), goal.rule()]);
    p.fetch(json!({
        "url": first.url("/start-word?start-query"),
        "method": "POST",
        "headers": {"x-header-word": "value-word"},
        "body": "request-body",
    }))
    .unwrap();
    p.get("https://example.com/refused-word").unwrap_err();

    let lines = p.audit();
    let of = |name: &str| lines.iter().filter(|l| l["function"] == name).collect::<Vec<_>>();
    let net: Vec<_> = of("@net").iter().map(|l| (l["outcome"].clone(), l["args"].clone())).collect();
    let line = |port, status, received| {
        json!({"via": "net.fetch", "method": "POST", "host": "127.0.0.1", "port": port, "status": status,
               "sent_bytes": 12, "received_bytes": received})
    };
    assert_eq!(net, [(json!("ok"), line(first.port, 307, 0)), (json!("ok"), line(goal.port, 200, 11))]);
    let calls = of("net.fetch");
    assert_eq!(calls[0]["args"], json!({"method": "POST", "host": "127.0.0.1", "port": first.port}));
    assert_eq!(calls[1]["args"], json!({"method": "GET", "host": "example.com", "port": 443}));
    assert_eq!((&calls[1]["outcome"], &calls[1]["rule"]), (&json!("violation"), &json!("allow.net")));
    let text = fs::read_to_string(p.dir.path().join(".ader/audit.jsonl")).unwrap();
    for word in ["word", "query", "body\"", "request-body", "answer"] {
        assert!(!text.contains(word), "`{word}` is in the audit log: {text}");
    }
}
