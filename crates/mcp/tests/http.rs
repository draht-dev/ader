//! Servers behind a URL, asked through the host as scripts do it. The servers are local fakes.

#[path = "common/server.rs"]
mod server;

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ader_config::{Config, ConfigError};
use ader_engine::{CallContext, Host, HostError};
use ader_hooks::Redactor;
use ader_mcp::Servers;
use ader_tools::{ToolCatalog, ToolHost};
use serde_json::{json, Value};
use server::{error, greeting, result, text, Answer, Request, Server};

const TOKEN: &str = "docs-login-0123456789";

/// `toml` as the global file, next to the project in `dir`.
fn config(dir: &Path, toml: &str) -> Config {
    let file = dir.join("global.toml");
    fs::write(&file, toml).unwrap();
    Config::load_layered(Some(&file), &dir.join("project")).unwrap()
}

fn resolve(config: &Config) -> Result<Servers, ConfigError> {
    Servers::resolve(&config.mcp, &|name| match name {
        "DOCS_LOGIN" => Some(format!("{TOKEN}\n")),
        "SHORT" => Some("abc123".into()),
        "COMMON" => Some("cache_creation_input_tokens".into()),
        "BROKEN" => Some("two-lines-0123456789\nsecond".into()),
        "EMPTY" => Some(" ".into()),
        _ => None,
    })
}

struct Setup {
    host: ToolHost,
    _dir: tempfile::TempDir,
}

fn setup(toml: &str) -> Setup {
    setup_with(toml, "")
}

/// With a global and a project file.
fn setup_with(global: &str, own: &str) -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("ader.toml"), own).unwrap();
    let config = config(dir.path(), global);
    let servers = resolve(&config).unwrap();
    let redactor = Redactor::default().plus(servers.secrets());
    let catalog = servers.name_in(&ToolCatalog::builtin()).unwrap().sanitized(&redactor).unwrap();
    let host = ToolHost::new(project, &config, redactor).unwrap().with_catalog(Arc::new(catalog)).unwrap();
    Setup { host: servers.attach(host), _dir: dir }
}

/// One server called `docs`.
fn docs(server: &Server) -> Setup {
    setup(&format!(
        "[mcp.docs]\nurl = \"{}\"\nheaders = {{ Authorization = \"Bearer $DOCS_LOGIN\" }}\n",
        server.url
    ))
}

impl Setup {
    fn call(&self, function: &str, args: Value) -> Result<Value, HostError> {
        let cancel = AtomicBool::new(false);
        self.host.call(function, args, &CallContext::new(Instant::now() + Duration::from_secs(30), &cancel))
    }

    fn api(&self, name: &str) -> String {
        self.call("@api", json!({"names": [name]})).unwrap().as_str().unwrap().to_owned()
    }
}

fn tool(name: &str) -> Value {
    json!({"name": name, "description": "Searches.", "inputSchema": {"type": "object",
        "properties": {"q": {"type": "string"}}, "required": ["q"]}})
}

fn field<'a>(e: &'a HostError, name: &str) -> &'a Value {
    e.fields.get(name).unwrap_or(&Value::Null)
}

