//! The HTTP proxy that is the whole network of an `exec` call with a non-empty `allow.net`.
//!
//! It accepts on a socket that lives in the network namespace of the call's program (see
//! `ader_sandbox::Handoff`), so only that program and its children can connect. A client names the
//! host it wants, in `CONNECT host:port` or in a plain `http://` request; the proxy checks it against
//! `allow.net`, resolves it and makes the connection. One client connection reaches one host once:
//! what follows a finished request is not read, so nothing can follow it to another host.

use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ader_config::NetHost;
use ader_engine::HostError;
use ader_hooks::{ByteMasker, Violation, ViolationKind};
use ader_sandbox::Handoff;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::io::Errno;

use crate::net::{authority, credential_refusal, split_authority, Net, NetError, Record, Target};

const MAX_HEAD: usize = 64 * 1024;
const MAX_HEADERS: usize = 128;
const MAX_METHOD: usize = 32;
/// Connections served at a time; the next ones wait.
const MAX_CONNECTIONS: usize = 128;
const READ_SIZE: usize = 16 * 1024;
/// How long an answered client may take to close, so that it reads the answer before the socket goes.
const LINGER: Duration = Duration::from_secs(1);
const RETRY: Duration = Duration::from_millis(20);
/// Refused hosts named in the result of `exec`.
const MAX_REFUSED: usize = 20;

/// The network of one `exec` call: takes the listener from the sandbox, runs the proxy on it and
/// writes every connection to the audit log. All of it ends when this is dropped.
pub struct ExecNet<'a> {
    net: &'a Net,
    record: &'a dyn Fn(Record),
    handoff: Option<Handoff>,
    proxy: Option<Proxy>,
    refused: BTreeSet<String>,
}

impl<'a> ExecNet<'a> {
    pub fn new(handoff: Handoff, net: &'a Net, record: &'a dyn Fn(Record)) -> Self {
        Self { net, record, handoff: Some(handoff), proxy: None, refused: BTreeSet::new() }
    }

    /// Readable when the sandbox has something for [`ExecNet::step`].
    pub fn waits_for(&self) -> Option<BorrowedFd<'_>> {
        self.handoff.as_ref().map(AsFd::as_fd)
    }

    /// Starts the proxy once the sandbox is there, and logs the connections that ended.
    pub fn step(&mut self) -> io::Result<()> {
        if let Some(handoff) = self.handoff.take() {
            if ready(&[(handoff.as_fd(), PollFlags::IN)], Some(Duration::ZERO))? {
                self.proxy = Some(Proxy::start(handoff.receive()?, self.net.clone())?);
            } else {
                self.handoff = Some(handoff);
            }
        }
        self.log();
        Ok(())
    }

    fn log(&mut self) {
        let Some(proxy) = &self.proxy else { return };
        for record in proxy.records.try_iter() {
            // A policy, not a limit that is reached for the moment.
            let refused = |e: &HostError| e.fields.get("kind").is_some_and(|kind| kind == "policy");
            if record.error.as_ref().is_some_and(refused) && self.refused.len() < MAX_REFUSED {
                self.refused.insert(format!("{}:{}", record.host, record.port));
            }
            (self.record)(record);
        }
    }

    /// Call this before the program is killed: a tunnel that is still open then was cut off. When a program
    /// ends by itself, it had what it wanted.
    pub fn cut(&self) {
        if let Some(proxy) = &self.proxy {
            proxy.shared.gate.cut.store(true, Ordering::SeqCst);
        }
    }

    /// Ends the proxy. The hosts that were refused.
    pub fn finish(mut self) -> Vec<String> {
        self.end();
        std::mem::take(&mut self.refused).into_iter().collect()
    }

    fn end(&mut self) {
        self.handoff = None;
        if let Some(proxy) = &mut self.proxy {
            proxy.stop();
        }
        self.log();
        self.proxy = None;
    }
}

impl Drop for ExecNet<'_> {
    /// Without [`ExecNet::finish`] the call failed.
    fn drop(&mut self) {
        self.cut();
        self.end();
    }
}

/// Lets every thread of the proxy wait for its sockets and for the end of the proxy at once.
struct Gate {
    /// Hangs up when the proxy stops.
    end: UnixStream,
    stopped: AtomicBool,
    /// The program was killed; see [`ExecNet::cut`].
    cut: AtomicBool,
}

impl Gate {
    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    /// Waits until a descriptor is ready or the time is over (`false`). An error once the proxy stops.
    fn wait(&self, fds: &[(BorrowedFd<'_>, PollFlags)], timeout: Option<Duration>) -> io::Result<bool> {
        let mut all = vec![(self.end.as_fd(), PollFlags::IN)];
        all.extend_from_slice(fds);
        let found = ready(&all, timeout)?;
        if self.is_stopped() {
            return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "the call is over"));
        }
        Ok(found)
    }
}

