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
