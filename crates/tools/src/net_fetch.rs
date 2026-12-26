//! `net.fetch`: one HTTP request to a host in `allow.net`.

use std::io::{self, Read};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use ader_engine::{CallContext, HostError};
use ader_hooks::{truncate_field_until, TaskSpills, Violation, ViolationKind};
use serde_json::{json, Map, Value};
use ureq::config::Config;
use ureq::http::{header, HeaderMap, HeaderName, HeaderValue, Method, Request, Uri};
use ureq::tls::TlsConfig;
use ureq::unversioned::resolver::{ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{Connector, NextTimeout, RustlsConnector, TcpConnector};
use ureq::Agent;

use crate::args::{Args, Spec};
use crate::net::{
    authority, credential_refusal, in_background, Net, NetError, Record, Target, CONNECT_TIMEOUT,
};

const MAX_REDIRECTS: usize = 10;
/// The largest body taken, whatever `hooks.truncate_kb` says; it is held in memory.
const MAX_BODY_BYTES: u64 = 32 << 20;
const METHODS: [Method; 7] =
    [Method::GET, Method::HEAD, Method::POST, Method::PUT, Method::PATCH, Method::DELETE, Method::OPTIONS];
/// Headers that belong to the connection, which is ader's. `host` would ask for another host than the
/// one that was checked; `accept-encoding` could bring a body that cannot be read as text.
const RESERVED: [&str; 11] = [
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "upgrade",
    "te",
    "trailer",
    "expect",
    "accept-encoding",
    "http2-settings",
];

pub const FETCH: Spec = Spec {
    function: "net.fetch",
    shape: "{ url: string, method?: string, headers?: { [name: string]: string }, body?: string }",
    known: &["url", "method", "headers", "body"],
};

/// What the audit log keeps of the arguments: no path, no query, no headers and no body.
pub fn log_args(args: &Value) -> Value {
    let mut out = Map::new();
    let method = args.get("method").map_or(Some("GET"), Value::as_str);
    if let Some(method) = METHODS.iter().find(|m| Some(m.as_str()) == method) {
        out.insert("method".into(), method.as_str().into());
    }
    if let Some(target) = args.get("url").and_then(Value::as_str).and_then(|url| Target::parse(url).ok()) {
        out.insert("host".into(), target.host.to_string().into());
        out.insert("port".into(), target.port.into());
    }
    Value::Object(out)
}

/// Where a body goes that is too long for the result.
pub struct Keep<'a> {
    /// `hooks.truncate_kb` in bytes.
    pub max_bytes: usize,
    pub files: &'a TaskSpills,
}

pub struct FetchReq {
    target: Target,
    method: Method,
    headers: HeaderMap,
    body: Option<String>,
}

pub fn policy(net: &Net, args: &Value) -> Result<FetchReq, HostError> {
    let a = Args::parse(&FETCH, args)?;
    let url = a.string("url")?;
    let target = Target::parse(&url).map_err(|e| a.error(format!("`url`: {e}")))?;
    let method = a.opt_string("method")?.unwrap_or_else(|| "GET".into());
    let method = METHODS.iter().find(|m| m.as_str() == method).cloned().ok_or_else(|| {
        a.error(format!(
            "`method` must be one of {}",
            METHODS.iter().map(Method::as_str).collect::<Vec<_>>().join(", ")
        ))
    })?;
    let body = a.opt_string("body")?;
    if body.is_some() && matches!(method, Method::GET | Method::HEAD) {
        return Err(a.error(format!("a {method} request has no `body`")));
    }
    let mut headers = HeaderMap::new();
    match args.get("headers") {
        None | Some(Value::Null) => {}
        Some(Value::Object(map)) => {
            for (name, value) in map {
                let wrong = |what: &str| a.error(format!("header `{name}` {what}"));
                let lower = name.to_ascii_lowercase();
                if RESERVED.contains(&lower.as_str()) || lower.starts_with("proxy-") {
                    return Err(wrong("is set by ader and cannot be given"));
                }
                let key =
                    HeaderName::from_bytes(lower.as_bytes()).map_err(|_| wrong("is not a header name"))?;
                let text = value.as_str().ok_or_else(|| wrong("must be a string"))?;
                let text = HeaderValue::from_str(text)
                    .map_err(|_| wrong("has a value that is not one line of ASCII"))?;
                headers.append(key, text);
            }
        }
        Some(_) => return Err(a.error("argument `headers` must be an object of strings".into())),
    }
    let req = FetchReq { target, method, headers, body };
    check(net, &req)?;
    // As it was given too: a host name loses its capitals, and with them the look of a key.
    if net.has_credential(&url) {
        return Err(credential_refusal(&req.target.host, req.target.port).into());
    }
    Ok(req)
}

