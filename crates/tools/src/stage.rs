//! Staging: what a sandboxed program changed in the project is not applied by the program but
//! read afterwards from the overlay's upper directory by ader, checked against the complete
//! protected-path policy, and then applied entirely or not at all.
//!
//! The upper directory of an overlay holds exactly the differences to the project: new and
//! changed files and directories, symbolic links, and deletions as whiteouts (a character
//! device 0:0). A directory that replaces an existing one is marked opaque.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{self, File, FileType, Metadata};
use std::io;
use std::os::unix::fs::{symlink, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use rustix::fs::getxattr;

use crate::gitconfig::{self, GitPaths};
use crate::paths::Sandbox;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// A directory that did not exist or replaces something that was not a directory.
    Dir,
    File,
    Symlink(PathBuf),
    /// The path was removed.
    Whiteout,
}

#[derive(Debug, Clone)]
pub struct Change {
    /// The path as the project sees it.
    pub path: PathBuf,
    /// Where the new content is, for files, directories and links.
    pub upper: PathBuf,
    pub kind: Kind,
    /// A directory whose old content is not part of the new one.
    pub opaque: bool,
}

/// Everything a program changed under one overlay, and what ader cannot take over.
#[derive(Debug, Default)]
pub struct Collected {
    pub changes: Vec<Change>,
    /// Entries that cannot be applied faithfully (device files, overlay redirects).
    pub unsupported: Vec<(PathBuf, String)>,
}

fn has_xattr(path: &Path, name: &str) -> bool {
    getxattr(path, name, &mut [0u8; 8]).is_ok()
}

/// Reads the upper directory `upper` of the overlay at `dest`.
pub fn collect(dest: &Path, upper: &Path) -> io::Result<Collected> {
    let mut out = Collected::default();
    walk(dest, upper, Path::new(""), &mut out)?;
    out.changes.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn walk(dest: &Path, upper: &Path, rel: &Path, out: &mut Collected) -> io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(upper.join(rel))?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let rel = rel.join(entry.file_name());
        let (path, source) = (dest.join(&rel), upper.join(&rel));
        let meta = fs::symlink_metadata(&source)?;
        let kind = meta.file_type();
        if kind.is_char_device() && meta.rdev() == 0 {
            out.changes.push(Change { path, upper: source, kind: Kind::Whiteout, opaque: false });
        } else if kind.is_dir() {
            let overlay_xattr = |name: &str| has_xattr(&source, &format!("user.overlay.{name}"));
            if overlay_xattr("redirect") || overlay_xattr("metacopy") {
                out.unsupported.push((path, "a directory renamed or copied up by the overlay".into()));
                continue;
            }
            let opaque = overlay_xattr("opaque");
            let live_dir = fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir());
            if !live_dir || opaque {
                out.changes.push(Change { path, upper: source.clone(), kind: Kind::Dir, opaque });
            }
            walk(dest, upper, &rel, out)?;
        } else if kind.is_file() {
            out.changes.push(Change { path, upper: source, kind: Kind::File, opaque: false });
        } else if kind.is_symlink() {
            let target = fs::read_link(&source)?;
            out.changes.push(Change { path, upper: source, kind: Kind::Symlink(target), opaque: false });
        } else {
            out.unsupported.push((path, describe(kind)));
        }
    }
    Ok(())
}

fn describe(kind: FileType) -> String {
    let what = if kind.is_fifo() {
        "a named pipe"
    } else if kind.is_socket() {
        "a socket"
    } else {
        "a device file"
    };
    what.into()
}

/// The protected-path policy applied to staged changes. Git configuration is read once per
/// directory.
pub struct Policy<'a> {
    sb: &'a Sandbox,
    write_roots: &'a [PathBuf],
    git: RefCell<HashMap<PathBuf, Rc<GitPaths>>>,
}

impl<'a> Policy<'a> {
    pub fn new(sb: &'a Sandbox, write_roots: &'a [PathBuf]) -> Self {
        Self { sb, write_roots, git: RefCell::new(HashMap::new()) }
    }

    fn git_paths(&self, path: &Path) -> Rc<GitPaths> {
        let key = path.parent().unwrap_or(path).to_owned();
        self.git
            .borrow_mut()
            .entry(key)
            .or_insert_with(|| Rc::new(gitconfig::collect_for(self.sb, path, &|name| std::env::var_os(name))))
            .clone()
    }

