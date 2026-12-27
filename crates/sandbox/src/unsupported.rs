//! Stand-ins for systems without a sandbox backend.

use std::path::{Path, PathBuf};

const WHY: &str = "OS sandboxing is implemented for Linux only";

pub fn detect_landlock(_helper: &Path) -> Result<(), String> {
    Err(WHY.into())
}

pub fn detect_bwrap(_helper: &Path, _bwrap: &Path, _stage_root: &Path) -> Result<(), String> {
    Err(WHY.into())
}

pub fn validate_bwrap(_path: &Path, _project_root: &Path) -> Result<PathBuf, String> {
    Err(WHY.into())
}

pub fn find_bwrap(_configured: Option<&Path>, _project_root: &Path) -> Result<PathBuf, String> {
    Err(WHY.into())
}

/// No backend, so there is never one.
#[derive(Debug)]
pub struct Handoff(std::convert::Infallible);

impl Handoff {
    pub fn bind(_dir: &Path) -> std::io::Result<Self> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, WHY))
    }

    pub fn path(&self) -> &Path {
        match self.0 {}
    }

    pub fn receive(self) -> std::io::Result<std::net::TcpListener> {
        match self.0 {}
    }
}

impl std::os::fd::AsFd for Handoff {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        match self.0 {}
    }
}
