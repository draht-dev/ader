//! How a program that may use the network gets to the one thing it can reach: ader's proxy.
//!
//! The program runs in a network namespace of its own, which has nothing but a loopback
//! interface. Before it starts, the helper inside the sandbox opens a listening socket there and
//! passes it out over a UNIX socket ([`Handoff`]). ader accepts on that listener: whoever
//! connects to it is in the namespace, so it is a program of this call, and there is no other
//! way out. Nothing has to run inside the sandbox to relay the bytes.

use std::fs::File;
use std::io::{self, IoSlice, IoSliceMut, Read, Write};
use std::mem::MaybeUninit;
use std::net::TcpListener;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::net::{
    recvmsg, sendmsg, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags,
};

use crate::PROXY_ADDR;

/// Where the helper finds the UNIX socket inside the sandbox.
pub(crate) const HANDOFF_INSIDE: &str = "/run/ader-net.sock";
const SOCKET_NAME: &str = "net.sock";
/// How long the helper waits for ader to take the listener, and ader for the helper to send it once
/// connected. Both answer at once.
const PATIENCE: Duration = Duration::from_secs(10);

/// ader's end: a UNIX socket in the call's private directory, for exactly one connection.
#[derive(Debug)]
pub struct Handoff {
    listener: UnixListener,
    path: PathBuf,
}

impl Handoff {
    /// `dir` is private to the user (0700).
    pub fn bind(dir: &Path) -> io::Result<Self> {
        // Through the open directory: the path of a UNIX socket is at most 107 bytes long.
        let open = File::open(dir)?;
        let short = format!("/proc/self/fd/{}/{SOCKET_NAME}", open.as_raw_fd());
        Ok(Self { listener: UnixListener::bind(short)?, path: dir.join(SOCKET_NAME) })
    }

    /// The socket's path, for [`crate::Net::Proxy`].
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Takes the listener from the helper. Call it when the socket is readable. The UNIX socket is
    /// closed before the helper goes on, so the program it then starts finds nobody behind it.
    pub fn receive(self) -> io::Result<TcpListener> {
        let (mut stream, _) = self.listener.accept()?;
        stream.set_read_timeout(Some(PATIENCE))?;
        let mut byte = [0u8];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        recvmsg(&stream, &mut [IoSliceMut::new(&mut byte)], &mut control, RecvFlags::CMSG_CLOEXEC)?;
        let received: Option<OwnedFd> = control.drain().find_map(|message| match message {
            RecvAncillaryMessage::ScmRights(mut fds) => fds.next(),
            _ => None,
        });
        let listener = received.map(TcpListener::from).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "the sandbox helper sent no listening socket")
        })?;
        if listener.local_addr()?.to_string() != PROXY_ADDR {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the sandbox helper sent another socket than the proxy's",
            ));
        }
        drop(self.listener);
        let _ = std::fs::remove_file(&self.path);
        stream.write_all(&byte)?;
        Ok(listener)
    }
}

impl AsFd for Handoff {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.listener.as_fd()
    }
}

/// The helper's end, inside the sandbox and before its own confinement: listens on [`PROXY_ADDR`]
/// of the private network namespace, passes the socket to ader and waits until ader has it.
pub(crate) fn hand_over() -> Result<(), String> {
    let step =
        |what: &'static str| move |e: io::Error| format!("cannot set up the network proxy: {what}: {e}");
    let listener = TcpListener::bind(PROXY_ADDR).map_err(step("listening in the sandbox"))?;
    let mut stream = UnixStream::connect(HANDOFF_INSIDE).map_err(step("reaching ader"))?;
    stream.set_read_timeout(Some(PATIENCE)).map_err(step("reaching ader"))?;
    let fds = [listener.as_fd()];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    control.push(SendAncillaryMessage::ScmRights(&fds));
    sendmsg(&stream, &[IoSlice::new(b"L")], &mut control, SendFlags::NOSIGNAL)
        .map_err(|e| step("passing the socket")(e.into()))?;
    let mut taken = [0u8];
    stream.read_exact(&mut taken).map_err(step("ader did not take the socket"))
}
