//! `[allow] net`: which hosts `net.fetch` and the programs of `exec` may reach (draht-dev/ader#14).
//!
//! A host has one spelling here: [`NetHost::parse`] normalizes case, the trailing dot and
//! internationalized names, once, and both the rules and the hosts they are compared with go
//! through it. What was compared is then what is looked up and connected to.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use toml_edit::Item;
use unicode_normalization::char::is_combining_mark;
use unicode_normalization::UnicodeNormalization;

use crate::{ConfigError, Source};

/// The ports an entry without `:port` allows.
pub const DEFAULT_PORTS: [u16; 2] = [443, 80];

const MAX_LABEL: usize = 63;
const MAX_NAME: usize = 253;

/// A host in its one normalized spelling.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NetHost {
    /// Lower-case ASCII (`xn--` for internationalized labels), without a trailing dot.
    Name(String),
    /// An IPv4 address is never spelled as an IPv4-mapped IPv6 one.
    Ip(IpAddr),
}

impl NetHost {
    /// Reads a host as it stands in a URL: a name, a dotted IPv4 address or an IPv6 address in
    /// brackets. The other spellings of an IPv4 address that the system's resolver would accept
    /// (`127.1`, `0x7f000001`, `2130706433`) are errors, not names.
    pub fn parse(raw: &str) -> Result<Self, String> {
        if let Some(inner) = raw.strip_prefix('[') {
            let ip = inner.strip_suffix(']').and_then(|s| s.parse::<Ipv6Addr>().ok());
            return ip
                .map(|ip| Self::Ip(IpAddr::V6(ip).to_canonical()))
                .ok_or_else(|| "is not an IPv6 address in brackets".to_owned());
        }
        let name = normalize_name(raw)?;
        let last = name.rsplit('.').next().unwrap_or_default();
        let hex = last.strip_prefix("0x").is_some_and(|h| h.bytes().all(|b| b.is_ascii_hexdigit()));
        if hex || last.bytes().all(|b| b.is_ascii_digit()) {
            return name
                .parse::<Ipv4Addr>()
                .map(|ip| Self::Ip(IpAddr::V4(ip)))
                .map_err(|_| "is not an IPv4 address in its usual form (four decimal numbers)".to_owned());
        }
        Ok(Self::Name(name))
    }
}

/// As in a URL: an IPv6 address is in brackets.
impl fmt::Display for NetHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Name(name) => f.write_str(name),
            Self::Ip(IpAddr::V4(ip)) => write!(f, "{ip}"),
            Self::Ip(IpAddr::V6(ip)) => write!(f, "[{ip}]"),
        }
    }
}

/// Lower case, compatibility forms (full-width letters, ideographic full stops) folded, one
/// trailing dot dropped, every label that is not ASCII in its `xn--` form.
fn normalize_name(raw: &str) -> Result<String, String> {
    let folded: String = raw
        .nfkc()
        .flat_map(char::to_lowercase)
        .nfkc()
        .map(|c| if c == '\u{3002}' { '.' } else { c })
        .collect();
    let folded = folded.strip_suffix('.').unwrap_or(&folded);
    if folded.is_empty() {
        return Err("is empty".to_owned());
    }
    let mut out = String::with_capacity(folded.len());
    for label in folded.split('.') {
        if label.is_empty() {
            return Err("has an empty label (two dots in a row, or one at the start)".to_owned());
        }
        if !out.is_empty() {
            out.push('.');
        }
        let bad = label.chars().find(|c| {
            let ascii = c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
            !(ascii || !c.is_ascii() && (c.is_alphanumeric() || is_combining_mark(*c)))
        });
        if let Some(c) = bad {
            return Err(format!("contains {c:?}, which cannot be part of a host name"));
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err("has a label that starts or ends with \"-\"".to_owned());
        }
        let start = out.len();
        if label.is_ascii() {
            out.push_str(label);
        } else {
            out.push_str("xn--");
            out.push_str(&punycode(label).ok_or_else(|| "is too long".to_owned())?);
        }
        if out.len() - start > MAX_LABEL {
            return Err(format!("has a label of more than {MAX_LABEL} bytes"));
        }
    }
    if out.len() > MAX_NAME {
        return Err(format!("is longer than {MAX_NAME} bytes"));
    }
    Ok(out)
}