    /// Why `change` may not be applied, if it may not.
    pub fn refuse(&self, change: &Change) -> Option<String> {
        let path = &change.path;
        if !self.write_roots.iter().any(|root| path.starts_with(root)) {
            return Some("outside allow.write".into());
        }
        if self.sb.protected_by_name(path) || self.git_paths(path).touches(path) {
            return Some("protected".into());
        }
        // Removing or replacing an existing directory removes what is in it.
        let removes = change.kind == Kind::Whiteout || change.opaque;
        if removes && fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
            if let Some(inner) = self.protected_inside(path) {
                return Some(format!("it would remove the protected {}", self.sb.display(&inner)));
            }
        }
        // The parents must be the project's own directories, not links that lead elsewhere.
        for parent in path.ancestors().skip(1) {
            if !self.write_roots.iter().any(|root| parent.starts_with(root)) {
                break;
            }
            if fs::symlink_metadata(parent).is_ok_and(|m| m.file_type().is_symlink()) {
                return Some("its parent directory is a symbolic link".into());
            }
        }
        None
    }

    /// A protected entry somewhere below `dir`, found by looking at the whole subtree.
    fn protected_inside(&self, dir: &Path) -> Option<PathBuf> {
        let mut stack = vec![dir.to_owned()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else { return Some(dir) };
            for entry in entries.flatten() {
                let path = entry.path();
                if self.sb.protected_by_name(&path) || self.git_paths(&path).touches(&path) {
                    return Some(path);
                }
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    stack.push(path);
                }
            }
        }
        None
    }
}

/// Moves or copies `from` onto `to`, replacing it; the content never shows up half written.
fn put_file(from: &Path, to: &Path, meta: &Metadata) -> io::Result<()> {
    let same_device = to.parent().and_then(|p| fs::metadata(p).ok()).is_some_and(|p| p.dev() == meta.dev());
    if same_device && fs::rename(from, to).is_ok() {
        return Ok(());
    }
    let mut temp = to.as_os_str().to_owned();
    temp.push(format!(".ader-{}.tmp", std::process::id()));
    let temp = PathBuf::from(temp);
    let copied = fs::copy(from, &temp).and_then(|_| {
        // Build tools compare modification times.
        File::options().write(true).open(&temp)?.set_modified(meta.modified()?)?;
        fs::rename(&temp, to)
    });
    if copied.is_err() {
        let _ = fs::remove_file(&temp);
    }
    copied
}

fn clear(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Applies `changes`, which `Policy` has accepted, in path order (a directory before what is
/// in it). Returns how many were applied; an error names the one that failed.
pub fn apply(changes: &[Change]) -> Result<usize, (usize, io::Error)> {
    let mut done = 0;
    for change in changes {
        let result = match &change.kind {
            Kind::Whiteout => clear(&change.path),
            Kind::Dir => (|| {
                if fs::symlink_metadata(&change.path).is_ok_and(|m| !m.is_dir() || change.opaque) {
                    clear(&change.path)?;
                }
                if !change.path.is_dir() {
                    fs::create_dir(&change.path)?;
                }
                let mode = fs::symlink_metadata(&change.upper)?.permissions().mode() & 0o777;
                fs::set_permissions(&change.path, fs::Permissions::from_mode(mode | 0o700))
            })(),
            Kind::File => (|| {
                let meta = fs::symlink_metadata(&change.upper)?;
                if fs::symlink_metadata(&change.path).is_ok_and(|m| m.is_dir()) {
                    clear(&change.path)?;
                }
                // No set-id bits come out of a sandbox.
                fs::set_permissions(
                    &change.upper,
                    fs::Permissions::from_mode(meta.permissions().mode() & 0o777),
                )?;
                put_file(&change.upper, &change.path, &meta)
            })(),
            Kind::Symlink(target) => clear(&change.path).and_then(|()| symlink(target, &change.path)),
        };
        if let Err(e) = result {
            return Err((done, e));
        }
        done += 1;
    }
    Ok(done)
}

/// Short list of paths for a message, relative to the project.
pub fn list(sb: &Sandbox, items: &[(PathBuf, String)]) -> String {
    let mut text: Vec<String> =
        items.iter().take(10).map(|(p, why)| format!("`{}` ({why})", sb.display(p).escape_debug())).collect();
    if items.len() > 10 {
        text.push(format!("and {} more", items.len() - 10));
    }
    text.join(", ")
}
