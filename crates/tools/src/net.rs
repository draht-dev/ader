//! What `net.fetch` and the proxy for the programs of `exec` have in common: the `allow.net` rules, the
//! check of the addresses a name stands for, the check for ader's credentials, and the record that
//! every connection leaves in the audit log.

use std::collections::BTreeSet;
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use ader_config::{parse_port, NetHost, NetRule};
use ader_engine::HostError;
use ader_hooks::{Pipeline, Redactor, Violation, ViolationKind};
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, CONTROLS};
use serde_json::{json, Value};

use crate::net_lookup::{Lookups, OF_THIS_PROCESS};

pub const RULE: &str = "allow.net";
/// How the audit log names a connection, whoever made it. Not an identifier, so no tool has it.
const RECORD: &str = "@net";
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Addresses of one name that are tried. All of them are checked.
const MAX_ADDRESSES: usize = 16;
/// How often a wait looks whether the call is over.
pub const STOP_POLL: Duration = Duration::from_millis(20);

/// Why a connection was not made.
#[derive(Debug)]
pub enum NetError {
    Refused(Violation),
    Failed(String),
    /// The call ended first.
    Stopped,
}

/// The network rules of a task.
#[derive(Debug, Clone)]
pub struct Net {
    rules: Arc<[NetRule]>,
    redactor: Redactor,
    lookups: &'static Lookups,
}

impl Net {
    pub fn new(rules: &[NetRule], redactor: Redactor) -> Self {
        Self { rules: rules.into(), redactor, lookups: &OF_THIS_PROCESS }
    }

    #[cfg(test)]
    pub fn with_lookups(self, lookups: &'static Lookups) -> Self {
        Self { lookups, ..self }
    }

    /// Whether anything can be reached at all.
    pub fn is_open(&self) -> bool {
        !self.rules.is_empty()
    }

    /// Whether `allow.net` lists this machine itself.
    pub fn lists_loopback(&self) -> bool {
        self.rules.iter().any(NetRule::is_loopback)
    }

    fn refusal(&self, message: String) -> Violation {
        let hint = if self.rules.is_empty() {
            "No network hosts are allowed. Only the user can change this: `net` under [allow] in the global ader.toml."
                .to_owned()
        } else {
            let names: BTreeSet<String> = self.rules.iter().map(|r| format!("`{r}`")).collect();
            format!("Allowed: {}.", names.into_iter().collect::<Vec<_>>().join(", "))
        };
        Violation { kind: ViolationKind::Policy, rule: RULE.into(), limit: None, used: None, message, hint }
    }

    /// Whether `allow.net` lists the host for this port.
    pub fn check_host(&self, host: &NetHost, port: u16) -> Result<(), Violation> {
        if self.rules.iter().any(|r| r.allows(host, port)) {
            return Ok(());
        }
        Err(self.refusal(format!("`{}` is not in allow.net", authority(host, port))))
    }

    /// An address that an allowed name stands for: a public one, or one that is listed itself. DNS is
    /// not under the user's control, so a listed name must not open what runs on this machine or
    /// in its network.
    fn check_address(&self, host: &NetHost, address: SocketAddr) -> Result<(), Violation> {
        let ip = address.ip().to_canonical();
        let listed = || self.rules.iter().any(|r| r.allows(&NetHost::Ip(ip), address.port()));
        if is_public(ip) || listed() {
            return Ok(());
        }
        Err(self.refusal(format!(
            "`{}` resolves to {ip}, which is not a public address and is not in allow.net itself",
            authority(host, address.port())
        )))
    }