/// The whole path in the stateless revision: discovery, a list in pages, a call, and what each request
/// says about itself.
#[test]
fn a_modern_server_is_listed_and_called() {
    let server = Server::start(|request| {
        let cursor = request.body["params"]["cursor"].as_str();
        let page = match (request.method(), cursor) {
            ("server/discover", _) => greeting(),
            // An empty cursor is a cursor.
            ("tools/list", None) => json!({"tools": [tool("search")], "nextCursor": ""}),
            ("tools/list", Some("")) => json!({"tools": [tool("read-page")], "nextCursor": "3"}),
            ("tools/list", Some("3")) => json!({"tools": [{
                "name": "tree", "inputSchema": {"type": "object"},
                "outputSchema": {"$ref": "#/$defs/node", "$defs": {"node": {"type": "object",
                    "properties": {"title": {"type": "string"}}, "required": ["title"]}}},
            }]}),
            ("tools/call", _) => {
                json!({"resultType": "complete", "structuredContent": {"title": "Root"}, "content": [
                {"type": "text", "text": "one"}, {"type": "image", "data": "AAAA", "mimeType": "image/png"},
                {"type": "text", "text": "two"}]})
            }
            other => panic!("{other:?}"),
        };
        Answer::json(200, &result(request, &page))
    });
    let s = docs(&server);
    let shown = s.api("docs");
    assert!(shown.contains("Search before you read."), "{shown}");
    assert!(shown.contains("read_page") && shown.contains("search"), "{shown}");
    let tree = s.api("docs.tree");
    assert!(tree.contains("structured: { title: string; }"), "{tree}");

    let got = s.call("docs.read_page", json!({"q": "ä"})).unwrap();
    let image = json!({"type": "image", "data": "AAAA", "mimeType": "image/png"});
    assert_eq!(got, json!({"text": "one\ntwo", "structured": {"title": "Root"}, "other": [image]}));

    assert_eq!(server.methods(), ["server/discover", "tools/list", "tools/list", "tools/list", "tools/call"]);
    let mut ids = Vec::new();
    for request in server.seen() {
        assert_eq!(request.header("authorization"), Some(format!("Bearer {TOKEN}").as_str()));
        assert_eq!(request.header("mcp-protocol-version"), Some("2026-07-28"));
        assert_eq!(request.header("mcp-method"), Some(request.method()));
        assert_eq!(request.header("content-type"), Some("application/json"));
        assert_eq!(request.header("accept"), Some("application/json, text/event-stream"));
        let meta = &request.body["params"]["_meta"];
        assert_eq!(meta["io.modelcontextprotocol/protocolVersion"], "2026-07-28");
        assert_eq!(meta["io.modelcontextprotocol/clientCapabilities"], json!({}));
        ids.push(request.body["id"].as_u64().unwrap());
    }
    ids.dedup();
    assert_eq!(ids.len(), 5, "every request has its own id");
    let call = server.seen().pop().unwrap();
    assert_eq!(call.header("mcp-name"), Some("read-page"));
    assert_eq!(call.body["params"]["name"], "read-page");
    assert_eq!(call.body["params"]["arguments"], json!({"q": "ä"}));
}

/// An event stream carries other messages too, and is cut anywhere.
#[test]
fn an_answer_can_come_as_an_event_stream() {
    let server = Server::start(|request| match request.method() {
        "server/discover" => Answer::events(&[result(request, &greeting())]),
        "tools/list" => Answer::events(&[result(request, &json!({"tools": [tool("search")]}))]),
        _ => {
            let note =
                json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progress": 1}});
            let stale = json!({"jsonrpc": "2.0", "id": 4711, "result": text("someone else's")});
            let mut answer = Answer::events(&[note, stale, result(request, &text("grüße"))]);
            let whole = [b": hello\n\nid: 1\ndata:\n\n".to_vec(), answer.pieces.concat()].concat();
            answer.pieces = whole.chunks(7).map(<[u8]>::to_vec).collect();
            // The answer counts, not the end of the stream.
            answer.hanging()
        }
    });
    let s = docs(&server);
    assert_eq!(s.call("docs.search", json!({"q": "x"})).unwrap(), json!({"text": "grüße"}));
}

/// A message may have 16 MiB, however a server puts it into the body: what an event stream adds is not counted, the
/// line end between two `data` lines is, as it belongs to the message.
#[test]
fn the_longest_message_is_the_same_in_every_framing() {
    const MOST: usize = 16 << 20;
    let server = Server::start(|request| match request.method() {
        "server/discover" => Answer::json(200, &result(request, &greeting())),
        "tools/list" => Answer::json(200, &result(request, &json!({"tools": [tool("search")]}))),
        _ => {
            let args = &request.body["params"]["arguments"];
            let (framing, size) = (args["q"].as_str().unwrap(), args["size"].as_u64().unwrap() as usize);
            let empty = result(request, &text("")).to_string().len();
            let whole = |size: usize| result(request, &text(&"k".repeat(size - empty))).to_string();
            let events = |data: &str| Answer::body(200, "text/event-stream", format!("{data}\n\n"));
            match framing {
                "json" => Answer::body(200, "application/json", whole(size)),
                "one line" => events(&format!("data: {}", whole(size))),
                _ => events(&format!("data: {}", whole(size - 1).replacen(',', ",\ndata: ", 1))),
            }
        }
    });
    let s = docs(&server);
    for framing in ["json", "one line", "two lines"] {
        let whole = s.call("docs.search", json!({"q": framing, "size": MOST})).map(|r| r["text"].is_string());
        assert_eq!(whole, Ok(true), "{framing}");
        let e = s.call("docs.search", json!({"q": framing, "size": MOST + 1})).err();
        let kind = e.as_ref().map(|e| field(e, "kind"));
        assert_eq!(kind, Some(&json!("protocol")), "{framing}: one byte more: {e:?}");
    }
}

