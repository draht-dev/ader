//! A program in the sandbox has no network, unless `allow.net` lists hosts and it is one of `exec`. How it shows that
//! it wanted one, and what to say then.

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

/// For a program of `exec` that had no network and failed or was stopped, from what it printed.
pub fn hint(output: [&[u8]; 2]) -> Option<String> {
    output.iter().any(|text| misses_network(&String::from_utf8_lossy(text))).then(|| HINT.to_owned())
}

impl Launcher {
    /// Whether `program` runs in the sandbox, where it never has a network: `allow.net` is for `exec`.
    pub fn is_offline(&self, program: &ServiceProgram) -> bool {
        let outside = program.global && !program.sandbox;
        !outside && !SandboxRuntime::is_off(&self.confinement)
    }
}
