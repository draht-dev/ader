//! The job description the supervisor and the helper read from a file. A file, not argv: the
//! grant lists can be long and argv has a size limit.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    /// Landlock and seccomp applied by the helper to itself, then `exec`.
    Landlock,
    /// bubblewrap with the write roots as overlays (staging), seccomp applied by the helper
    /// inside it.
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

/// What the program may reach on the network (draht-dev/ader#14). Under bubblewrap it has TCP either way, in a
/// network namespace of its own that nothing leads out of (draht-dev/ader#78).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Net {
    /// Nothing but what it started itself. Under Landlock, which shares the machine's network, not even that: it
    /// gets no network socket.
    None,
    /// Also ader's proxy, at [`crate::PROXY_ADDR`] of its own network. Bubblewrap only: Landlock can limit the
    /// port of a connection but not its host, so without a namespace a program could connect to that port of any
    /// machine.
    Proxy {
        /// The UNIX socket ([`crate::Handoff`]) that takes the proxy's listener out of the namespace.
        handoff: Os,
    },
}

/// A file name or path as bytes (hex in JSON): Unix names need not be UTF-8, and a name that
/// cannot be written to the job must not make `exec` fail or be silently left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Os(String);

impl Os {
    pub fn new(value: impl AsRef<OsStr>) -> Self {
        let mut hex = String::new();
        for byte in value.as_ref().as_bytes() {
            hex.push_str(&format!("{byte:02x}"));
        }
        Self(hex)
    }

    pub fn to_os_string(&self) -> OsString {
        let bytes = (0..self.0.len() / 2)
            .filter_map(|i| u8::from_str_radix(self.0.get(2 * i..2 * i + 2)?, 16).ok())
            .collect();
        OsString::from_vec(bytes)
    }

    pub fn to_path(&self) -> PathBuf {
        PathBuf::from(self.to_os_string())
    }
}

impl From<&Path> for Os {
    fn from(path: &Path) -> Self {
        Self::new(path)
    }
}

/// A directory that the program sees with writes going to `upper` (bubblewrap overlay).
/// `upper` and `work` are on one file system outside the directory itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Overlay {
    pub dest: Os,
    /// A directory whose entries the program sees instead of those in `dest`.
    #[serde(default)]
    pub cover: Option<Os>,
    pub upper: Os,
    pub work: Os,
}

/// A directory together with what an [`Overlay`] left in `upper`, for reading only.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct View {
    pub dest: Os,
    pub upper: Os,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Spec {
    pub backend: Backend,
    /// bubblewrap executable, set for [`Backend::Bwrap`]. Already validated by the caller.
    pub bwrap: Option<Os>,
    pub program: Os,
    pub argv0: String,
    pub args: Vec<String>,
    pub cwd: Os,
    /// The whole environment of the program; nothing else is inherited.
    pub env: Vec<(Os, Os)>,
    /// Readable and executable, with everything below. Added to [`crate::SYSTEM_READ`].
    pub read: Vec<Os>,
    /// Bubblewrap backend: links that lead to something in `read`, each with an absolute target.
    #[serde(default)]
    pub links: Vec<(Os, Os)>,
    /// Native backend: written to (create, change, remove) with everything below, but not
    /// readable unless also listed in `read`. Protected paths are simply not listed.
    /// Bubblewrap backend: written to in place, but for what is in `read_only`. Only for ader's own programs.
    pub write: Vec<Os>,
    /// Native backend: device and inode of the directories in `write`. No other one is given to the program.
    #[serde(default)]
    pub write_dirs: HashSet<(u64, u64)>,
    /// Bubblewrap backend: directories whose changes are staged.
    pub overlays: Vec<Overlay>,
    /// Bubblewrap backend: directories shown as a program left them.
    #[serde(default)]
    pub views: Vec<View>,
    /// Bubblewrap backend: paths that stay read-only inside an overlay.
    pub read_only: Vec<Os>,
    /// Files and directories that the program must not see although they are in one of the others, each with what
    /// bubblewrap shows in its place. Landlock leaves them out of what it grants. None of them is a link or in another.
    #[serde(default)]
    pub hidden: Vec<(Os, Os)>,
    /// Readable and writable private directory of this call, outside the project.
    pub scratch: Os,
    pub net: Net,
    /// Native backend: act as if the kernel enforced at most this Landlock ABI. Only restricts
    /// further (UNIX sockets are refused below ABI 9); tests use it to take the path older kernels
    /// take, since a kernel cannot be downgraded.
    #[serde(default)]
    pub landlock_abi_cap: Option<u8>,
}