/// The rules every request passes before it is made, the first one and those after a redirect.
fn check(net: &Net, req: &FetchReq) -> Result<(), Violation> {
    let Target { host, port, .. } = &req.target;
    net.check_host(host, *port)?;
    let headers = req.headers.iter().any(|(name, value)| {
        net.has_credential(name.as_str()) || net.has_credential(value.to_str().unwrap_or_default())
    });
    if headers
        || net.has_credential(&req.target.to_string())
        || req.body.as_deref().is_some_and(|b| net.has_credential(b))
    {
        return Err(credential_refusal(host, *port));
    }
    Ok(())
}

/// Sends the request and follows its redirects, each a request of its own with the same checks.
/// `record` gets every connection. Ends at the script's deadline or a cancel; the request thread that is left
/// behind then has no connection any more and can make none.
pub fn body(
    mut req: FetchReq,
    net: &Net,
    keep: &Keep<'_>,
    record: &dyn Fn(Record),
    ctx: &CallContext<'_>,
) -> Result<Value, HostError> {
    for hops in 0..=MAX_REDIRECTS {
        let mut line = Record::new("net.fetch", req.method.as_str(), &req.target.host, req.target.port);
        let answer = send(&req, net, ctx, &mut line).map_err(|mut e| {
            if hops > 0 {
                e.message = format!("{} (after {hops} redirect(s))", e.message);
            }
            e
        });
        line.error = answer.as_ref().err().cloned();
        record(line);
        let answer = answer?;
        match answer.location {
            None => return result(&req, answer, net, keep, ctx),
            Some(location) => redirect(&mut req, answer.status, &location)?,
        }
    }
    Err(HostError::new(format!("net.fetch: more than {MAX_REDIRECTS} redirects")))
}

fn is_over(ctx: &CallContext<'_>) -> bool {
    ctx.is_cancelled() || Instant::now() >= ctx.deadline
}

/// The error of a call that ended first.
fn over(ctx: &CallContext<'_>, at: &str) -> HostError {
    HostError::new(if ctx.is_cancelled() {
        "net.fetch: cancelled".to_owned()
    } else {
        format!("net.fetch: the script's time limit passed at `{at}`")
    })
}

struct Answer {
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
    /// Where the answer sends the request on to.
    location: Option<Vec<u8>>,
}

fn send(req: &FetchReq, net: &Net, ctx: &CallContext<'_>, line: &mut Record) -> Result<Answer, HostError> {
    let Target { host, port, .. } = &req.target;
    let at = authority(host, *port);
    let stopped = || is_over(ctx);
    let failed = |e: NetError| match e {
        NetError::Refused(violation) => violation.into(),
        NetError::Failed(why) => HostError::new(format!("net.fetch: {why}")),
        NetError::Stopped => over(ctx, &at),
    };
    check(net, req)?;
    line.sent = req.body.as_ref().map_or(0, |b| b.len() as u64);
    let addresses = net.resolve(host, *port, &stopped).map_err(|e| {
        if matches!(e, NetError::Refused(_)) {
            // Nothing was to go there.
            line.sent = 0;
        }
        failed(e)
    })?;

    let mut request = Request::builder().method(req.method.clone()).uri(req.target.to_string());
    if let Some(headers) = request.headers_mut() {
        headers.extend(req.headers.clone());
    }
    let invalid = |e: ureq::http::Error| HostError::new(format!("net.fetch: cannot build the request: {e}"));
    let body = match &req.body {
        Some(body) => Some(body.clone()),
        // These announce the length of their body even when there is none.
        None if matches!(req.method, Method::POST | Method::PUT | Method::PATCH) => Some(String::new()),
        None => None,
    };
    let agent = agent(addresses, ctx.deadline);
    let worker = agent.clone();
    let seen = Arc::new(Seen::default());
    let progress = Arc::clone(&seen);
    let exchange: Box<dyn FnOnce() -> Result<Answer, Problem> + Send> = match body {
        Some(body) => {
            let request = request.body(body).map_err(invalid)?;
            Box::new(move || take(worker.run(request), &progress))
        }
        None => {
            let request = request.body(()).map_err(invalid)?;
            Box::new(move || take(worker.run(request), &progress))
        }
    };
    let done = in_background(&stopped, exchange).inspect_err(|_| {
        // Closes the connection under the thread, and one that it is still making.
        agent.shutdown();
    });
    line.status = Some(seen.status.load(Ordering::SeqCst)).filter(|status| *status != 0);
    line.received = seen.received.load(Ordering::SeqCst);
    done.map_err(failed)?.map_err(|e| match e {
        Problem::Network(_) if stopped() => failed(NetError::Stopped),
        Problem::Network(why) => HostError::new(format!("net.fetch: `{at}`: {why}")),
        Problem::TooLarge(size) => Violation {
            kind: ViolationKind::Budget,
            rule: "net.body".into(),
            limit: Some(MAX_BODY_BYTES),
            used: size,
            message: format!("the body `{at}` sent is larger than {} MiB", MAX_BODY_BYTES >> 20),
            hint: "Ask for a part of it: a `range` header, a page or a filter, if the server has one.".into(),
        }
        .into(),
    })
}

