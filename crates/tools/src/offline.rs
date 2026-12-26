//! A program in the sandbox has no network, unless `allow.net` lists hosts and it is one of `exec`. Under bubblewrap it
//! has one that holds nothing but itself, under Landlock it does not even get a socket. How it shows that it wanted
//! more, and what to say then.

use crate::sandbox::SandboxRuntime;
use crate::service::{Launcher, ServiceProgram};

/// What programs print, in lower case, when a lookup fails or no network can be reached. They count as whole words, not
/// as part of one like `FileNotFoundError`. "Failed to connect" is not among them: a program says that of a server on
/// this machine, too.
const SIGNS: [&str; 11] = [
    "eai_again",
    "enotfound",
    "could not resolve host",
    "unable to resolve host",
    "temporary failure in name resolution",
    "name or service not known",
    "dial tcp: lookup",
    "socket: operation not permitted",
    "network is unreachable",
    "enetunreach",
    // pnpm keeps the reason to itself.
    "meta_fetch_fail",
];

const HINT: &str = "Programs have no network here. Only the user can open single hosts, with `net` under \
                    [allow] in the global ader.toml: work with what is installed, or say what is missing.";

/// What programs print, in lower case, when they are refused a socket under Landlock: Node, its `fetch`, Bun, its
/// `fetch`, Go, wget and Rust in two ways. Python has a line of its own. An address is not always there.
const NO_SOCKET: [&str; 9] = [
    "listen eperm",
    "connect eperm",
    "aggregateerror [eperm]",
    "operation not permitted, listen",
    "eperm: was there a typo in the url",
    "socket: operation not permitted",
    "... failed: operation not permitted",
    "code: 1, kind: permissiondenied",
    "operation not permitted (os error 1)",
];

const SOCKET_HINT: &str = "Under the native sandbox programs get no network sockets, so tests that start a local server \
                           fail. That is no fault of the project. They work with bubblewrap, which only the user can \
                           set up: tell them.";

/// The same when nobody listens where they connect to. Bun and curl say it of every connection that failed, so the
/// address counts: Bun has it in the next line.
const NOBODY_LISTENS: [&str; 5] = [
    "econnrefused",
    "connection refused",
    "connectionrefused",
    "unable to connect. is the computer able",
    "connect to server",
];
/// Python and Rust name no address, but the number of the error. In a network of its own a program only gets it from
/// itself.
const REFUSED: [&str; 3] = [
    "[errno 111] connection refused",
    "code: 111, kind: connectionrefused",
    "connection refused (os error 111)",
];

const LOOPBACK_HINT: &str =
    "On 127.0.0.1 a program reaches only servers that the same call started, not those of this \
                             machine or of an earlier call. Start the server and what uses it in one call.";

/// Names of the variables that are 0 for a program without a network. npm, and pnpm up to 10, read the first one and
/// pnpm 11 the second. Without them they ask again after 10 s and after 60 s, longer than most calls may take, and npm
/// says nothing until then.
pub fn no_retries() -> [String; 2] {
    ["npm", "pnpm"].map(|manager| format!("{manager}_config_fetch_retries"))
}

/// Whether `text`, a line or more of a program's output, shows that it missed the network.
pub fn misses_network(text: &str) -> bool {
    let text = text.to_lowercase();
    let part = char::is_alphanumeric;
    let alone = |at: usize, end: usize| !text[..at].ends_with(part) && !text[end..].starts_with(part);
    SIGNS.iter().any(|sign| text.match_indices(sign).any(|(at, _)| alone(at, at + sign.len())))
}

/// Whether `text`, in lower case, shows that a socket was refused. Go asks for one to look a name up, too: that is a
/// missing network.
fn lacks_socket(text: &str) -> bool {
    text.lines().any(|line| {
        line.ends_with("permissionerror: [errno 1] operation not permitted")
            || NO_SOCKET.iter().any(|sign| line.contains(sign)) && !line.contains("dial tcp: lookup")
    })
}

/// Whether `text`, in lower case, shows a connection to this machine that nobody took.
fn finds_nobody(text: &str) -> bool {
    let has = |line: &str, signs: &[&str]| signs.iter().any(|sign| line.contains(sign));
    // Not the end of another address.
    let v6 = |line: &str| {
        line.match_indices("::1")
            .any(|(at, _)| !line[..at].ends_with(|c: char| c.is_alphanumeric() || c == ':'))
    };
    let here = |line: &str| has(line, &["127.0.0.1", "localhost"]) || v6(line);
    text.lines().zip(text.lines().skip(1).chain([""])).any(|(line, next)| {
        // ader's proxy says it of a host in `allow.net`.
        !line.contains("cannot connect to `")
            && (has(line, &REFUSED) || has(line, &NOBODY_LISTENS) && (here(line) || here(next)))
    })
}

/// For a program of `exec` that failed or was stopped, from what it printed: at most one hint. `native`: it ran under
/// Landlock. `proxy`: it had the hosts of `allow.net`.
pub fn hint(output: [&[u8]; 2], native: bool, proxy: bool) -> Option<String> {
    let output = output.map(|text| String::from_utf8_lossy(text).to_lowercase());
    let shows = |sign: fn(&str) -> bool| output.iter().any(|text| sign(text));
    let hint = if native && (shows(lacks_socket) || shows(finds_nobody)) {
        SOCKET_HINT
    } else if !proxy && shows(misses_network) {
        HINT
    } else if !native && shows(finds_nobody) {
        LOOPBACK_HINT
    } else {
        return None;
    };
    Some(hint.to_owned())
}

impl Launcher {
    /// Whether `program` runs in the sandbox, where it never has a network: `allow.net` is for `exec`.
    pub fn is_offline(&self, program: &ServiceProgram) -> bool {
        let outside = program.global && !program.sandbox;
        !outside && !SandboxRuntime::is_off(&self.confinement)
    }
}