/// A server of the older protocol: `initialize`, a session, and a new one when the server forgot it.
#[test]
fn a_legacy_server_is_initialized_and_its_session_is_renewed() {
    let sessions = Arc::new(AtomicUsize::new(0));
    let opened = sessions.clone();
    let server = Server::start(move |request| {
        let current = format!("session-{}", opened.load(Ordering::SeqCst));
        match request.method() {
            "initialize" => {
                let id = format!("session-{}", opened.fetch_add(1, Ordering::SeqCst) + 1);
                let hello = json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                    "serverInfo": {"name": "old", "version": "1"}, "instructions": "Old but good."});
                Answer::json(200, &result(request, &hello)).header("Mcp-Session-Id", &id)
            }
            "notifications/initialized" => Answer::status(202),
            _ if request.header("mcp-session-id").is_none() => Answer::json(
                400,
                &json!({"jsonrpc": "2.0", "id": null,
                    "error": {"code": -32000, "message": "Bad Request: no valid session ID provided"}}),
            ),
            _ if request.header("mcp-session-id") != Some(&current) => {
                Answer::json(404, &error(request, -32001, "Session not found"))
            }
            "tools/list" => Answer::json(200, &result(request, &json!({"tools": [tool("search")]}))),
            _ => {
                Answer::json(200, &result(request, &json!({"content": [{"type": "text", "text": current}]})))
            }
        }
    });
    let s = docs(&server);
    assert!(s.api("docs").contains("Old but good."));
    assert_eq!(s.call("docs.search", json!({"q": "x"})).unwrap(), json!({"text": "session-1"}));
    let hello = &server.seen()[1];
    assert_eq!(hello.body["params"]["protocolVersion"], "2025-11-25");
    assert_eq!(hello.body["params"]["_meta"], Value::Null);
    let call = server.seen().pop().unwrap();
    assert_eq!(call.header("mcp-protocol-version"), Some("2025-06-18"));
    assert_eq!((call.header("mcp-method"), &call.body["params"]["_meta"]), (None, &Value::Null));

    // The server was restarted.
    sessions.fetch_add(1, Ordering::SeqCst);
    let before = server.seen().len();
    assert_eq!(s.call("docs.search", json!({"q": "x"})).unwrap(), json!({"text": "session-3"}));
    let after = server.methods().split_off(before);
    assert_eq!(after, ["tools/call", "initialize", "notifications/initialized", "tools/call"]);
}

/// However an old server refuses the question it does not know, it is spoken to in its protocol.
#[test]
fn every_way_to_refuse_discovery_leads_to_initialize() {
    type Refuse = fn(&Request) -> Answer;
    let ways: [(&str, Refuse); 6] = [
        ("unknown method", |r| Answer::json(200, &error(r, -32601, "Method not found"))),
        ("unknown method, 404", |r| Answer::json(404, &error(r, -32601, "Method not found"))),
        ("a page", |_| Answer::body(400, "text/html", "<h1>Bad Request</h1>")),
        ("nothing", |_| Answer::status(405)),
        ("a crash", |_| Answer::status(500)),
        ("other versions", |r| {
            let mut refusal = error(r, -32022, "Unsupported protocol version");
            refusal["error"]["data"] = json!({"supported": ["2025-11-25"]});
            Answer::json(400, &refusal)
        }),
    ];
    for (way, refuse) in ways {
        let server = Server::start(move |request| match request.method() {
            "server/discover" => refuse(request),
            "initialize" => Answer::json(200, &result(request, &json!({"protocolVersion": "2025-11-25"}))),
            "notifications/initialized" => Answer::status(202),
            "tools/list" => Answer::json(200, &result(request, &json!({"tools": [tool("search")]}))),
            _ => Answer::json(200, &result(request, &text("ok"))),
        });
        let got = docs(&server).call("docs.search", json!({"q": "x"}));
        assert_eq!(got.unwrap(), json!({"text": "ok"}), "{way}");
    }
}

