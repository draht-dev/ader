//! A server behind a URL (Streamable HTTP): every message is a POST, answered with JSON or with an
//! event stream.
//!
//! A request runs on a thread of its own, like those to a model provider, so that a cancel is seen
//! while it blocks. That thread ends with the time given for the request at the latest. Redirects are
//! never followed: they would carry the configured headers to a place nobody chose.

use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use ader_llm::{http_agent, SseParser};
use serde_json::{Map, Value};

use crate::rpc::{
    discovered, initialize_params, initialized, message, parse, Era, Fail, Greeting, Incoming, Limit, Reply,
    MAX_MESSAGE_BYTES, MODERN,
};

const CANCEL_POLL: Duration = Duration::from_millis(25);
/// What is read of an error's body, to find a JSON-RPC error in it.
const ERROR_BODY_BYTES: usize = 64 * 1024;
const MAX_SESSION_ID_BYTES: usize = 4096;

type Headers = Vec<(String, String)>;

pub(crate) struct Http {
    url: String,
    /// The configured headers.
    headers: Headers,
    agent: ureq::Agent,
    session: Mutex<Option<Arc<Session>>>,
    last_id: AtomicU64,
}

/// What was settled with the server.
pub(crate) struct Session {
    era: Era,
    pub greeting: Greeting,
    /// Given by servers of the older protocol that keep state.
    id: Option<String>,
}

impl Http {
    pub fn new(url: String, headers: Headers) -> Self {
        Self { url, headers, agent: http_agent(), session: Mutex::new(None), last_id: AtomicU64::new(0) }
    }

    /// The session, opened if there is none. Calls that need it at the same time wait for each other
    /// here; they belong to one script and share its deadline.
    pub fn session(&self, limit: Limit) -> Result<Arc<Session>, Fail> {
        self.session_after(None, limit)
    }

    /// The session, or a new one if it is still `ended`.
    fn session_after(&self, ended: Option<&Arc<Session>>, limit: Limit) -> Result<Arc<Session>, Fail> {
        let mut held = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(session) = held.as_ref().filter(|s| !ended.is_some_and(|e| Arc::ptr_eq(e, s))) {
            return Ok(session.clone());
        }
        *held = None;
        let session = Arc::new(match ended {
            // Only servers of the older protocol have sessions that end.
            Some(_) => self.initialize(limit)?,
            None => self.open(limit)?,
        });
        *held = Some(session.clone());
        Ok(session)
    }

    fn open(&self, limit: Limit) -> Result<Session, Fail> {
        let probe = Session { era: Era::Modern, greeting: Greeting::default(), id: None };
        let reply = match self.exchange(&probe, "server/discover", Map::new(), Vec::new(), limit) {
            Ok((reply, _)) => reply,
            // Neither a refused credential nor a redirect says anything about the protocol.
            Err(e @ Fail::Http { status: 300..=399 | 401 | 403, .. }) => return Err(e),
            Err(Fail::Http { rpc: Some(error), .. }) => Reply::Error(error),
            // Servers of the older protocol refuse a first request that is not `initialize` in many ways.
            Err(Fail::Http { rpc: None, .. }) => Reply::Result(Value::Null),
            Err(e) => return Err(e),
        };
        if let Some(greeting) = discovered(reply)? {
            return Ok(Session { greeting, ..probe });
        }
        self.initialize(limit)
    }

    fn initialize(&self, limit: Limit) -> Result<Session, Fail> {
        let opening = Session { era: Era::Opening, greeting: Greeting::default(), id: None };
        let (reply, id) = self.exchange(&opening, "initialize", initialize_params(), Vec::new(), limit)?;
        let (era, greeting) = initialized(reply)?;
        let session = Session { era, greeting, id };
        let done = message(&session.era, None, "notifications/initialized", Map::new())?;
        let answer = self.post(&session, "notifications/initialized", done, Vec::new(), limit)?;
        // Its body says nothing.
        drop(answer);
        Ok(session)
    }