enum Problem {
    Network(String),
    TooLarge(Option<u64>),
}

/// What came of an answer so far, for the audit log: also when it breaks off or the call ends.
#[derive(Default)]
struct Seen {
    /// 0 before there is one.
    status: AtomicU16,
    received: AtomicU64,
}

fn take(
    response: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    seen: &Seen,
) -> Result<Answer, Problem> {
    let response = response.map_err(|e| Problem::Network(e.to_string()))?;
    let status = response.status().as_u16();
    seen.status.store(status, Ordering::SeqCst);
    let headers = response.headers().clone();
    let location = matches!(status, 301 | 302 | 303 | 307 | 308)
        .then(|| headers.get(header::LOCATION).map(|l| l.as_bytes().to_vec()))
        .flatten();
    // Nobody sees the body of a redirect.
    let body = if location.is_some() { Vec::new() } else { read_body(response.into_body(), seen)? };
    Ok(Answer { status, headers, body, location })
}

fn read_body(source: ureq::Body, seen: &Seen) -> Result<Vec<u8>, Problem> {
    let declared = source.content_length();
    if declared.is_some_and(|n| n > MAX_BODY_BYTES) {
        return Err(Problem::TooLarge(declared));
    }
    let mut source = source.into_reader().take(MAX_BODY_BYTES + 1);
    let mut body = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        match source.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            // A body shorter than announced, or a chunked one without its end, is an error of the reader.
            Err(e) => {
                return Err(Problem::Network(format!("the body broke off after {} bytes: {e}", body.len())))
            }
        }
        seen.received.store(body.len() as u64, Ordering::SeqCst);
    }
    if body.len() as u64 > MAX_BODY_BYTES {
        return Err(Problem::TooLarge(None));
    }
    Ok(body)
}

/// Turns `req` into the request a redirect asks for, as browsers do it.
fn redirect(req: &mut FetchReq, status: u16, location: &[u8]) -> Result<(), HostError> {
    let next = std::str::from_utf8(location)
        .map_err(|_| "not UTF-8".to_owned())
        .and_then(|l| req.target.join(l))
        .map_err(|e| {
            HostError::new(format!(
                "net.fetch: `{}` redirects to an address that cannot be used: {e}",
                authority(&req.target.host, req.target.port)
            ))
        })?;
    let to_get = match status {
        303 => req.method != Method::HEAD,
        301 | 302 => req.method == Method::POST,
        _ => false,
    };
    if to_get && req.method != Method::GET {
        req.method = Method::GET;
        req.body = None;
        for name in [
            header::CONTENT_TYPE,
            header::CONTENT_ENCODING,
            header::CONTENT_LANGUAGE,
            header::CONTENT_LOCATION,
        ] {
            req.headers.remove(name);
        }
    }
    if !next.same_origin(&req.target) {
        req.headers.remove(header::AUTHORIZATION);
        req.headers.remove(header::COOKIE);
    }
    req.target = next;
    Ok(())
}