/// `poll`; an interrupted one counts as ready, as every caller looks for itself.
fn ready(fds: &[(BorrowedFd<'_>, PollFlags)], timeout: Option<Duration>) -> io::Result<bool> {
    let mut fds: Vec<PollFd<'_>> =
        fds.iter().map(|(fd, flags)| PollFd::from_borrowed_fd(*fd, *flags)).collect();
    let timeout = timeout.map(|t| Timespec {
        tv_sec: i64::try_from(t.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: i64::from(t.subsec_nanos()),
    });
    match poll(&mut fds, timeout.as_ref()) {
        Ok(n) => Ok(n > 0),
        Err(Errno::INTR) => Ok(true),
        Err(e) => Err(e.into()),
    }
}

struct Shared {
    gate: Gate,
    net: Net,
}

struct Proxy {
    shared: Arc<Shared>,
    /// Closed to end the proxy.
    end: Option<UnixStream>,
    acceptor: Option<JoinHandle<()>>,
    records: Receiver<Record>,
}

impl Proxy {
    fn start(listener: TcpListener, net: Net) -> io::Result<Self> {
        let (end, observed) = UnixStream::pair()?;
        listener.set_nonblocking(true)?;
        let gate = Gate { end: observed, stopped: AtomicBool::new(false), cut: AtomicBool::new(false) };
        let shared = Arc::new(Shared { gate, net });
        let (tx, records) = mpsc::channel();
        let acceptor = thread::Builder::new().name("ader-proxy".into()).spawn({
            let shared = Arc::clone(&shared);
            move || accept(&listener, &shared, &tx)
        })?;
        Ok(Self { shared, end: Some(end), acceptor: Some(acceptor), records })
    }

    /// Closes every connection and waits for the threads, which leave whatever they wait for at once.
    fn stop(&mut self) {
        self.shared.gate.stopped.store(true, Ordering::SeqCst);
        self.end = None;
        if let Some(acceptor) = self.acceptor.take() {
            let _ = acceptor.join();
        }
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept(listener: &TcpListener, shared: &Arc<Shared>, records: &Sender<Record>) {
    let mut running: Vec<JoinHandle<()>> = Vec::new();
    loop {
        running.retain(|thread| !thread.is_finished());
        let full = running.len() >= MAX_CONNECTIONS;
        let waited = if full {
            shared.gate.wait(&[], Some(RETRY))
        } else {
            shared.gate.wait(&[(listener.as_fd(), PollFlags::IN)], None)
        };
        match waited {
            Err(_) => break,
            Ok(_) if full => continue,
            Ok(_) => {}
        }
        let client = match listener.accept() {
            Ok((client, _)) => client,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            // The client is gone, or ader is out of descriptors for the moment.
            Err(_) => {
                let _ = shared.gate.wait(&[], Some(RETRY));
                continue;
            }
        };
        let (shared, records) = (Arc::clone(shared), records.clone());
        // Without a thread the client is dropped and sees its connection close.
        if let Ok(thread) = thread::Builder::new().name("ader-proxy".into()).spawn(move || {
            if let Some(record) = serve(&client, &shared) {
                let _ = records.send(record);
            }
        }) {
            running.push(thread);
        }
    }
    for thread in running {
        let _ = thread.join();
    }
}

/// A request that cannot be served, as the client gets to see it.
struct Reject(u16, &'static str, String);

fn bad(why: impl Into<String>) -> Reject {
    Reject(400, "Bad Request", why.into())
}

/// Serves one client. `None` when it never named a host.
fn serve(client: &TcpStream, shared: &Shared) -> Option<Record> {
    let Shared { gate, net } = shared;
    client.set_nonblocking(true).ok()?;
    let _ = client.set_nodelay(true);
    let (head, rest) = match read_head(client, gate).ok()? {
        Ok(Some(read)) => read,
        Ok(None) => return None,
        Err(reject) => {
            answer(client, gate, &reject);
            return None;
        }
    };
    let request = match Asked::parse(&head) {
        Ok(request) => request,
        Err(reject) => {
            answer(client, gate, &reject);
            return None;
        }
    };
    let (host, port) = (&request.host, request.port);
    let mut record = Record::new("exec", &request.method, host, port);
    let outcome = net
        .check_host(host, port)
        // Before the name is resolved: it could hold the credential itself.
        .and_then(|()| match net.has_credential(&String::from_utf8_lossy(&head)) {
            true => Err(credential_refusal(host, port)),
            false => Ok(()),
        })
        .map_err(NetError::Refused)
        .and_then(|()| net.connect(host, port, &|| gate.is_stopped()));
    let server = match outcome {
        Ok(server) => server,
        Err(e) => {
            let (reject, error) = match e {
                NetError::Refused(violation) => refused(violation),
                NetError::Failed(why) => (Reject(502, "Bad Gateway", why.clone()), HostError::new(why)),
                NetError::Stopped => {
                    record.error = Some(HostError::new("the call ended first"));
                    return Some(record);
                }
            };
            record.status = Some(reject.0);
            record.error = Some(error);
            answer(client, gate, &reject);
            return Some(record);
        }
    };
    let _ = server.set_nodelay(true);
    if let Err(e) = server.set_nonblocking(true) {
        record.error = Some(HostError::new(format!("cannot use the connection: {e}")));
        return Some(record);
    }
    match request.forward {
        None => tunnel(client, &server, &rest, gate, &mut record),
        Some(forward) => exchange(client, &server, forward, &rest, shared, (host, port), &mut record),
    }
    Some(record)
}

fn refused(violation: Violation) -> (Reject, HostError) {
    let text = format!("{}. {}", violation.message, violation.hint);
    let reject = match violation.kind {
        ViolationKind::Budget => Reject(503, "Service Unavailable", text),
        _ => Reject(403, "Forbidden", text),
    };
    (reject, violation.into())
}

/// An exchange that ended before it was complete.
fn cut_off(record: &Record) -> HostError {
    HostError::new(format!(
        "the connection to `{}:{}` ended before it was complete",
        record.host, record.port
    ))
}

/// Reads up to the end of the request head; what came after it is the second part. `None`: the
/// client closed without asking for anything.
#[allow(clippy::type_complexity)]
fn read_head(client: &TcpStream, gate: &Gate) -> io::Result<Result<Option<(Vec<u8>, Vec<u8>)>, Reject>> {
    let mut held = Vec::new();
    let mut buf = [0u8; READ_SIZE];
    loop {
        let n = read(client, gate, &mut buf, None)?.unwrap_or(0);
        if n == 0 {
            return Ok(if held.is_empty() { Ok(None) } else { Err(bad("the request head is incomplete")) });
        }
        // The end can start in what was held before.
        let from = held.len().saturating_sub(3);
        held.extend_from_slice(&buf[..n]);
        if let Some(at) = held[from..].windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = held.split_off(from + at + 4);
            return Ok(Ok(Some((held, rest))));
        }
        if held.len() > MAX_HEAD {
            return Ok(Err(Reject(
                431,
                "Request Header Fields Too Large",
                "the request head is too large".into(),
            )));
        }
    }
}

/// `Ok(None)` when nothing came in `timeout`.
fn read(
    from: &TcpStream,
    gate: &Gate,
    buf: &mut [u8],
    timeout: Option<Duration>,
) -> io::Result<Option<usize>> {
    let mut from = from;
    loop {
        match from.read(buf) {
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
            other => return other.map(Some),
        }
        if !gate.wait(&[(from.as_fd(), PollFlags::IN)], timeout)? {
            return Ok(None);
        }
    }
}

fn write_all(to: &TcpStream, gate: &Gate, mut bytes: &[u8]) -> io::Result<()> {
    let mut to = to;
    while !bytes.is_empty() {
        match to.write(bytes) {
            Ok(n) => bytes = &bytes[n..],
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {
                gate.wait(&[(to.as_fd(), PollFlags::OUT)], None)?;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn answer(client: &TcpStream, gate: &Gate, reject: &Reject) {
    let Reject(status, reason, why) = reject;
    let text = format!("ader: {why}\n");
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n",
        text.len()
    );
    if write_all(client, gate, format!("{head}{text}").as_bytes()).is_ok() {
        let_go(client, gate);
    }
}

/// Closes a client that got its answer. Closing a socket with unread bytes in it resets the connection,
/// and the client could lose the end of the answer: read what it still sends, for a moment.
fn let_go(client: &TcpStream, gate: &Gate) {
    let _ = client.shutdown(Shutdown::Write);
    let until = Instant::now() + LINGER;
    let mut buf = [0u8; READ_SIZE];
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() || !matches!(read(client, gate, &mut buf, Some(left)), Ok(Some(1..))) {
            return;
        }
    }
}

/// What a client asked for.
struct Asked {
    method: String,
    host: NetHost,
    port: u16,
    /// A plain HTTP request to pass on; `None` for `CONNECT`.
    forward: Option<Forward>,
}

struct Forward {
    head: Vec<u8>,
    body: Framing,
    /// The answer to `HEAD` has no body whatever its headers say.
    no_answer_body: bool,
}

/// Headers between a client and its proxy, which are not passed on.
fn is_hop_header(name: &str) -> bool {
    const HOP: [&str; 6] = ["connection", "keep-alive", "te", "upgrade", "host", "http2-settings"];
    HOP.iter().any(|h| name.eq_ignore_ascii_case(h))
        || name.get(..6).is_some_and(|start| start.eq_ignore_ascii_case("proxy-"))
}

/// The header names a `Connection` header adds to those.
fn connection_names(headers: &[httparse::Header<'_>]) -> BTreeSet<String> {
    headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("connection"))
        .flat_map(|h| {
            String::from_utf8_lossy(h.value)
                .to_ascii_lowercase()
                .split(',')
                .map(str::trim)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        // Without these the message could not be told from the next one.
        .filter(|name| name != "content-length" && name != "transfer-encoding")
        .collect()
}

fn copy_headers(out: &mut Vec<u8>, headers: &[httparse::Header<'_>]) {
    let named = connection_names(headers);
    for h in
        headers.iter().filter(|h| !is_hop_header(h.name) && !named.contains(&h.name.to_ascii_lowercase()))
    {
        out.extend_from_slice(h.name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(h.value);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");
}

impl Asked {
    fn parse(head: &[u8]) -> Result<Self, Reject> {
        let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut request = httparse::Request::new(&mut headers);
        match request.parse(head) {
            Ok(httparse::Status::Complete(n)) if n == head.len() => {}
            Ok(_) => return Err(bad("the request head is malformed")),
            Err(e) => return Err(bad(format!("the request head is malformed: {e}"))),
        }
        let (method, target) = (request.method.unwrap_or_default(), request.path.unwrap_or_default());
        // It goes into the audit log.
        if method.len() > MAX_METHOD || !method.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return Err(bad("this is not an HTTP method"));
        }
        if method == "CONNECT" {
            let (host, port) = split_authority(target).map_err(bad)?;
            let port = port.ok_or_else(|| bad("CONNECT needs `host:port`"))?;
            return Ok(Self { method: method.to_owned(), host, port, forward: None });
        }
        let to = Target::parse(target)
            .map_err(|e| bad(format!("this is an HTTP proxy, and the request does not name a host: {e}")))?;
        if to.https {
            return Err(bad("use CONNECT for https"));
        }
        let body = Framing::of(request.headers)?.unwrap_or(Framing::Length(0));
        // The host that was checked is the one that is asked for, whatever the client's `Host` says.
        let mut out = format!(
            "{method} {} HTTP/1.{}\r\nHost: {}\r\n",
            to.path,
            request.version.unwrap_or(1),
            to.host_header()
        )
        .into_bytes();
        copy_headers(&mut out, request.headers);
        Ok(Self {
            method: method.to_owned(),
            host: to.host,
            port: to.port,
            forward: Some(Forward { head: out, body, no_answer_body: method == "HEAD" }),
        })
    }
}

/// Where a message body ends.
enum Framing {
    Length(u64),
    Chunked(Chunked),
    UntilClose,
}

impl Framing {
    /// What the headers say, `None` when they say nothing. Two readings of one message are an error.
    fn of(headers: &[httparse::Header<'_>]) -> Result<Option<Self>, Reject> {
        let values = |name: &str| {
            headers
                .iter()
                .filter(move |h| h.name.eq_ignore_ascii_case(name))
                .map(|h| h.value)
                .collect::<Vec<_>>()
        };
        let (lengths, codings) = (values("content-length"), values("transfer-encoding"));
        match (lengths.as_slice(), codings.as_slice()) {
            ([], []) => Ok(None),
            ([length], []) => std::str::from_utf8(length)
                .ok()
                .filter(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|l| l.parse().ok())
                .map(|n| Some(Self::Length(n)))
                .ok_or_else(|| bad("the Content-Length is malformed")),
            ([], [coding]) if coding.eq_ignore_ascii_case(b"chunked") => {
                Ok(Some(Self::Chunked(Chunked::Size(Vec::new()))))
            }
            _ => Err(bad("the length of the body is ambiguous")),
        }
    }

    /// How many of `bytes` belong to the message, and whether it ends there.
    fn take(&mut self, bytes: &[u8]) -> Result<(usize, bool), Reject> {
        match self {
            Self::Length(left) => {
                let n = usize::try_from(*left).unwrap_or(usize::MAX).min(bytes.len());
                *left -= n as u64;
                Ok((n, *left == 0))
            }
            Self::Chunked(state) => state.take(bytes),
            Self::UntilClose => Ok((bytes.len(), false)),
        }
    }

    fn is_empty(&self) -> bool {
        matches!(self, Self::Length(0))
    }
}

/// Finds the end of a chunked body; the bytes themselves go on unchanged.
enum Chunked {
    /// In a size line, with what it holds so far.
    Size(Vec<u8>),
    /// In a chunk: bytes left of it and of the line end after it.
    Data(u64),
    /// In the lines after the last chunk.
    Trailer(Vec<u8>),
}

impl Chunked {
    const MAX_LINE: usize = 8 * 1024;

    fn take(&mut self, bytes: &[u8]) -> Result<(usize, bool), Reject> {
        let malformed = || bad("the chunked body is malformed");
        let mut at = 0;
        while at < bytes.len() {
            let in_trailer = matches!(self, Self::Trailer(_));
            match self {
                Self::Data(left) => {
                    // The last two bytes are the line end.
                    let n = usize::try_from(*left).unwrap_or(usize::MAX).min(bytes.len() - at);
                    for (i, b) in bytes[at..at + n].iter().enumerate().rev().take(2) {
                        match *left - i as u64 {
                            2 if *b != b'\r' => return Err(malformed()),
                            1 if *b != b'\n' => return Err(malformed()),
                            _ => {}
                        }
                    }
                    *left -= n as u64;
                    at += n;
                    if *left == 0 {
                        *self = Self::Size(Vec::new());
                    }
                }
                Self::Size(line) | Self::Trailer(line) => {
                    let b = bytes[at];
                    at += 1;
                    line.push(b);
                    if line.len() > Self::MAX_LINE || (b != b'\n' && line.iter().rev().nth(1) == Some(&b'\r'))
                    {
                        return Err(malformed());
                    }
                    if b != b'\n' {
                        continue;
                    }
                    let line = std::mem::take(line);
                    let text = line.strip_suffix(b"\r\n").ok_or_else(malformed)?;
                    if in_trailer {
                        if text.is_empty() {
                            return Ok((at, true));
                        }
                        *self = Self::Trailer(Vec::new());
                        continue;
                    }
                    let digits = text.split(|b| *b == b';').next().unwrap_or_default().trim_ascii_end();
                    if digits.is_empty() || digits.len() > 15 || !digits.iter().all(u8::is_ascii_hexdigit) {
                        return Err(malformed());
                    }
                    let size = std::str::from_utf8(digits).ok().and_then(|d| u64::from_str_radix(d, 16).ok());
                    *self = match size.ok_or_else(malformed)? {
                        0 => Self::Trailer(Vec::new()),
                        n => Self::Data(n + 2),
                    };
                }
            }
        }
        Ok((at, false))
    }
}

/// Why a direction stopped.
enum Broken {
    /// Reading or writing failed, or the peer closed in the middle.
    Io,
    /// The bytes are not what they should be.
    Reject(Reject),
    Credential,
}

/// What a direction does with the bytes that pass.
trait Filter {
    /// Takes what was read and puts what goes on into `out`. True when nothing more is to be read.
    fn feed(&mut self, bytes: &[u8], out: &mut Vec<u8>) -> Result<bool, Broken>;
    /// The sender closed.
    fn close(&mut self) -> Result<(), Broken>;
}

/// Everything, both ways; the count is for the audit log.
struct Tunnel(u64);

impl Filter for Tunnel {
    fn feed(&mut self, bytes: &[u8], out: &mut Vec<u8>) -> Result<bool, Broken> {
        self.0 += bytes.len() as u64;
        out.extend_from_slice(bytes);
        Ok(false)
    }

    fn close(&mut self) -> Result<(), Broken> {
        Ok(())
    }
}

/// The body of a plain HTTP request, up to its end. The start of what could be a credential is held
/// back until it is clear that it is none.
struct Upload {
    body: Framing,
    masker: ByteMasker,
    held: Vec<u8>,
    sent: u64,
}

impl Filter for Upload {
    fn feed(&mut self, bytes: &[u8], out: &mut Vec<u8>) -> Result<bool, Broken> {
        let (n, done) = self.body.take(bytes).map_err(Broken::Reject)?;
        self.held.extend_from_slice(&bytes[..n]);
        let mut clear = self.masker.push(&bytes[..n]);
        if done {
            clear.extend(self.masker.finish());
        }
        if !self.held.starts_with(&clear) {
            return Err(Broken::Credential);
        }
        self.held.drain(..clear.len());
        self.sent += clear.len() as u64;
        out.extend(clear);
        Ok(done)
    }

    fn close(&mut self) -> Result<(), Broken> {
        Err(Broken::Io)
    }
}

/// The answer of a server: its head, with the connection headers replaced, then its body up to the end.
struct Download {
    head: Vec<u8>,
    no_body: bool,
    /// Known after the head.
    body: Option<Framing>,
    status: Option<u16>,
    received: u64,
}

impl Download {
    /// The final head and the length of what it was read from; `None` while it is incomplete.
    fn parse_head(&mut self, out: &mut Vec<u8>) -> Result<Option<usize>, Reject> {
        let wrong =
            |why: &str| Reject(502, "Bad Gateway", format!("the server's answer is malformed: {why}"));
        let mut from = 0;
        loop {
            let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
            let mut response = httparse::Response::new(&mut headers);
            let n = match response.parse(&self.head[from..]) {
                Ok(httparse::Status::Complete(n)) => n,
                Ok(httparse::Status::Partial) if self.head.len() - from > MAX_HEAD => {
                    return Err(wrong("the head is too large"));
                }
                Ok(httparse::Status::Partial) => {
                    self.head.drain(..from);
                    return Ok(None);
                }
                Err(e) => return Err(wrong(&e.to_string())),
            };
            let status = response.code.unwrap_or_default();
            if status == 101 || status < 100 {
                return Err(wrong("an upgrade nobody asked for"));
            }
            if status < 200 {
                out.extend_from_slice(&self.head[from..from + n]);
                from += n;
                continue;
            }
            self.status = Some(status);
            self.body = Some(if self.no_body || matches!(status, 204 | 304) {
                Framing::Length(0)
            } else {
                let framing = Framing::of(response.headers).map_err(|Reject(_, _, why)| wrong(&why))?;
                framing.unwrap_or(Framing::UntilClose)
            });
            let line = format!(
                "HTTP/1.{} {status} {}\r\n",
                response.version.unwrap_or(1),
                response.reason.unwrap_or_default()
            );
            out.extend_from_slice(line.as_bytes());
            copy_headers(out, response.headers);
            return Ok(Some(from + n));
        }
    }
}

impl Filter for Download {
    fn feed(&mut self, bytes: &[u8], out: &mut Vec<u8>) -> Result<bool, Broken> {
        let mut first = Vec::new();
        let mut bytes = bytes;
        if self.body.is_none() {
            self.head.extend_from_slice(bytes);
            let Some(end) = self.parse_head(out).map_err(Broken::Reject)? else { return Ok(false) };
            first = std::mem::take(&mut self.head).split_off(end);
            bytes = &first;
        }
        let Some(body) = &mut self.body else { return Ok(false) };
        if body.is_empty() {
            return Ok(true);
        }
        let (n, done) = body.take(bytes).map_err(Broken::Reject)?;
        self.received += n as u64;
        out.extend_from_slice(&bytes[..n]);
        drop(first);
        Ok(done)
    }

    fn close(&mut self) -> Result<(), Broken> {
        match self.body {
            Some(Framing::UntilClose) => Ok(()),
            _ => Err(Broken::Io),
        }
    }
}

/// One direction of a connection.
struct Half<'a, F> {
    from: &'a TcpStream,
    to: &'a TcpStream,
    filter: F,
    out: Vec<u8>,
    at: usize,
    /// Nothing more is read; over once `out` is written.
    ended: bool,
    /// Reading failed: the sender did not end, it is gone.
    lost: bool,
    /// Bytes the receiver was given.
    written: u64,
}

impl<'a, F: Filter> Half<'a, F> {
    fn new(from: &'a TcpStream, to: &'a TcpStream, filter: F) -> Self {
        Self { from, to, filter, out: Vec::new(), at: 0, ended: false, lost: false, written: 0 }
    }

    fn feed(&mut self, bytes: &[u8]) -> Result<(), Broken> {
        self.ended |= self.filter.feed(bytes, &mut self.out)?;
        Ok(())
    }

    fn over(&self) -> bool {
        self.ended && self.at == self.out.len()
    }

    fn waits_for(&self) -> Option<(BorrowedFd<'a>, PollFlags)> {
        if self.at < self.out.len() {
            Some((self.to.as_fd(), PollFlags::OUT))
        } else {
            (!self.ended).then(|| (self.from.as_fd(), PollFlags::IN))
        }
    }

    /// Writes what is there, else reads some more; neither blocks.
    fn step(&mut self) -> Result<(), Broken> {
        let (mut from, mut to) = (self.from, self.to);
        let writes = self.at < self.out.len();
        let moved = if writes {
            to.write(&self.out[self.at..]).map(|n| {
                self.at += n;
                self.written += n as u64;
                if self.at == self.out.len() {
                    self.out.clear();
                    self.at = 0;
                }
                None
            })
        } else if self.ended {
            return Ok(());
        } else {
            let mut buf = [0u8; READ_SIZE];
            from.read(&mut buf).map(|n| Some(buf[..n].to_vec()))
        };
        match moved {
            Ok(None) => Ok(()),
            Ok(Some(bytes)) if bytes.is_empty() => {
                self.ended = true;
                self.filter.close()
            }
            Ok(Some(bytes)) => self.feed(&bytes),
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => Ok(()),
            Err(_) => {
                self.lost = !writes;
                Err(Broken::Io)
            }
        }
    }
}

fn tunnel(client: &TcpStream, server: &TcpStream, rest: &[u8], gate: &Gate, record: &mut Record) {
    if write_all(client, gate, b"HTTP/1.1 200 Connection established\r\n\r\n").is_err() {
        record.error = Some(cut_off(record));
        return;
    }
    record.status = Some(200);
    let mut up = Half::new(client, server, Tunnel(0));
    let mut down = Half::new(server, client, Tunnel(0));
    let _ = up.feed(rest);
    let (mut up_open, mut down_open) = (true, true);
    // What the client had been given when its end of file was read.
    let mut given = 0;
    while up_open || down_open {
        let fds: Vec<_> = [up_open.then(|| up.waits_for()), down_open.then(|| down.waits_for())]
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        if gate.wait(&fds, None).is_err() {
            break;
        }
        // A side that closed for writing can still read, so each direction ends for itself.
        if up_open && (up.step().is_err() || up.over()) {
            if !up.ended && !up.lost {
                // The client is there, and the server does not take what it sends.
                record.error = Some(cut_off(record));
            }
            up_open = false;
            given = down.written;
            let _ = server.shutdown(Shutdown::Write);
        }
        if down_open && (down.step().is_err() || down.over()) {
            // Many servers reset a connection that the client has left. A client that only stopped writing
            // looks the same, unless it was given something since: one that has left resets then.
            let reads = !up.ended || (down.written > given && matches!(client.take_error(), Ok(None)));
            if down.lost && !up.lost && reads {
                record.error = Some(cut_off(record));
            }
            down_open = false;
            let _ = client.shutdown(Shutdown::Write);
        }
    }
    (record.sent, record.received) = (up.filter.0, down.filter.0);
    if gate.cut.load(Ordering::SeqCst) {
        record.error = Some(cut_off(record));
    }
}

/// Passes one plain HTTP request on and its answer back.
fn exchange(
    client: &TcpStream,
    server: &TcpStream,
    forward: Forward,
    rest: &[u8],
    shared: &Shared,
    (host, port): (&NetHost, u16),
    record: &mut Record,
) {
    let Shared { gate, net } = shared;
    let Forward { head, body, no_answer_body } = forward;
    let no_body = body.is_empty();
    let upload = Upload { body, masker: ByteMasker::new(net.redactor()), held: Vec::new(), sent: 0 };
    let mut up = Half::new(client, server, upload);
    up.out = head;
    let mut down = Half::new(
        server,
        client,
        Download { head: Vec::new(), no_body: no_answer_body, body: None, status: None, received: 0 },
    );
    let mut result = if no_body {
        up.ended = true;
        Ok(())
    } else if rest.is_empty() {
        Ok(())
    } else {
        up.feed(rest)
    };
    let mut sending = true;
    let mut answered = false;
    while result.is_ok() && !down.over() {
        let fds: Vec<_> =
            [sending.then(|| up.waits_for()).flatten(), down.waits_for()].into_iter().flatten().collect();
        if gate.wait(&fds, None).is_err() {
            break;
        }
        if sending && !up.over() {
            match up.step() {
                // The server may answer before it read everything, and stop reading then.
                Err(Broken::Io) => sending = false,
                other => result = other,
            }
        }
        if result.is_ok() {
            result = down.step();
            answered |= down.filter.status.is_some() || down.at > 0 || !down.out.is_empty();
        }
    }
    (record.sent, record.received, record.status) =
        (up.filter.sent, down.filter.received, down.filter.status);
    let (reject, error) = match result {
        Ok(()) if down.over() => return let_go(client, gate),
        // The call is over.
        Ok(()) => {
            record.error = Some(cut_off(record));
            return;
        }
        Err(Broken::Credential) => refused(credential_refusal(host, port)),
        Err(Broken::Reject(reject)) => {
            let error = HostError::new(reject.2.clone());
            (reject, error)
        }
        Err(Broken::Io) => {
            let why = format!("the connection to `{}` broke off", authority(host, port));
            (Reject(502, "Bad Gateway", why.clone()), HostError::new(why))
        }
    };
    record.error = Some(error);
    if answered {
        // A plain close would look like the end of a body that has no length.
        let _ = rustix::net::sockopt::set_socket_linger(client, Some(Duration::ZERO));
    } else {
        record.status = Some(reject.0);
        answer(client, gate, &reject);
    }
}

#[cfg(test)]
mod tests {
    use ader_config::NetRule;
    use ader_hooks::Redactor;

    use super::*;
    use crate::net_lookup;

    /// The next connection, which must come soon.
    fn accept_soon(listener: &TcpListener) -> TcpStream {
        listener.set_nonblocking(true).unwrap();
        let started = Instant::now();
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    return stream;
                }
                Err(e) => assert!(started.elapsed() < Duration::from_secs(5), "nobody connected: {e}"),
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// What is recorded of a tunnel that ends by what `ends` does with the client's and the server's socket.
    fn tunnelled(ends: impl FnOnce(TcpStream, TcpStream)) -> Record {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let name = server.local_addr().unwrap().to_string();
        let net = Net::new(&[NetRule::parse(&name).unwrap()], Redactor::default());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let proxy = Proxy::start(listener, net).unwrap();
        client.write_all(format!("CONNECT {name} HTTP/1.1\r\n\r\n").as_bytes()).unwrap();
        let stream = accept_soon(&server);
        for side in [&client, &stream] {
            side.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        }
        let mut head = [0u8; 39];
        client.read_exact(&mut head).unwrap();
        assert!(head.ends_with(b"\r\n\r\n"), "{head:?}");
        ends(client, stream);
        // Not cut off by the end of the proxy: the tunnel came to its own end.
        proxy.records.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    fn reset(stream: TcpStream) {
        rustix::net::sockopt::set_socket_linger(&stream, Some(Duration::ZERO)).unwrap();
    }

    #[test]
    fn a_reset_in_the_middle_of_an_upload_is_an_error() {
        // The server takes nothing, so the proxy waits to write to it.
        let r = tunnelled(|mut client, server| {
            client.set_write_timeout(Some(Duration::from_millis(300))).unwrap();
            while client.write(&[0u8; 64 * 1024]).is_ok() {}
            reset(server);
            // Until the proxy has seen it.
            let _ = client.read_to_end(&mut Vec::new());
        });
        assert!(r.error.is_some() && r.sent > 0, "{r:?}");
    }

    /// The client has said all it wants and reads the answer.
    #[test]
    fn a_reset_while_a_half_closed_client_reads_is_an_error() {
        let r = tunnelled(|mut client, mut server| {
            client.write_all(b"hello").unwrap();
            client.shutdown(Shutdown::Write).unwrap();
            let mut asked = String::new();
            server.read_to_string(&mut asked).unwrap();
            server.write_all(b"abc").unwrap();
            client.read_exact(&mut [0u8; 3]).unwrap();
            reset(server);
            assert_eq!(client.read_to_end(&mut Vec::new()).unwrap(), 0);
        });
        assert!(r.error.is_some(), "{r:?}");
        assert_eq!((r.status, r.sent, r.received), (Some(200), 5, 3));
    }

    /// Many servers reset a connection that the client has left.
    #[test]
    fn a_tunnel_that_the_client_leaves_first_is_no_error() {
        for (last_words, resets) in [("", false), ("", true), ("bye", true)] {
            let r = tunnelled(|mut client, mut server| {
                client.write_all(b"hello").unwrap();
                server.read_exact(&mut [0u8; 5]).unwrap();
                server.write_all(b"abc").unwrap();
                client.read_exact(&mut [0u8; 3]).unwrap();
                drop(client);
                assert_eq!(server.read_to_end(&mut Vec::new()).unwrap(), 0);
                server.write_all(last_words.as_bytes()).unwrap();
                thread::sleep(Duration::from_millis(50));
                if resets {
                    reset(server);
                }
            });
            assert!(r.error.is_none() && r.sent == 5, "{last_words:?} {resets}: {r:?}");
        }
    }

    /// What is recorded of `request` when the server answers `reply` and is then silent (or resets the
    /// connection), and the call ends once the client has read what there is.
    fn recorded(request: &str, reply: &'static str, reset: bool) -> Record {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let name = server.local_addr().unwrap().to_string();
        let net = Net::new(&[NetRule::parse(&name).unwrap()], Redactor::default());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let mut proxy = Proxy::start(listener, net).unwrap();
        client.write_all(request.replace("SERVER", &name).as_bytes()).unwrap();
        let mut stream = accept_soon(&server);
        stream.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        while stream.read(&mut [0u8; 4096]).is_ok_and(|n| n > 0) {}
        stream.write_all(reply.as_bytes()).unwrap();
        // Up to the silence.
        let mut buf = [0u8; 4096];
        while client.read(&mut buf).is_ok_and(|n| n > 0) {}
        if reset {
            rustix::net::sockopt::set_socket_linger(&stream, Some(Duration::ZERO)).unwrap();
            drop(stream);
            while client.read(&mut buf).is_ok_and(|n| n > 0) {}
        }
        proxy.stop();
        proxy.records.try_recv().unwrap()
    }

    #[test]
    fn an_exchange_that_does_not_finish_is_an_error_with_what_was_seen() {
        const POST: &str = "POST http://SERVER/ HTTP/1.1\r\nContent-Length: 4\r\n\r\nword";
        for (reply, status, received) in [
            ("", None, 0),
            ("HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nabc", Some(200), 3),
            ("HTTP/1.1 200 OK\r\n\r\nabc", Some(200), 3),
        ] {
            let r = recorded(POST, reply, false);
            assert_eq!((r.status, r.sent, r.received), (status, 4, received), "{reply:?}");
            assert!(r.error.is_some(), "{reply:?}");
        }
        assert!(recorded(POST, "HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc", false).error.is_none());
        let r = recorded("CONNECT SERVER HTTP/1.1\r\n\r\nword", "abc", true);
        assert_eq!((r.status, r.sent, r.received), (Some(200), 4, 3));
        assert!(r.error.is_some());
    }

    /// That is no refusal of the host, which only the user could change.
    #[test]
    fn too_many_open_lookups_are_a_temporary_failure() {
        static GIVES_UP: AtomicBool = AtomicBool::new(false);
        fn silent(_: &str, _: u16) -> io::Result<Vec<std::net::SocketAddr>> {
            while !GIVES_UP.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(5));
            }
            Ok(Vec::new())
        }
        let net = Net::new(&[NetRule::parse("*.example.com").unwrap()], Redactor::default())
            .with_lookups(net_lookup::tests::all_in_use(silent));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut proxy = Proxy::start(listener, net).unwrap();
        client.write_all(b"CONNECT one-more.example.com:443 HTTP/1.1\r\n\r\n").unwrap();
        let mut got = String::new();
        let read = client.read_to_string(&mut got);
        GIVES_UP.store(true, Ordering::SeqCst);
        read.unwrap();
        assert!(got.starts_with("HTTP/1.1 503 ") && got.contains("lookups"), "{got}");
        drop(client);
        proxy.stop();
        let e = proxy.records.try_recv().unwrap().error.unwrap();
        assert_eq!(e.fields["kind"], "budget", "{e:?}");
    }

    /// Runs the proxy on a plain socket of this machine, with a server behind it that sends `reply`
    /// once it got a whole head and nothing more comes. What the client was sent (an error if the connection was reset) and
    /// what the server was sent.
    fn through(parts: &[&str], reply: &'static str) -> (Result<String, io::ErrorKind>, String) {
        through_with(parts, reply, Redactor::default())
    }

    fn through_with(
        parts: &[&str],
        reply: &'static str,
        redactor: Redactor,
    ) -> (Result<String, io::ErrorKind>, String) {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let name = server.local_addr().unwrap().to_string();
        let rules = [&name, "*.example.com"].map(|r| NetRule::parse(r).unwrap());
        let net = Net::new(&rules, redactor);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let mut proxy = Proxy::start(listener, net).unwrap();
        let (tx, seen) = mpsc::channel();
        thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
            let (mut held, mut answered) = (Vec::new(), false);
            let mut buf = [0u8; 4096];
            loop {
                match stream.read(&mut buf) {
                    Ok(n @ 1..) => held.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        if !answered && held.windows(4).any(|w| w == b"\r\n\r\n") {
                            answered = true;
                            stream.write_all(reply.as_bytes()).unwrap();
                            stream.shutdown(Shutdown::Write).unwrap();
                        }
                    }
                    _ => break,
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&held).into_owned());
        });
        for part in parts {
            // The proxy may have answered and closed already.
            let _ = client.write_all(part.replace("SERVER", &name).as_bytes());
            thread::sleep(Duration::from_millis(20));
        }
        let mut got = String::new();
        let read = client.read_to_string(&mut got).map(|_| got).map_err(|e| e.kind());
        drop(client);
        proxy.stop();
        (read, seen.recv_timeout(Duration::from_millis(500)).unwrap_or_default())
    }

    const OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
    const POST: &str = "POST http://SERVER/ HTTP/1.1\r\n";

    #[test]
    fn a_body_is_passed_on_up_to_its_end_and_nothing_after_it() {
        let next = "GET http://other.example/ HTTP/1.1\r\n\r\n";
        let chunked = "5;ext=1\r\nhello\r\nA\r\n0123456789\r\n0\r\nTrailer: x\r\n\r\n";
        let head = "Transfer-Encoding: chunked\r\n\r\n";
        // Whole, and cut at every byte that could matter.
        let (got, sent) = through(&[POST, head, chunked, next], OK);
        assert!(got.unwrap().ends_with("ok"));
        assert!(sent.ends_with(&format!("\r\n\r\n{chunked}")), "{sent}");
        let pieces: Vec<&str> = chunked.split_inclusive(['\r', '\n', '5']).collect();
        let (got, sent) = through(&[&[POST, head][..], &pieces, &[next]].concat(), OK);
        assert!(got.unwrap().ends_with("ok"));
        assert!(sent.ends_with(&format!("\r\n\r\n{chunked}")), "{sent}");

        let (_, sent) = through(&[POST, "Content-Length: 4\r\n\r\nbo", &format!("dy{next}")], OK);
        assert!(sent.ends_with("\r\n\r\nbody"), "{sent}");
        let (_, sent) = through(&[POST, "\r\n", "no length, no body"], OK);
        assert!(sent.ends_with("\r\n\r\n"), "{sent}");
    }

    #[test]
    fn a_request_that_can_be_read_in_two_ways_is_refused() {
        for request in [
            "GET / HTTP/1.1\r\nHost: SERVER\r\n\r\n",
            "GET https://SERVER/ HTTP/1.1\r\n\r\n",
            "GET ftp://SERVER/ HTTP/1.1\r\n\r\n",
            "GET http://user@SERVER/ HTTP/1.1\r\n\r\n",
            "CONNECT 127.0.0.1 HTTP/1.1\r\n\r\n",
            "CONNECT http://SERVER/ HTTP/1.1\r\n\r\n",
            "GET http://SERVER/ HTTP/1.1\nHost: x\n\nGET http://SERVER/b HTTP/1.1\r\n\r\n",
            "POST http://SERVER/ HTTP/1.1\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
            "POST http://SERVER/ HTTP/1.1\r\nContent-Length: 4\r\nContent-Length: 5\r\n\r\nbody",
            "POST http://SERVER/ HTTP/1.1\r\nContent-Length: +4\r\n\r\nbody",
            "POST http://SERVER/ HTTP/1.1\r\nTransfer-Encoding: gzip, chunked\r\n\r\n0\r\n\r\n",
            "not http\r\n\r\n",
        ] {
            let (got, sent) = through(&[request], OK);
            assert!(got.as_ref().is_ok_and(|g| g.starts_with("HTTP/1.1 400 ")), "{request}: {got:?}");
            assert_eq!(sent, "", "{request}");
        }
        // Found out only in the middle: the server gets no end of the message.
        for body in ["5\r\nhelloX\r\n0\r\n\r\n", "5\nhello\r\n0\r\n\r\n", "-1\r\n\r\n", "\r\n\r\n"] {
            let (got, sent) = through(&[POST, "Transfer-Encoding: chunked\r\n\r\n", body], OK);
            assert!(got.as_ref().is_ok_and(|g| g.starts_with("HTTP/1.1 400 ")), "{body:?}: {got:?}");
            assert!(!sent.ends_with("0\r\n\r\n"), "{body:?}: {sent}");
        }
    }

    #[test]
    fn a_method_does_not_push_the_host_out_of_the_audit_log() {
        for method in ["X".repeat(5000), "GET;".into()] {
            let (got, sent) = through(&[&format!("{method} http://SERVER/ HTTP/1.1\r\n\r\n")], OK);
            assert!(got.is_ok_and(|g| g.starts_with("HTTP/1.1 400 ")) && sent.is_empty(), "{sent}");
        }
    }

    /// Under a wildcard the name itself can carry something, to whoever answers the DNS query.
    #[test]
    fn a_host_name_cannot_carry_a_credential() {
        let key = "sk-Test-0123456789abcdef";
        for request in [
            format!("CONNECT {key}.example.com:443 HTTP/1.1\r\n\r\n"),
            format!("GET http://{key}.example.com/ HTTP/1.1\r\n\r\n"),
        ] {
            let (got, _) = through_with(&[&request], OK, Redactor::new([key.to_owned()]));
            let got = got.unwrap();
            assert!(got.starts_with("HTTP/1.1 403 ") && got.contains("credentials"), "{request}: {got}");
        }
    }

    #[test]
    fn headers_of_the_connection_end_at_the_proxy() {
        let request =
            "GET http://SERVER/ HTTP/1.1\r\nHost: evil\r\nConnection: keep-alive, x-mine\r\nX-Mine: 1\r\n\
                       Keep-Alive: 5\r\nProxy-Connection: keep-alive\r\nX-Kept: 2\r\n\r\n";
        let reply =
            "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 201 Made\r\nConnection: keep-alive\r\nX-Reply: 3\r\n\
                     Content-Length: 2\r\n\r\nokextra";
        let (got, sent) = through(&[request], reply);
        assert_eq!(
            got.unwrap(),
            "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 201 Made\r\nX-Reply: 3\r\nContent-Length: 2\r\n\
             Connection: close\r\n\r\nok"
        );
        assert!(
            sent.ends_with("\r\nX-Kept: 2\r\nConnection: close\r\n\r\n") && !sent.contains("evil"),
            "{sent}"
        );
        assert!(!sent.to_lowercase().contains("x-mine") && !sent.contains("eep-"), "{sent}");
    }

    #[test]
    fn a_broken_answer_does_not_look_complete() {
        const GET: &str = "GET http://SERVER/ HTTP/1.1\r\n\r\n";
        for reply in ["", "HTTP/1.1 200 OK\r\nContent-", "garbage\r\n\r\n", "HTTP/1.1 101 Switching\r\n\r\n"]
        {
            let (got, _) = through(&[GET], reply);
            assert!(got.as_ref().is_ok_and(|g| g.starts_with("HTTP/1.1 502 ")), "{reply:?}: {got:?}");
        }
        for reply in [
            "HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nshort",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nshort\r\n",
        ] {
            assert_eq!(through(&[GET], reply).0, Err(io::ErrorKind::ConnectionReset), "{reply:?}");
        }
        let (got, _) = through(&[GET], "HTTP/1.0 200 OK\r\n\r\nto the end");
        assert_eq!(got.unwrap(), "HTTP/1.0 200 OK\r\nConnection: close\r\n\r\nto the end");
        let (got, _) = through(
            &["HEAD http://SERVER/ HTTP/1.1\r\n\r\n"],
            "HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n",
        );
        assert!(got.unwrap().ends_with("Content-Length: 9\r\nConnection: close\r\n\r\n"));
    }
}