    /// `extra` are the headers that repeat parts of the request.
    pub fn request(
        &self,
        method: &str,
        params: Map<String, Value>,
        extra: &Headers,
        limit: Limit,
    ) -> Result<Reply, Fail> {
        let session = self.session(limit)?;
        let ask = |session: &Session| {
            self.exchange(session, method, params.clone(), extra.clone(), limit).map(|(reply, _)| reply)
        };
        match ask(&session) {
            // The server forgot the session, so it did not act on the request.
            Err(Fail::Http { status: 404, .. }) if session.id.is_some() => {
                ask(&*self.session_after(Some(&session), limit)?)
            }
            other => other,
        }
    }

    /// One request and its answer, with the session id that came along.
    fn exchange(
        &self,
        session: &Session,
        method: &str,
        params: Map<String, Value>,
        extra: Headers,
        limit: Limit,
    ) -> Result<(Reply, Option<String>), Fail> {
        let id = self.last_id.fetch_add(1, Ordering::Relaxed) + 1;
        let body = message(&session.era, Some(id), method, params)?;
        let mut answer = self.post(session, method, body, extra, limit)?;
        let session_id = answer.head.session.take();
        Ok((answer.reply(id, limit)?, session_id))
    }

    /// Sends one message. An error status is an error, with the JSON-RPC error its body may hold.
    fn post(
        &self,
        session: &Session,
        method: &str,
        body: Vec<u8>,
        extra: Headers,
        limit: Limit,
    ) -> Result<Answer, Fail> {
        limit.check()?;
        let mut headers = self.headers.clone();
        headers.push(("Content-Type".into(), "application/json".into()));
        headers.push(("Accept".into(), "application/json, text/event-stream".into()));
        match &session.era {
            Era::Modern => {
                headers.push(("MCP-Protocol-Version".into(), MODERN.into()));
                headers.push(("Mcp-Method".into(), method.to_owned()));
                headers.extend(extra);
            }
            Era::Legacy(version) => headers.push(("MCP-Protocol-Version".into(), version.clone())),
            Era::Opening => {}
        }
        if let Some(id) = &session.id {
            headers.push(("Mcp-Session-Id".into(), id.clone()));
        }
        let until = limit.until.min(limit.ctx.deadline);
        let answer = send(self.agent.clone(), self.url.clone(), headers, body, until, limit)?;
        let status = answer.head.status;
        if (200..300).contains(&status) {
            return Ok(answer);
        }
        // The status alone is an error too, so a body that cannot be read is no other one.
        let body = match answer.body(ERROR_BODY_BYTES, limit) {
            Err(e @ (Fail::Cancelled | Fail::Deadline)) => return Err(e),
            body => body.unwrap_or_default(),
        };
        let rpc = parse(&body).into_iter().flatten().find_map(|m| match m {
            Incoming::Reply(_, Reply::Error(error)) => Some(error),
            _ => None,
        });
        Err(Fail::Http { status, rpc })
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Json,
    Events,
    Other,
}

struct Head {
    status: u16,
    kind: Kind,
    session: Option<String>,
}

enum Item {
    Head(Head),
    /// Empty at the end of the body.
    Bytes(Vec<u8>),
    Failed(Fail),
}

struct Answer {
    head: Head,
    rest: Receiver<Item>,
}

impl Answer {
    /// The answer to request `id`. Whatever else comes with it is passed over.
    fn reply(&self, id: u64, limit: Limit) -> Result<Reply, Fail> {
        let find = |text: &[u8]| {
            parse(text).into_iter().flatten().find_map(|m| match m {
                Incoming::Reply(None, reply) => Some(reply),
                Incoming::Reply(Some(got), reply) if got == id => Some(reply),
                _ => None,
            })
        };
        match self.head.kind {
            Kind::Json => find(&self.body(MAX_MESSAGE_BYTES, limit)?)
                .ok_or_else(|| Fail::protocol("its answer is no JSON-RPC response to the request")),
            Kind::Events => {
                let mut events = SseParser::default();
                loop {
                    while let Some(data) = events.next_event().map_err(Fail::Protocol)? {
                        if let Some(reply) = find(data.as_bytes()) {
                            return Ok(reply);
                        }
                    }
                    let bytes = next(&self.rest, limit)?;
                    if bytes.is_empty() {
                        return Err(Fail::protocol("its event stream ended without the answer"));
                    }
                    events.push(&bytes);
                }
            }
            Kind::Other => Err(Fail::protocol("its answer is neither JSON nor an event stream")),
        }
    }

