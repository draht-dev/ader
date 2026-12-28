//! Stand-in for `leftovers` where a directory cannot be opened with `O_PATH`, as on macOS. There is no Landlock either, so
//! no program runs that could plant something.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::paths::Sandbox;
use crate::sandbox::Planted;

pub fn remove_planted(_sb: &Sandbox, _roots: &[PathBuf], _before: &BTreeSet<PathBuf>) -> Planted {
    Planted { incomplete: Some("this system has no Landlock".to_owned()), ..Planted::default() }
}

pub fn remove_tree(path: &Path) -> io::Result<()> {
    fs::remove_dir_all(path)
}
