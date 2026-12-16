//! Stand-in for `reopen` where its safety properties cannot be had. The Linux version opens
//! directories with `O_PATH`, which needs no permission on the directory itself, and changes the
//! mode through `/proc/self/fd`, so no path can be swapped in between. Neither exists on macOS:
//! a directory whose owner bits are missing cannot be opened by descriptor, and changing its mode
//! by path could follow a symlink planted in the meantime.
//!
//! So nothing is opened up and nothing is changed. The caller's search then meets the closed
//! directory and fails with its own error, which is the documented outcome for whatever this
//! cannot open: a typed failure, not a partial listing.

use std::path::PathBuf;

/// Nothing is ever recorded here; the type exists to match the Linux signature.
pub struct Closed;

pub fn open_up(_roots: &[PathBuf], _budget: usize) -> Vec<Closed> {
    Vec::new()
}

pub fn close_again(_closed: Vec<Closed>) {}