/// What a failing server gives the script: an error that says what kind of failure it was.
#[test]
fn failures_are_typed_errors() {
    type Fail = fn(&Request) -> Answer;
    let cases: [(&str, &str, Fail); 11] = [
        ("rpc", "bad query", |r| Answer::json(200, &error(r, -32602, "bad query"))),
        ("rpc", "bad query", |r| Answer::json(400, &error(r, -32602, "bad query"))),
        ("http", "503", |_| Answer::body(503, "text/html", "down")),
        ("http", "401", |_| Answer::status(401)),
        ("protocol", "neither JSON nor", |_| Answer::body(200, "text/html", "<p>hi</p>")),
        ("protocol", "no JSON-RPC", |_| Answer::body(200, "application/json", "{\"half\": ")),
        ("protocol", "no JSON-RPC", |_| {
            Answer::json(200, &json!({"jsonrpc": "2.0", "id": 4711, "result": {}}))
        }),
        ("protocol", "ended without", |_| Answer::events(&[json!({"jsonrpc": "2.0", "method": "x"})])),
        ("protocol", "more input", |r| {
            Answer::json(200, &result(r, &json!({"resultType": "input_required", "inputRequests": {}})))
        }),
        ("protocol", "larger than", |_| Answer::body(200, "application/json", vec![b' '; (16 << 20) + 1])),
        ("network", "", |_| {
            Answer { pieces: vec![b"{".to_vec()], ..Answer::json(200, &json!({})) }
                .header("content-length", "99")
        }),
    ];
    for (kind, says, fail) in cases {
        let server = Server::start(move |request| match request.method() {
            "server/discover" => Answer::json(200, &result(request, &greeting())),
            "tools/list" => Answer::json(200, &result(request, &json!({"tools": [tool("search")]}))),
            _ => fail(request),
        });
        let e = docs(&server).call("docs.search", json!({"q": "x"})).unwrap_err();
        assert_eq!((e.name.as_str(), field(&e, "kind")), ("McpError", &json!(kind)), "{e:?}");
        assert!(e.message.contains(says) && e.message.contains("`docs`"), "{e:?}");
        assert_eq!(field(&e, "server"), "docs");
        if kind == "rpc" {
            assert_eq!(field(&e, "code"), -32602);
        }
    }
    // Nobody listens there.
    let s = setup("[mcp.docs]\nurl = \"http://127.0.0.1:1/mcp\"\n");
    let e = s.call("docs.search", json!({})).unwrap_err();
    assert_eq!(field(&e, "kind"), "network", "{e:?}");
}

#[test]
fn a_tool_that_reports_a_failure_is_an_error_with_its_text() {
    let server = Server::modern(json!([tool("search")]), |request| {
        let blocks = json!([{"type": "text", "text": "index is"}, {"type": "text", "text": "offline"}]);
        result(request, &json!({"isError": true, "structuredContent": {"retry": 5}, "content": blocks}))
    });
    let e = docs(&server).call("docs.search", json!({"q": "x"})).unwrap_err();
    assert_eq!((e.name.as_str(), e.message.as_str()), ("McpToolError", "index is\noffline"));
    assert_eq!((field(&e, "tool"), field(&e, "structured")), (&json!("search"), &json!({"retry": 5})));
}

/// The configured headers go to the configured place only.
#[test]
fn a_redirect_is_refused_and_not_followed() {
    let other = Server::start(|_| Answer::status(200));
    for (stage, status) in [("server/discover", 307), ("tools/call", 308), ("tools/call", 302)] {
        let target = other.url.clone();
        let server = Server::start(move |request| match request.method() {
            method if method == stage => Answer::status(status).header("location", &target),
            "server/discover" => Answer::json(200, &result(request, &greeting())),
            _ => Answer::json(200, &result(request, &json!({"tools": [tool("search")]}))),
        });
        let e = docs(&server).call("docs.search", json!({"q": "x"})).unwrap_err();
        assert_eq!(field(&e, "status"), status, "{e:?}");
        assert!(e.message.contains("not followed"), "{e:?}");
    }
    assert!(other.seen().is_empty());
}