    /// The addresses of a host that [`Net::check_host`] let through, all of them checked. Connect to
    /// these and never to the name again: it could stand for something else by then.
    pub fn resolve(
        &self,
        host: &NetHost,
        port: u16,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Vec<SocketAddr>, NetError> {
        let mut addresses: Vec<SocketAddr> = match host {
            NetHost::Ip(ip) => vec![SocketAddr::new(*ip, port)],
            NetHost::Name(name) => self.lookups.ask(name, port, stopped)?,
        };
        if addresses.is_empty() {
            return Err(NetError::Failed(format!("`{host}` has no address")));
        }
        for address in &addresses {
            self.check_address(host, *address).map_err(NetError::Refused)?;
        }
        addresses.truncate(MAX_ADDRESSES);
        Ok(addresses)
    }

    /// Resolves, checks and connects.
    pub fn connect(
        &self,
        host: &NetHost,
        port: u16,
        stopped: &dyn Fn() -> bool,
    ) -> Result<TcpStream, NetError> {
        let addresses = self.resolve(host, port, stopped)?;
        in_background(stopped, move || {
            let until = Instant::now() + CONNECT_TIMEOUT;
            let mut last = io::Error::from(io::ErrorKind::TimedOut);
            for address in addresses {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                match TcpStream::connect_timeout(&address, left) {
                    Ok(stream) => return Ok(stream),
                    Err(e) => last = e,
                }
            }
            Err(last)
        })?
        .map_err(|e| NetError::Failed(format!("cannot connect to `{}`: {e}", authority(host, port))))
    }

    /// Whether `text` holds one of ader's credentials, as it is, percent-encoded or as the Base64 of
    /// an `authorization: Basic` header.
    pub fn has_credential(&self, text: &str) -> bool {
        let hit = |t: &str| self.redactor.contains_secret(t);
        hit(text)
            || (text.contains('%') && hit(&percent_decode_str(text).decode_utf8_lossy()))
            || text
                .split_ascii_whitespace()
                .any(|word| base64(word).is_some_and(|raw| hit(&String::from_utf8_lossy(&raw))))
    }

    pub fn redactor(&self) -> &Redactor {
        &self.redactor
    }
}

pub fn credential_refusal(host: &NetHost, port: u16) -> Violation {
    Violation {
        kind: ViolationKind::Policy,
        rule: "credential".into(),
        limit: None,
        used: None,
        message: format!(
            "the request to `{}` contains one of ader's credentials and was not sent",
            authority(host, port)
        ),
        hint: "Keys from ader's environment never leave it. Send the request without the key.".into(),
    }
}

/// `host:port`, as an `allow.net` entry spells it.
pub fn authority(host: &NetHost, port: u16) -> String {
    format!("{host}:{port}")
}

/// Runs `work` on a thread of its own and waits for it until `stopped` says so. The thread is then left
/// alone: a system call that connects cannot be interrupted. It ends by itself, and what
/// it opened is closed unused.
pub fn in_background<T: Send + 'static>(
    stopped: &dyn Fn() -> bool,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, NetError> {
    let (tx, rx) = mpsc::sync_channel(1);
    let failed = |e: String| NetError::Failed(format!("cannot start a network thread: {e}"));
    thread::Builder::new()
        .name("ader-net".into())
        .spawn(move || {
            let _ = tx.send(work());
        })
        .map_err(|e| failed(e.to_string()))?;
    loop {
        if stopped() {
            return Err(NetError::Stopped);
        }
        match rx.recv_timeout(STOP_POLL) {
            Ok(result) => return Ok(result),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err(failed("it ended early".into())),
        }
    }
}

/// Whether an address belongs to the public internet: everything that is not reserved for this
/// machine, a private or shared network, a link, multicast or documentation (IANA's special-purpose
/// registries). An IPv6 form that carries an IPv4 address is what that address is.
fn is_public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    const RESERVED: [([u8; 4], u32); 15] = [
        ([0, 0, 0, 0], 8),
        ([10, 0, 0, 0], 8),
        ([100, 64, 0, 0], 10),
        ([127, 0, 0, 0], 8),
        ([169, 254, 0, 0], 16),
        ([172, 16, 0, 0], 12),
        ([192, 0, 0, 0], 24),
        ([192, 0, 2, 0], 24),
        ([192, 88, 99, 0], 24),
        ([192, 168, 0, 0], 16),
        ([198, 18, 0, 0], 15),
        ([198, 51, 100, 0], 24),
        ([203, 0, 113, 0], 24),
        ([224, 0, 0, 0], 4),
        ([240, 0, 0, 0], 4),
    ];
    let bits = u32::from(ip);
    !RESERVED.iter().any(|(net, len)| (bits ^ u32::from_be_bytes(*net)) >> (32 - len) == 0)
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    let embedded = |high: u16, low: u16| {
        let ([a, b], [c, d]) = (high.to_be_bytes(), low.to_be_bytes());
        is_public_v4(Ipv4Addr::new(a, b, c, d))
    };
    match s {
        // NAT64 and 6to4 lead to the IPv4 address they carry.
        [0x64, 0xff9b, 0, 0, 0, 0, high, low] => embedded(high, low),
        [0x2002, high, low, ..] => embedded(high, low),
        // Protocol assignments (Teredo among them) and documentation.
        [0x2001, 0..=0x1ff, ..] | [0x2001, 0xdb8, ..] | [0x3fff, 0..=0xfff, ..] => false,
        // Nothing else outside 2000::/3 is assigned to the public internet.
        [first, ..] => first & 0xe000 == 0x2000,
    }
}

