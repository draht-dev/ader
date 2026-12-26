//! A local HTTP server that answers MCP requests the way a test wants. No network.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

#[derive(Debug, Clone)]
pub struct Request {
    pub path: String,
    /// Names in lower case.
    pub headers: BTreeMap<String, String>,
    pub body: Value,
}

impl Request {
    pub fn method(&self) -> &str {
        self.body["method"].as_str().unwrap_or_default()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

pub struct Answer {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    /// Written one after the other, each with a flush and a short pause.
    pub pieces: Vec<Vec<u8>>,
    /// Keeps the connection open and says nothing more, until the client goes away.
    pub hang: bool,
}

impl Answer {
    pub fn status(status: u16) -> Self {
        Self { status, headers: Vec::new(), pieces: Vec::new(), hang: false }
    }

    pub fn body(status: u16, kind: &str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            headers: vec![("content-type", kind.into())],
            pieces: vec![body.into()],
            ..Self::status(status)
        }
    }

    pub fn json(status: u16, body: &Value) -> Self {
        Self::body(status, "application/json", body.to_string())
    }

    /// One event for each message.
    pub fn events(messages: &[Value]) -> Self {
        let event = |m: &Value| format!("event: message\ndata: {m}\n\n").into_bytes();
        let headers = vec![("content-type", "text/event-stream; charset=utf-8".into())];
        Self { headers, pieces: messages.iter().map(event).collect(), ..Self::status(200) }
    }

    pub fn header(mut self, name: &'static str, value: &str) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    pub fn hanging(mut self) -> Self {
        self.hang = true;
        self
    }
}

/// The result of `request`, as a JSON-RPC message.
pub fn result(request: &Request, result: &Value) -> Value {
    json!({"jsonrpc": "2.0", "id": request.body["id"], "result": result})
}

pub fn error(request: &Request, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": request.body["id"], "error": {"code": code, "message": message}})
}

pub struct Server {
    pub url: String,
    seen: Arc<Mutex<Vec<Request>>>,
}

impl Server {
    /// Requests are answered at the same time, each on its own connection.
    pub fn start(answer: impl Fn(&Request) -> Answer + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (log, answer) = (seen.clone(), Arc::new(answer));
        thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let (log, answer) = (log.clone(), answer.clone());
                thread::spawn(move || {
                    let Some(request) = read(&conn) else { return };
                    log.lock().unwrap().push(request.clone());
                    write(conn, answer(&request));
                });
            }
        });
        Self { url, seen }
    }

    /// A server of revision 2026-07-28 with these tools; `call` gives the message that answers a call.
    pub fn modern(tools: Value, call: impl Fn(&Request) -> Value + Send + Sync + 'static) -> Self {
        Self::start(move |request| match request.method() {
            "server/discover" => Answer::json(200, &result(request, &greeting())),
            "tools/list" => {
                Answer::json(200, &result(request, &json!({"resultType": "complete", "tools": tools})))
            }
            _ => Answer::json(200, &call(request)),
        })
    }

    pub fn seen(&self) -> Vec<Request> {
        self.seen.lock().unwrap().clone()
    }

    pub fn methods(&self) -> Vec<String> {
        self.seen().iter().map(|r| r.method().to_owned()).collect()
    }
}

/// The answer of a modern server to `server/discover`.
pub fn greeting() -> Value {
    json!({"resultType": "complete", "supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}},
        "instructions": "Search before you read."})
}

pub fn text(text: &str) -> Value {
    json!({"resultType": "complete", "content": [{"type": "text", "text": text}]})
}

fn read(conn: &TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(conn);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let path = line.split(' ').nth(1)?.to_owned();
    let mut headers = BTreeMap::new();
    loop {
        line.clear();
        reader.read_line(&mut line).ok()?;
        let Some((name, value)) = line.trim_end().split_once(':') else { break };
        headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
    }
    let mut body = vec![0; headers.get("content-length").and_then(|l| l.parse().ok()).unwrap_or(0)];
    reader.read_exact(&mut body).ok()?;
    Some(Request { path, headers, body: serde_json::from_slice(&body).unwrap_or(Value::Null) })
}

fn write(mut conn: TcpStream, answer: Answer) {
    let mut head = format!("HTTP/1.1 {} X\r\nconnection: close\r\n", answer.status);
    for (name, value) in &answer.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    if conn.write_all(head.as_bytes()).is_err() {
        return;
    }
    let several = answer.pieces.len() > 1;
    for piece in answer.pieces {
        if conn.write_all(&piece).and_then(|()| conn.flush()).is_err() {
            return;
        }
        if several {
            thread::sleep(Duration::from_millis(5));
        }
    }
    if answer.hang {
        let _ = conn.read(&mut [0]);
    }
}