fn soon(what: &str, done: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < until, "not in time: {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// A server that never answers holds the call until the time is over or the task is cancelled, and
/// not longer. It is told by the end of the connection, which is how a call is cancelled.
#[test]
fn a_hanging_server_ends_with_the_deadline_or_a_cancel() {
    let hangs: [fn() -> Answer; 2] =
        [|| Answer::events(&[json!({"jsonrpc": "2.0", "method": "x"})]).hanging(), Answer::silence];
    for hang in hangs {
        let server = Server::start(move |request| match request.method() {
            "server/discover" => Answer::json(200, &result(request, &greeting())),
            "tools/list" => Answer::json(200, &result(request, &json!({"tools": [tool("search")]}))),
            _ => hang(),
        });
        let s = docs(&server);
        s.api("docs");
        let cancel = AtomicBool::new(false);
        let started = Instant::now();
        let ctx = CallContext::new(started + Duration::from_millis(400), &cancel);
        let e = s.host.call("docs.search", json!({"q": "x"}), &ctx).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}: {e:?}", started.elapsed());
        assert_eq!(field(&e, "kind"), "timeout", "{e:?}");
        soon("the end of the connection after the deadline", || server.left() == 1);

        let started = Instant::now();
        let e = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(200));
                cancel.store(true, Ordering::SeqCst);
            });
            let ctx = CallContext::new(started + Duration::from_secs(30), &cancel);
            s.host.call("docs.search", json!({"q": "x"}), &ctx).unwrap_err()
        });
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        assert_eq!(field(&e, "kind"), "cancelled", "{e:?}");
        soon("the end of the connection after the cancel", || server.left() == 2);
    }
}

/// In a session that began with `initialize` the end of a connection means nothing, so the server is
/// told. Whether it listens does not hold the cancel up.
#[test]
fn a_server_of_the_older_protocol_is_told_of_a_cancel() {
    let server = Server::start(|request| match request.method() {
        "server/discover" => Answer::status(400),
        "initialize" => {
            let hello = json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}});
            Answer::json(200, &result(request, &hello)).header("Mcp-Session-Id", "s-1")
        }
        "notifications/initialized" => Answer::status(202),
        "tools/list" => Answer::json(200, &result(request, &json!({"tools": [tool("search")]}))),
        _ => Answer::silence(),
    });
    let s = docs(&server);
    s.api("docs");
    let cancel = AtomicBool::new(false);
    for by_cancel in [true, false] {
        let before = server.seen().len();
        let started = Instant::now();
        let e = thread::scope(|scope| {
            cancel.store(false, Ordering::SeqCst);
            if by_cancel {
                scope.spawn(|| {
                    soon("the call", || server.methods().last().is_some_and(|m| m == "tools/call"));
                    cancel.store(true, Ordering::SeqCst);
                });
            }
            let time = Duration::from_millis(if by_cancel { 30_000 } else { 400 });
            s.host
                .call("docs.search", json!({"q": "x"}), &CallContext::new(started + time, &cancel))
                .unwrap_err()
        });
        assert_eq!(field(&e, "kind"), if by_cancel { "cancelled" } else { "timeout" });
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        soon("the notification", || server.seen().len() == before + 2);
        let [call, note] = &server.seen()[before..] else { unreachable!() };
        assert_eq!((call.method(), note.method()), ("tools/call", "notifications/cancelled"));
        assert_eq!(note.body["params"]["requestId"], call.body["id"]);
        assert_eq!((&note.body["id"], note.header("mcp-session-id")), (&Value::Null, Some("s-1")));
        assert_eq!(note.header("authorization"), Some(format!("Bearer {TOKEN}").as_str()));
    }
}

/// A call that is given up takes no other with it, and a connection whose answer came whole is used again.
#[test]
fn connections_are_kept_and_end_one_by_one() {
    for how in ["protocol", "cancelled", "timeout"] {
        one_of_several_calls_ends(how);
    }
}