/// Standard Base64 with or without padding; `None` when `text` is not that.
fn base64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut bits, mut held) = (0u32, 0u32);
    for b in text.trim_end_matches('=').bytes() {
        let value = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(value);
        held += 6;
        if held >= 8 {
            held -= 8;
            out.push(((bits >> held) & 0xff) as u8);
        }
    }
    Some(out)
}

/// One connection, for the audit log: never a path, a query, a header or a body.
#[derive(Debug, Clone)]
pub struct Record {
    /// `net.fetch` or `exec`.
    pub via: &'static str,
    pub method: String,
    pub host: String,
    pub port: u16,
    /// The HTTP status of the answer; for `CONNECT`, of the proxy's own.
    pub status: Option<u16>,
    /// Payload: bodies, or all bytes through a tunnel.
    pub sent: u64,
    pub received: u64,
    pub error: Option<HostError>,
    pub started: Instant,
}

impl Record {
    pub fn new(via: &'static str, method: &str, host: &NetHost, port: u16) -> Self {
        Self {
            via,
            method: method.to_owned(),
            host: host.to_string(),
            port,
            status: None,
            sent: 0,
            received: 0,
            error: None,
            started: Instant::now(),
        }
    }

    /// Writes the line, with the outcome of the connection.
    pub fn write(self, pipeline: &Pipeline) {
        let args = json!({
            "via": self.via,
            "method": self.method,
            "host": self.host,
            "port": self.port,
            "status": self.status,
            "sent_bytes": self.sent,
            "received_bytes": self.received,
        });
        let outcome = self.error.map_or(Ok(Value::Null), Err);
        pipeline.record(RECORD, args, &outcome, self.started);
    }
}

/// What a request goes to: an `http` or `https` URL in one spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub https: bool,
    pub host: NetHost,
    pub port: u16,
    /// Path and query, percent-encoded; starts with `/`.
    pub path: String,
}

/// What a URL may not hold in a path or query without being percent-encoded.
const ENCODED: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'<')
    .add(b'>')
    .add(b'\\')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}://{}{}", if self.https { "https" } else { "http" }, self.host_header(), self.path)
    }
}