fn result(
    req: &FetchReq,
    answer: Answer,
    net: &Net,
    keep: &Keep<'_>,
    ctx: &CallContext<'_>,
) -> Result<Value, HostError> {
    let Answer { status, headers, body, .. } = answer;
    let at = authority(&req.target.host, req.target.port);
    let with_status = |mut e: HostError| {
        e.fields.insert("status".into(), status.into());
        e
    };
    let unreadable = |what: String| {
        with_status(HostError::new(format!("net.fetch: `{at}` answered {status} with a body that {what}")))
    };
    let encodings = headers.get_all(header::CONTENT_ENCODING);
    if !body.is_empty() && encodings.iter().any(|e| !e.as_bytes().eq_ignore_ascii_case(b"identity")) {
        return Err(unreadable("is compressed, which was not asked for".into()));
    }
    let bytes = body.len();
    let body = String::from_utf8(body).map_err(|e| {
        unreadable(format!("is not UTF-8 text ({bytes} bytes, wrong at {})", e.utf8_error().valid_up_to()))
    })?;
    let mut out = Map::new();
    // Only a server that says how long its body is lets a cut-off one be told from a whole one.
    let sized =
        headers.contains_key(header::CONTENT_LENGTH) || headers.contains_key(header::TRANSFER_ENCODING);
    if !sized && req.method != Method::HEAD && !matches!(status, 204 | 304) {
        out.insert("length_unknown".into(), true.into());
    }
    let mut shown = Map::new();
    for name in headers.keys() {
        // Header bytes are Latin-1 where they are not ASCII.
        let values = headers
            .get_all(name)
            .iter()
            .map(|v| v.as_bytes().iter().map(|b| char::from(*b)).collect::<String>());
        shown.insert(name.as_str().to_owned(), values.collect::<Vec<_>>().join(", ").into());
    }
    out.insert("status".into(), json!(status));
    // Of the last request: where the redirects led.
    out.insert("url".into(), req.target.to_string().into());
    out.insert("headers".into(), Value::Object(shown));
    // Masked before it is cut, so that no part of a secret stays at the cut.
    let body = net.redactor().redact_str(&body).into_owned();
    let size = body.len();
    out.insert("body".into(), body.into());
    out.insert("truncated".into(), false.into());
    let mut out = Value::Object(out);
    truncate_field_until(&mut out, "body", "", keep.max_bytes, keep.files, &|| is_over(ctx)).map_err(
        |e| {
            with_status(match e.kind() {
                io::ErrorKind::Interrupted => over(ctx, &at),
                _ => HostError::new(format!("net.fetch: could not save the full body: {e}")),
            })
        },
    )?;
    if out["truncated"] == true && out.get("full_output").is_none() {
        let refused = Violation {
            kind: ViolationKind::Budget,
            rule: "net.full_output".into(),
            limit: Some(keep.max_bytes as u64),
            used: Some(size as u64),
            message: format!(
                "`{at}` answered {status} with a body of {size} bytes, which is too long for a result, and this \
                 task's space for full results is used up"
            ),
            hint: "Fetch less: a `range` header, a page or a filter, if the server has one. The user can raise \
                   `truncate_kb` under [hooks], so that longer bodies fit in a result."
                .into(),
        };
        return Err(with_status(refused.into()));
    }
    Ok(out)
}

/// The addresses that were checked, whatever the name stands for by now.
#[derive(Debug)]
struct Checked(Vec<SocketAddr>);

impl Resolver for Checked {
    fn resolve(&self, _: &Uri, _: &Config, _: NextTimeout) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let mut out = self.empty();
        self.0.iter().for_each(|a| out.push(*a));
        Ok(out)
    }
}

/// An agent for one request: it knows only the addresses that were checked, uses no proxy, follows
/// nothing by itself and gives up at the deadline.
fn agent(addresses: Vec<SocketAddr>, deadline: Instant) -> Agent {
    // rustls deprecates the ring provider only for lacking post-quantum key exchange; see ader-llm.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let tls = TlsConfig::builder().unversioned_rustls_crypto_provider(Arc::new(provider)).build();
    let config = Agent::config_builder()
        .tls_config(tls)
        .http_status_as_error(false)
        .max_redirects(0)
        .proxy(None)
        .user_agent("ader")
        .accept_encoding("identity")
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(deadline.saturating_duration_since(Instant::now())))
        .build();
    let connector = ().chain(TcpConnector::default()).chain(RustlsConnector::default());
    Agent::with_parts(config, connector, Checked(addresses))
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use ader_config::NetRule;
    use ader_hooks::Redactor;

    use super::*;
    use crate::net_lookup::Lookups;

    /// The size of a body that did not get as far as a connection, and none for a host that is refused.
    #[test]
    fn a_failed_lookup_is_logged_with_the_size_of_the_body() {
        static UNKNOWN: Lookups = Lookups::new(|_, _| Err(io::Error::other("no such name")));
        static PRIVATE: Lookups = Lookups::new(|_, port| Ok(vec![SocketAddr::from(([10, 0, 0, 1], port))]));
        for (lookups, name, sent) in [(&UNKNOWN, "Error", 5), (&PRIVATE, "Violation", 0)] {
            let net = Net::new(&[NetRule::parse("api.example.com").unwrap()], Redactor::default())
                .with_lookups(lookups);
            let args = json!({ "url": "http://api.example.com/", "method": "POST", "body": "hello" });
            let req = policy(&net, &args).unwrap();
            let mut line = Record::new("net.fetch", "POST", &req.target.host, req.target.port);
            let cancel = AtomicBool::new(false);
            let ctx = CallContext::new(Instant::now() + Duration::from_secs(5), &cancel);
            let e = send(&req, &net, &ctx, &mut line).err().unwrap();
            assert_eq!((e.name.as_str(), line.sent), (name, sent), "{e:?}");
        }
    }
}