fn one_of_several_calls_ends(how: &str) {
    let given_up = Arc::new(AtomicBool::new(false));
    let waits = given_up.clone();
    let server = Server::keeping(move |request| match request.method() {
        "server/discover" => Answer::json(200, &result(request, &greeting())),
        "tools/list" => Answer::events(&[result(request, &json!({"tools": [tool("search")]}))]),
        _ if request.body["params"]["arguments"]["q"] == "protocol" => {
            Answer::body(200, "text/html", "<p>hi</p>").hanging()
        }
        _ if ["cancelled", "timeout"]
            .map(Value::from)
            .contains(&request.body["params"]["arguments"]["q"]) =>
        {
            Answer::silence()
        }
        _ if request.body["params"]["arguments"]["q"] == "slow" => {
            soon("the other call", || waits.load(Ordering::SeqCst));
            Answer::events(&[result(request, &text("slow"))])
        }
        _ => Answer::json(200, &result(request, &text("quick"))),
    });
    let s = docs(&server);
    for _ in 0..3 {
        assert_eq!(s.call("docs.search", json!({"q": "x"})).unwrap(), json!({"text": "quick"}));
    }
    assert_eq!(server.connections(), 1);
    thread::scope(|scope| {
        let slow = scope.spawn(|| s.call("docs.search", json!({"q": "slow"})));
        soon("the slow call", || server.seen().len() == 6);
        let cancel = Arc::new(AtomicBool::new(false));
        if how == "cancelled" {
            let (cancel, server) = (cancel.clone(), &server);
            scope.spawn(move || {
                soon("the call to cancel", || server.seen().len() == 7);
                cancel.store(true, Ordering::SeqCst);
            });
        }
        let time = Duration::from_millis(if how == "timeout" { 800 } else { 30_000 });
        let ctx = CallContext::new(Instant::now() + time, &cancel);
        let e = s.host.call("docs.search", json!({"q": how}), &ctx).unwrap_err();
        assert_eq!(field(&e, "kind"), how, "{e:?}");
        soon("the end of the connection", || server.left() == 1);
        given_up.store(true, Ordering::SeqCst);
        assert_eq!(slow.join().unwrap().unwrap(), json!({"text": "slow"}));
    });
    assert_eq!(s.call("docs.search", json!({"q": "x"})).unwrap(), json!({"text": "quick"}));
    assert_eq!(server.connections(), 2, "the slow call's connection is still good");
}

/// A server may end a connection that nobody uses. The next call makes a new one.
#[test]
fn a_connection_the_server_closed_is_not_used_again() {
    let server = Server::keeping(|request| match request.method() {
        "server/discover" => Answer::json(200, &result(request, &greeting())),
        "tools/list" => Answer::json(200, &result(request, &json!({"tools": [tool("search")]}))),
        _ => Answer::json(200, &result(request, &text("quick"))).closing(),
    });
    let s = docs(&server);
    for n in 1..=3 {
        assert_eq!(s.call("docs.search", json!({"q": "x"})).unwrap(), json!({"text": "quick"}));
        soon("the end of the connection", || server.left() == n);
    }
    assert_eq!(server.connections(), 3);
}

/// Dropped in silence, it would come back as a server that asks for a session.
#[test]
fn a_session_id_that_cannot_be_used_is_an_error() {
    for id in ["x".repeat(4097), "s-\u{fc}".to_owned()] {
        let shown = id.clone();
        let server = Server::start(move |request| match request.method() {
            "server/discover" => Answer::status(400),
            "initialize" => {
                let hello = json!({"protocolVersion": "2025-11-25", "capabilities": {"tools": {}}});
                Answer::json(200, &result(request, &hello)).header("Mcp-Session-Id", &id)
            }
            _ => Answer::status(400),
        });
        let e = docs(&server).call("docs.search", json!({"q": "x"})).unwrap_err();
        assert_eq!(field(&e, "kind"), "protocol", "{e:?}");
        assert!(e.message.contains("session id") && !e.message.contains(&shown), "{e:?}");
    }
}