impl Target {
    /// Strict: what two readers could understand differently (user names, backslashes, control
    /// characters, an unusual host) is an error, so the host that was checked is the host that is asked.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let (scheme, rest) = raw
            .split_once("://")
            .ok_or("the URL must be absolute: `https://host/path` or `http://host/path`")?;
        let https = match scheme.to_ascii_lowercase().as_str() {
            "https" => true,
            "http" => false,
            _ => return Err("only http and https URLs are supported".into()),
        };
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, rest) = rest.split_at(end);
        if authority.contains('@') {
            return Err("a user name in the URL is not supported; send an `authorization` header".into());
        }
        let (host, port) = split_authority(authority)?;
        Ok(Self { https, host, port: port.unwrap_or(if https { 443 } else { 80 }), path: encode(rest)? })
    }

    /// `location` as a browser reads it on this page.
    pub fn join(&self, location: &str) -> Result<Self, String> {
        let first = location.find([':', '/', '?', '#']).filter(|at| location[*at..].starts_with(':'));
        if first.is_some() {
            return Self::parse(location);
        }
        if location.starts_with("//") {
            return Self::parse(&format!("{}:{location}", if self.https { "https" } else { "http" }));
        }
        let (path, query) =
            self.path.split_once('?').map_or((self.path.as_str(), None), |(p, q)| (p, Some(q)));
        let reference = location.split('#').next().unwrap_or_default();
        let joined = if reference.is_empty() {
            query.map_or_else(|| path.to_owned(), |q| format!("{path}?{q}"))
        } else if reference.starts_with('/') {
            reference.to_owned()
        } else if reference.starts_with('?') {
            format!("{path}{reference}")
        } else {
            format!("{}/{reference}", path.rsplit_once('/').map_or("", |(dir, _)| dir))
        };
        Ok(Self { path: encode(&joined)?, ..self.clone() })
    }

    /// The `Host` header: without the port where it is the scheme's own.
    pub fn host_header(&self) -> String {
        if self.port == if self.https { 443 } else { 80 } {
            self.host.to_string()
        } else {
            authority(&self.host, self.port)
        }
    }

    pub fn same_origin(&self, other: &Self) -> bool {
        (self.https, &self.host, self.port) == (other.https, &other.host, other.port)
    }
}

/// `host`, `host:port`, `[v6]` or `[v6]:port`.
pub fn split_authority(raw: &str) -> Result<(NetHost, Option<u16>), String> {
    let host_end = if raw.starts_with('[') {
        raw.find(']').map(|at| at + 1).ok_or("the IPv6 address has no closing bracket")?
    } else {
        raw.find(':').unwrap_or(raw.len())
    };
    let (host, port) = raw.split_at(host_end);
    let port = match port.strip_prefix(':') {
        Some(port) => Some(parse_port(port)?),
        None if port.is_empty() => None,
        None => return Err(format!("`{raw}` is not a host with a port")),
    };
    Ok((NetHost::parse(host)?, port))
}