    /// The whole body; more than `most` bytes are an error.
    fn body(&self, most: usize, limit: Limit) -> Result<Vec<u8>, Fail> {
        let mut body = Vec::new();
        loop {
            let bytes = next(&self.rest, limit)?;
            if bytes.is_empty() {
                return Ok(body);
            }
            body.extend(bytes);
            if body.len() > most {
                return Err(Fail::protocol(format!("its answer is larger than {most} bytes")));
            }
        }
    }
}

/// The next piece of a body.
fn next(rest: &Receiver<Item>, limit: Limit) -> Result<Vec<u8>, Fail> {
    match receive(rest, limit)? {
        Item::Bytes(bytes) => Ok(bytes),
        Item::Failed(e) => Err(e),
        Item::Head(_) => Err(Fail::protocol("it sent a second response")),
    }
}

fn receive(rest: &Receiver<Item>, limit: Limit) -> Result<Item, Fail> {
    loop {
        limit.check()?;
        match rest.recv_timeout(CANCEL_POLL) {
            Ok(item) => return Ok(item),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(Fail::Network("the request thread stopped".into()));
            }
        }
    }
}

fn send(
    agent: ureq::Agent,
    url: String,
    headers: Headers,
    body: Vec<u8>,
    until: Instant,
    limit: Limit,
) -> Result<Answer, Fail> {
    // A small bound: who reads slowly slows the server down and fills no memory.
    let (tx, rest) = mpsc::sync_channel(4);
    thread::Builder::new()
        .name("ader-mcp-request".into())
        .spawn(move || transfer(&agent, &url, &headers, &body, until, &tx))
        .map_err(|e| Fail::Network(format!("cannot start the request: {e}")))?;
    match receive(&rest, limit)? {
        Item::Head(head) => Ok(Answer { head, rest }),
        Item::Failed(e) => Err(e),
        Item::Bytes(_) => Err(Fail::protocol("a body came before the response")),
    }
}

/// Runs the request and hands on what comes until nobody takes it any more.
fn transfer(
    agent: &ureq::Agent,
    url: &str,
    headers: &Headers,
    body: &[u8],
    until: Instant,
    tx: &mpsc::SyncSender<Item>,
) {
    let left = until.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
    let mut request = agent.post(url);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let request = request
        .config()
        .timeout_global(Some(left))
        // A tool may work for minutes before it says anything.
        .timeout_per_read(Some(left))
        .timeout_send_body(Some(left))
        .build();
    let response = match request.send(body) {
        Ok(response) => response,
        Err(ureq::Error::Timeout(_)) => {
            let _ = tx.send(Item::Failed(Fail::Deadline));
            return;
        }
        Err(e) => {
            let _ = tx.send(Item::Failed(Fail::Network(e.to_string())));
            return;
        }
    };
    let text = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok());
    let kind = match text("content-type").and_then(|t| t.split(';').next()).map(str::trim) {
        Some(t) if t.eq_ignore_ascii_case("application/json") => Kind::Json,
        Some(t) if t.eq_ignore_ascii_case("text/event-stream") => Kind::Events,
        _ => Kind::Other,
    };
    let session = text("mcp-session-id")
        .filter(|id| !id.is_empty() && id.len() <= MAX_SESSION_ID_BYTES)
        .map(str::to_owned);
    let head = Head { status: response.status().as_u16(), kind, session };
    if tx.send(Item::Head(head)).is_err() {
        return;
    }
    let mut reader = response.into_body().into_reader();
    let mut chunk = [0u8; 8192];
    loop {
        let item = match reader.read(&mut chunk) {
            Ok(n) => Item::Bytes(chunk[..n].to_vec()),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => Item::Failed(match ureq::Error::from(e) {
                ureq::Error::Timeout(_) => Fail::Deadline,
                e => Fail::Network(format!("the answer broke off: {e}")),
            }),
        };
        let more = matches!(&item, Item::Bytes(bytes) if !bytes.is_empty());
        if tx.send(item).is_err() || !more {
            return;
        }
    }
}
