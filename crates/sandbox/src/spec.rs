//! The job description the supervisor and the helper read from a file. A file, not argv: the
//! grant lists can be long and argv has a size limit.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    /// Landlock and seccomp applied by the helper to itself, then `exec`.
    Landlock,
    /// bubblewrap builds the namespaces, the helper inside applies seccomp and `exec`s.
    Bwrap,
}

impl Backend {
    pub fn name(self) -> &'static str {
        match self {
            Self::Landlock => "landlock",
            Self::Bwrap => "bwrap",
        }
    }
}

/// What the program may do on the network. Only `None` exists; the proxy-only mode of
/// draht-dev/ader#14 becomes a second variant: Landlock then allows `ConnectTcp` to the proxy
/// port alone and seccomp lets `AF_INET` sockets through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Net {
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Spec {
    pub backend: Backend,
    /// bubblewrap executable, set for [`Backend::Bwrap`].
    pub bwrap: Option<PathBuf>,
    pub program: PathBuf,
    pub argv0: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// The whole environment of the program; nothing else is inherited.
    pub env: Vec<(String, String)>,
    /// Readable and executable, with everything below. Added to [`crate::SYSTEM_READ`].
    pub read: Vec<PathBuf>,
    /// Readable, writable and executable, with everything below. Files and directories the
    /// caller wants protected are simply not listed here; see `docs/sandbox.md`.
    pub write: Vec<PathBuf>,
    pub net: Net,
}