/// Path and query of a URL in the form a request line takes, without the fragment and with `.` and
/// `..` resolved.
fn encode(raw: &str) -> Result<String, String> {
    if raw.chars().any(|c| c.is_control() || c.is_whitespace() || c == '\\') {
        return Err("the URL holds a control character, a space or a backslash; percent-encode it".into());
    }
    let raw = raw.split('#').next().unwrap_or_default();
    let (path, query) = raw.split_once('?').map_or((raw, None), |(p, q)| (p, Some(q)));
    let mut segments: Vec<&str> = Vec::new();
    let mut parts = path.strip_prefix('/').unwrap_or(path).split('/').peekable();
    while let Some(part) = parts.next() {
        let dots = part.replace("%2e", ".").replace("%2E", ".");
        match dots.as_str() {
            "." | ".." => {
                if dots == ".." {
                    segments.pop();
                }
                if parts.peek().is_none() {
                    segments.push("");
                }
            }
            _ => segments.push(part),
        }
    }
    let mut out = format!("/{}", utf8_percent_encode(&segments.join("/"), ENCODED));
    if let Some(query) = query {
        out.push('?');
        out.extend(utf8_percent_encode(query, ENCODED));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(url: &str) -> String {
        Target::parse(url).map_or_else(|e| format!("error: {e}"), |t| t.to_string())
    }

    #[test]
    fn a_url_has_one_spelling_and_an_unclear_one_is_an_error() {
        for (raw, want) in [
            ("https://Example.COM.", "https://example.com/"),
            ("HTTP://example.com:80?q=1#frag", "http://example.com/?q=1"),
            ("https://example.com:80/a", "https://example.com:80/a"),
            ("https://example.com/a/./b/../c?x=../y", "https://example.com/a/c?x=../y"),
            ("https://example.com/a/%2e%2E/../b/..", "https://example.com/"),
            ("https://example.com/ü|{a}", "https://example.com/%C3%BC%7C%7Ba%7D"),
            ("https://example.com/a%2Fb%zz", "https://example.com/a%2Fb%zz"),
            ("http://[::1]:8080/x", "http://[::1]:8080/x"),
            ("http://[::ffff:127.0.0.1]/", "http://127.0.0.1/"),
        ] {
            assert_eq!(target(raw), want, "{raw}");
        }
        for raw in [
            "example.com",
            "//example.com/",
            "ftp://example.com/",
            "file:///etc/passwd",
            "https:/example.com",
            "https:///path",
            "https://user@example.com/",
            "https://good.com:pw@evil.com/",
            "https://good.com\\@evil.com/",
            "https://good.com\\.evil.com/",
            "https://exa%6dple.com/",
            "https://example.com:/",
            "https://example.com:0/",
            "https://example.com:99999/",
            "https://example.com:443:80/",
            "https://[::1]evil.com/",
            "https://::1/",
            "https://2130706433/",
            "https://0x7f.1/",
            "https://exam ple.com/",
            "https://example.com/a b",
            "https://example.com/a\r\nHost: evil",
        ] {
            assert!(target(raw).starts_with("error: "), "{raw}: {}", target(raw));
        }
    }

    #[test]
    fn a_location_is_resolved_against_the_page() {
        let page = Target::parse("http://example.com:81/a/b?q=1").unwrap();
        for (location, want) in [
            ("https://other.example/x", "https://other.example/x"),
            ("//other.example/x", "http://other.example/x"),
            ("/x?y", "http://example.com:81/x?y"),
            ("c", "http://example.com:81/a/c"),
            ("../c", "http://example.com:81/c"),
            ("?r=2", "http://example.com:81/a/b?r=2"),
            ("#top", "http://example.com:81/a/b?q=1"),
            ("", "http://example.com:81/a/b?q=1"),
            ("c?u=http://z/", "http://example.com:81/a/c?u=http://z/"),
        ] {
            assert_eq!(page.join(location).unwrap().to_string(), want, "{location}");
        }
        for location in ["file:///etc/passwd", "javascript:alert(1)", "https://u:p@example.com/", "http:x"] {
            assert!(page.join(location).is_err(), "{location}");
        }
    }

    #[test]
    fn only_addresses_of_the_public_internet_are_public() {
        for ip in
            ["1.1.1.1", "172.32.0.1", "100.128.0.1", "2606:4700::1111", "64:ff9b::808:808", "2002:808:808::1"]
        {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "127.0.0.1",
            "127.9.9.9",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "198.19.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::7f00:1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "64:ff9b::7f00:1",
            "64:ff9b:1::1",
            "2002:a00:1::1",
            "2001::1",
            "2001:db8::1",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn a_credential_is_found_behind_the_usual_encodings() {
        let net = Net::new(&[], Redactor::new(["sk-key/0123456789abc".to_owned()]));
        for text in [
            "https://h/?k=sk-key/0123456789abc",
            "/?k=sk-key%2F0123456789abc",
            "/?k=%73k-key%2f0123456789abc",
            "Basic dXNlcjpzay1rZXkvMDEyMzQ1Njc4OWFiYw==",
            "Bearer sk-key/0123456789abc",
        ] {
            assert!(net.has_credential(text), "{text}");
        }
        assert!(!net.has_credential("Basic dXNlcjpvdGhlcg=="));
        assert!(!net.has_credential("sk-key/0123456789ab"));
    }
}