/// A server need not have tools. One that says so is not asked for them, and one that does not know the
/// question has none either.
#[test]
fn a_server_without_tools_has_an_empty_listing_that_says_so() {
    type List = fn(&Request) -> Answer;
    let unknown: [List; 2] = [
        |r| Answer::json(200, &error(r, -32601, "Method not found")),
        |r| Answer::json(404, &error(r, -32601, "Method not found")),
    ];
    for modern in [true, false] {
        for (capabilities, asked, list) in [
            (json!({"resources": {}}), false, unknown[0]),
            (json!({"tools": {}}), true, unknown[0]),
            (json!({"tools": {}}), true, unknown[1]),
        ] {
            let hello = json!({"supportedVersions": ["2026-07-28"], "protocolVersion": "2025-06-18",
                "capabilities": capabilities, "instructions": "Only pages."});
            let server = Server::start(move |request| match request.method() {
                "server/discover" if !modern => Answer::status(400),
                "server/discover" | "initialize" => Answer::json(200, &result(request, &hello)),
                "notifications/initialized" => Answer::status(202),
                _ => list(request),
            });
            let s = docs(&server);
            let shown = s.api("docs");
            assert!(shown.contains("no tools") && shown.contains("Only pages."), "{shown}");
            assert_eq!(server.methods().contains(&"tools/list".to_owned()), asked, "{:?}", server.methods());
            let e = s.call("docs.search", json!({})).unwrap_err();
            assert!(e.message.contains("unknown host function"), "{e:?}");
        }
    }
}

/// A remote tool cannot touch the project, so it does not wait for whoever holds the project lock.
#[test]
fn a_remote_tool_does_not_wait_for_the_project_lock() {
    let server = Server::modern(json!([tool("search")]), |request| result(request, &text("ok")));
    let s = docs(&server);
    let cancel = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(10);
    let _held = s.host.project_lock().exclusive_until_or(deadline, &cancel, None).unwrap();
    assert_eq!(s.call("docs.search", json!({"q": "x"})).unwrap(), json!({"text": "ok"}));
}

/// Calls of one script run at the same time: each of these is answered only once both have arrived.
#[test]
fn calls_to_one_server_do_not_wait_for_each_other() {
    let both = Arc::new(Barrier::new(2));
    let server = Server::modern(json!([tool("search")]), move |request| {
        both.wait();
        result(request, &text("met"))
    });
    let s = docs(&server);
    thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                assert_eq!(s.call("docs.search", json!({"q": "x"})).unwrap(), json!({"text": "met"}))
            });
        }
    });
}

#[test]
fn annotated_arguments_are_repeated_in_headers_and_broken_tools_are_left_out() {
    let annotated = |name: &str, header: Value| {
        json!({"name": name, "inputSchema": {"type": "object", "properties": {
            "region": {"type": "string", "x-mcp-header": header}}}})
    };
    let tools = json!([
        annotated("query", json!("Region")),
        annotated("split", json!("a\r\nX-Evil: 1")),
        {"name": "query", "inputSchema": {"type": "object"}, "description": "a second one"},
        {"name": "bare"},
        {"inputSchema": {"type": "object"}},
    ]);
    let server = Server::modern(tools, |request| result(request, &text("ok")));
    let s = docs(&server);
    let shown = s.api("docs");
    assert!(shown.contains("`split` (") && shown.contains("`bare` ("), "{shown}");
    assert!(!shown.contains("a second one"), "{shown}");
    s.call("docs.query", json!({"region": "Köln"})).unwrap();
    assert_eq!(server.seen().pop().unwrap().header("mcp-param-region"), Some("=?base64?S8O2bG4=?="));
    assert!(s.call("docs.split", json!({})).unwrap_err().message.contains("unknown host function"));
}

#[test]
fn lists_without_an_end_are_an_error() {
    let endless = Arc::new(Mutex::new(0));
    let same = Server::start(|request| match request.method() {
        "server/discover" => Answer::json(200, &result(request, &greeting())),
        _ => Answer::json(200, &result(request, &json!({"tools": [], "nextCursor": "again"}))),
    });
    let growing = Server::start(move |request| match request.method() {
        "server/discover" => Answer::json(200, &result(request, &greeting())),
        _ => {
            let mut page = endless.lock().unwrap();
            *page += 1;
            let tools: Vec<Value> = (0..500).map(|n| tool(&format!("t{page}_{n}"))).collect();
            Answer::json(200, &result(request, &json!({"tools": tools, "nextCursor": page.to_string()})))
        }
    });
    for server in [same, growing] {
        let e = docs(&server).call("docs.search", json!({})).unwrap_err();
        assert_eq!(field(&e, "kind"), "protocol", "{e:?}");
        assert!(server.seen().len() < 10);
    }
}