/// RFC 3492, section 6.3, with the parameters of section 5. `None` when a number overflows.
fn punycode(label: &str) -> Option<String> {
    const BASE: u32 = 36;
    const T_MIN: u32 = 1;
    const T_MAX: u32 = 26;
    let digit = |d: u32| char::from(if d < 26 { b'a' + d as u8 } else { b'0' + (d - 26) as u8 });
    let chars: Vec<u32> = label.chars().map(u32::from).collect();
    let mut out: String = label.chars().filter(char::is_ascii).collect();
    let basic = u32::try_from(out.len()).ok()?;
    if basic > 0 {
        out.push('-');
    }
    let (mut n, mut delta, mut bias, mut handled) = (128u32, 0u32, 72u32, basic);
    while (handled as usize) < chars.len() {
        let next = chars.iter().copied().filter(|c| *c >= n).min()?;
        delta = delta.checked_add((next - n).checked_mul(handled + 1)?)?;
        n = next;
        for &c in &chars {
            if c < n {
                delta = delta.checked_add(1)?;
            }
            if c != n {
                continue;
            }
            let mut q = delta;
            let mut k = BASE;
            loop {
                let t = k.saturating_sub(bias).clamp(T_MIN, T_MAX);
                if q < t {
                    break;
                }
                out.push(digit(t + (q - t) % (BASE - t)));
                q = (q - t) / (BASE - t);
                k += BASE;
            }
            out.push(digit(q));
            // Bias adaptation, section 6.1.
            let mut d = if handled == basic { delta / 700 } else { delta / 2 };
            d += d / (handled + 1);
            let mut steps = 0;
            while d > ((BASE - T_MIN) * T_MAX) / 2 {
                d /= BASE - T_MIN;
                steps += BASE;
            }
            bias = steps + (BASE - T_MIN + 1) * d / (d + 38);
            delta = 0;
            handled += 1;
        }
        delta = delta.checked_add(1)?;
        n += 1;
    }
    Some(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Pattern {
    Exact(NetHost),
    /// `*.name`: every name below `name`, not `name` itself.
    Below(String),
}

/// One entry of `allow.net`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetRule {
    host: Pattern,
    /// `None`: [`DEFAULT_PORTS`].
    port: Option<u16>,
}

impl NetRule {
    /// `host`, `host:port`, `*.name`, `*.name:port`; the host may be an IP address (IPv6 in
    /// brackets when a port follows). The error completes "entry `x` ...".
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw.contains(['/', '?', '#', '@']) {
            return Err("must be a host name with an optional \":port\", not a URL".to_owned());
        }
        if let Ok(ip) = raw.parse::<Ipv6Addr>() {
            return Ok(Self { host: Pattern::Exact(NetHost::Ip(IpAddr::V6(ip).to_canonical())), port: None });
        }
        // The colons of a bracketed address are not a port separator.
        let after_host = raw.rfind(']').map_or(0, |i| i + 1);
        let (host, port) = match raw[after_host..].rfind(':').map(|i| after_host + i) {
            Some(at) => (&raw[..at], Some(parse_port(&raw[at + 1..])?)),
            None => (raw, None),
        };
        let host = match host.strip_prefix("*.") {
            Some(rest) => match NetHost::parse(rest)? {
                NetHost::Name(name) => Pattern::Below(name),
                NetHost::Ip(_) => return Err("puts a wildcard in front of an IP address".to_owned()),
            },
            None if host.contains('*') => {
                return Err("may use \"*\" only as a leading \"*.\" (all subdomains of a name)".to_owned())
            }
            None => Pattern::Exact(NetHost::parse(host)?),
        };
        Ok(Self { host, port })
    }

    /// Whether the entry is this machine itself.
    pub fn is_loopback(&self) -> bool {
        match &self.host {
            Pattern::Exact(NetHost::Ip(ip)) => ip.is_loopback(),
            Pattern::Exact(NetHost::Name(name)) | Pattern::Below(name) => {
                name == "localhost" || is_below(name, "localhost")
            }
        }
    }

    fn allows_port(&self, port: u16) -> bool {
        self.port.map_or(DEFAULT_PORTS.contains(&port), |p| p == port)
    }

    /// Whether the entry allows a connection to `host` on `port`.
    pub fn allows(&self, host: &NetHost, port: u16) -> bool {
        self.allows_port(port)
            && match (&self.host, host) {
                (Pattern::Exact(own), other) => own == other,
                (Pattern::Below(parent), NetHost::Name(name)) => is_below(name, parent),
                (Pattern::Below(_), NetHost::Ip(_)) => false,
            }
    }

    /// Whether everything `other` allows on `port` is allowed by this entry too.
    fn covers(&self, other: &Pattern, port: u16) -> bool {
        self.allows_port(port)
            && match (&self.host, other) {
                (Pattern::Below(parent), Pattern::Below(name)) => name == parent || is_below(name, parent),
                (Pattern::Exact(_), Pattern::Below(_)) => false,
                (_, Pattern::Exact(host)) => self.allows(host, port),
            }
    }
}

fn is_below(name: &str, parent: &str) -> bool {
    name.strip_suffix(parent).is_some_and(|rest| rest.len() > 1 && rest.ends_with('.'))
}

/// A port as written after a `:`: decimal digits, not 0.
pub fn parse_port(raw: &str) -> Result<u16, String> {
    let digits = !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit());
    raw.parse::<u16>()
        .ok()
        .filter(|port| digits && *port != 0)
        .ok_or_else(|| format!("has the port {raw:?}, which is not a number from 1 to 65535"))
}

impl fmt::Display for NetRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.host {
            Pattern::Exact(host) => write!(f, "{host}")?,
            Pattern::Below(name) => write!(f, "*.{name}")?,
        }
        match self.port {
            Some(port) => write!(f, ":{port}"),
            None => Ok(()),
        }
    }
}

/// Every host and port a project entry allows must be allowed by the global list.
pub(crate) fn hosts_within(global: &[NetRule], project: &[NetRule]) -> Option<String> {
    let covered = |p: &NetRule| {
        let ports = p.port.map_or(DEFAULT_PORTS.to_vec(), |port| vec![port]);
        ports.iter().all(|port| global.iter().any(|g| g.covers(&p.host, *port)))
    };
    let quote = |rules: &mut dyn Iterator<Item = &NetRule>| {
        rules.map(|r| format!("\"{r}\"")).collect::<Vec<_>>().join(", ")
    };
    project.iter().any(|p| !covered(p)).then(|| {
        format!(
            "{} not inside the global list [{}]",
            quote(&mut project.iter().filter(|p| !covered(p))),
            quote(&mut global.iter())
        )
    })
}

impl Source<'_> {
    /// The entries of `allow.net`, each error at its own line.
    pub(crate) fn hosts(&self, item: &Item, field: &str) -> Result<Vec<NetRule>, ConfigError> {
        let array = item.as_array();
        self.strings(item, field)?
            .iter()
            .enumerate()
            .map(|(i, entry)| {
                NetRule::parse(entry).map_err(|reason| {
                    let span = array.and_then(|a| a.get(i)).and_then(|v| v.span());
                    self.error(span, Some(field), format!("host {entry:?} {reason}"))
                })
            })
            .collect()
    }
}