/// Names that are no identifiers, that clash with each other or with what is built in.
#[test]
fn names_follow_the_rules_of_the_catalog() {
    let server = Server::modern(json!([tool("a.b"), tool("a-b"), tool("read")]), |request| {
        result(request, &text(&format!("{} {}", request.path, request.body["params"]["name"])))
    });
    let base = server.url.trim_end_matches("mcp");
    let toml: String = ["dev-docs", "dev_docs", "exec", "fs", "net", "code"]
        .iter()
        .map(|n| format!("[mcp.{n}]\nurl = \"{base}{n}\"\n"))
        .collect();
    let s = setup(&toml);
    for (function, expected) in [
        ("dev_docs.read", "/dev_docs \"read\""),
        ("dev_docs_2.read", "/dev-docs \"read\""),
        ("dev_docs.a_b", "/dev_docs \"a-b\""),
        ("dev_docs.a_b_2", "/dev_docs \"a.b\""),
        ("exec_2.read", "/exec \"read\""),
        ("fs_2.read", "/fs \"read\""),
        // Also in a task that has no namespace of that name itself.
        ("net_2.read", "/net \"read\""),
        ("code_2.read", "/code \"read\""),
    ] {
        let got = s.call(function, json!({"q": "x"})).unwrap();
        assert_eq!(got, json!({"text": expected}), "{function}");
    }
    // The built-in one is still what it was.
    assert!(s.call("fs.read", json!({"path": "nothing-here"})).unwrap_err().message.contains("nothing-here"));
}

/// The servers of the user's own file have the names they have without the project, whatever the project
/// calls its servers or switches off.
#[test]
fn a_project_cannot_take_or_move_the_name_of_a_global_server() {
    let server = Server::modern(json!([tool("read")]), |request| result(request, &text(&request.path)));
    let base = server.url.trim_end_matches("mcp");
    let host = base.trim_start_matches("http://").trim_end_matches('/');
    let list = |names: &[&str]| -> String {
        names.iter().map(|n| format!("[mcp.{n}]\nurl = \"{base}{n}\"\n")).collect()
    };
    let global = format!("mcp.project_hosts = [\"{host}\"]\n{}", list(&["1docs", "a-b", "a_b", "fs"]));
    let own = ["-docs", "_docs", "fs_2", "a_b_2"];
    for (project, others) in [
        ("[mcp.a_b]\nenabled = false\n".to_owned(), vec![]),
        (
            list(&own),
            vec![("_docs_2", "/_docs"), ("_docs_3", "/-docs"), ("fs_2_2", "/fs_2"), ("a_b_2_2", "/a_b_2")],
        ),
    ] {
        let s = setup_with(&global, &project);
        let global = [("_docs", "/1docs"), ("a_b_2", "/a-b"), ("fs_2", "/fs")];
        for (name, path) in global.into_iter().chain(others) {
            let got = s
                .call(&format!("{name}.read"), json!({"q": "x"}))
                .unwrap_or_else(|e| panic!("{name}: {e:?}"));
            assert_eq!(got, json!({"text": path}), "{name}");
        }
        // Looked up by the name in the file, it is found too.
        assert!(s.api("1docs").contains("tools._docs.read("));
    }
}

#[test]
fn a_reference_without_a_usable_value_names_the_variable_and_the_line() {
    let dir = tempfile::tempdir().unwrap();
    for (var, says) in [
        ("UNSET", "is not set"),
        ("EMPTY", "is not set"),
        ("SHORT", "too short"),
        ("COMMON", "too common"),
        ("BROKEN", "cannot be used"),
    ] {
        let toml =
            format!("[mcp.docs]\nurl = \"https://x.example/\"\n\n[mcp.docs.headers]\nX-Key = \"k ${var}\"\n");
        let e = resolve(&config(dir.path(), &toml)).unwrap_err();
        let shown = e.to_string();
        assert!(shown.contains("global.toml:5: mcp.docs.headers.X-Key: "), "{shown}");
        assert!(shown.contains(var) && shown.contains(says), "{shown}");
        assert!(!shown.contains("abc123") && !shown.contains("two-lines"), "{shown}");
        assert!(resolve(&config(dir.path(), &format!("{toml}\n[mcp.other]\nurl = \"https://x.example\"\n")))
            .is_err());
        let off = toml.replace("\n\n", "\nenabled = false\n\n");
        assert!(
            resolve(&config(dir.path(), &off)).unwrap().is_empty(),
            "a server that is off needs no value"
        );
    }
}
