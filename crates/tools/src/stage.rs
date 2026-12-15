//! Staging: what a sandboxed program changed in the project is not applied by the program but
//! read afterwards from the overlay's upper directory by ader, checked against the complete
//! protected-path policy, and then applied entirely or not at all.
//!
//! The upper directory of an overlay holds exactly the differences to the project: new and
//! changed files and directories, symbolic links, and deletions as whiteouts (a character
//! device 0:0, or an empty file with the xattr `user.overlay.whiteout`). A directory that
//! replaces an existing one is marked opaque (`user.overlay.opaque` = `y`). Renamed directories
//! (`redirect`) and metadata-only copy-ups (`metacopy`) are not represented here: a batch that
//! contains them is rejected, never guessed.
//!
//! Applying is two-phase. *Prepare* builds all new content in a private directory on the
//! project's own file system (every entry created exclusively, never following a link). *Commit*
//! only renames: originals are moved aside, not deleted, and put back if anything fails. The
//! moved-aside originals are deleted after the whole batch succeeded.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs::{self, DirBuilder, FileTimes, FileType, OpenOptions};
use std::io;
use std::os::unix::fs::{symlink, DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use rustix::fs::{getxattr, OFlags};

use crate::gitconfig::{self, GitPaths};
use crate::paths::Sandbox;

/// Mode bits that survive: permissions and sticky, never set-id.
const KEEP_MODE: u32 = 0o1777;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// A directory that is new or replaces something: the whole subtree of `upper` is its
    /// content.
    Dir,
    File,
    Symlink(PathBuf),
    /// The path was removed.
    Whiteout,
    /// An existing directory whose permission bits changed.
    Mode(u32),
}

#[derive(Debug, Clone)]
pub struct Change {
    /// The path as the project sees it.
    pub path: PathBuf,
    /// Where the new content is, for files, directories and links.
    pub upper: PathBuf,
    pub kind: Kind,
    /// Whatever is at `path` now is replaced as a whole (an opaque directory, or a change of
    /// type), not merged.
    pub replaces: bool,
    /// Part of a subtree that a `Dir` change brings along: checked, but not applied on its own.
    pub inside: bool,
}

/// Everything a program changed under one overlay, and what ader cannot take over.
#[derive(Debug, Default)]
pub struct Collected {
    pub changes: Vec<Change>,
    /// Entries that cannot be applied faithfully (device files, overlay redirects).
    pub unsupported: Vec<(PathBuf, String)>,
}

fn xattr(path: &Path, name: &str) -> Option<Vec<u8>> {
    let mut buf = [0u8; 16];
    match getxattr(path, format!("user.overlay.{name}"), &mut buf) {
        Ok(n) => Some(buf[..n.min(16)].to_vec()),
        // A long value (a redirect path) is still a value.
        Err(rustix::io::Errno::RANGE) => Some(Vec::new()),
        Err(_) => None,
    }
}

fn is_whiteout(meta: &fs::Metadata, path: &Path) -> bool {
    let kind = meta.file_type();
    (kind.is_char_device() && meta.rdev() == 0)
        || (kind.is_file() && meta.len() == 0 && xattr(path, "whiteout").is_some())
}

/// Reads the upper directory `upper` of the overlay at `dest`.
pub fn collect(dest: &Path, upper: &Path) -> io::Result<Collected> {
    let mut out = Collected::default();
    walk(dest, upper, Path::new(""), false, &mut out)?;
    out.changes.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn walk(dest: &Path, upper: &Path, rel: &Path, inside: bool, out: &mut Collected) -> io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(upper.join(rel))?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let rel = rel.join(entry.file_name());
        let (path, source) = (dest.join(&rel), upper.join(&rel));
        let meta = fs::symlink_metadata(&source)?;
        let kind = meta.file_type();
        if xattr(&source, "redirect").is_some() || xattr(&source, "metacopy").is_some() {
            out.unsupported.push((path, "renamed or copied up by the overlay (redirect or metacopy)".into()));
            continue;
        }
        let change = |kind: Kind, replaces: bool| Change {
            path: path.clone(),
            upper: source.clone(),
            kind,
            replaces,
            inside,
        };
        if is_whiteout(&meta, &source) {
            // Below a replaced directory a whiteout hides nothing.
            if !inside {
                out.changes.push(change(Kind::Whiteout, false));
            }
        } else if kind.is_dir() {
            let live = fs::symlink_metadata(&path).ok();
            let opaque = xattr(&source, "opaque").is_some_and(|v| v == b"y");
            let replaces = opaque || live.as_ref().is_some_and(|m| !m.is_dir());
            let new = live.is_none();
            if !inside && (new || replaces) {
                out.changes.push(change(Kind::Dir, replaces));
            } else if inside {
                out.changes.push(change(Kind::Dir, false));
            } else {
                let mode = meta.mode() & KEEP_MODE;
                if live.is_some_and(|m| m.mode() & KEEP_MODE != mode) {
                    out.changes.push(change(Kind::Mode(mode), false));
                }
            }
            walk(dest, upper, &rel, inside || new || replaces, out)?;
        } else if kind.is_file() {
            out.changes.push(change(Kind::File, false));
        } else if kind.is_symlink() {
            let target = fs::read_link(&source)?;
            out.changes.push(change(Kind::Symlink(target), false));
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

/// Why validation or apply stopped before it was done: the call was cancelled or ran out of
/// time. Nothing has been changed in the project when this is returned from validation.
pub type Stop = String;

/// The protected-path policy applied to staged changes. Git configuration is read once per
/// directory.
pub struct Policy<'a> {
    sb: &'a Sandbox,
    write_roots: &'a [PathBuf],
    git: RefCell<HashMap<PathBuf, Rc<GitPaths>>>,
    alive: &'a dyn Fn() -> Result<(), Stop>,
    steps: Cell<usize>,
}

impl<'a> Policy<'a> {
    pub fn new(sb: &'a Sandbox, write_roots: &'a [PathBuf], alive: &'a dyn Fn() -> Result<(), Stop>) -> Self {
        Self { sb, write_roots, git: RefCell::new(HashMap::new()), alive, steps: Cell::new(0) }
    }

    fn git_paths(&self, path: &Path) -> Rc<GitPaths> {
        let key = path.parent().unwrap_or(path).to_owned();
        self.git
            .borrow_mut()
            .entry(key)
            .or_insert_with(|| Rc::new(gitconfig::collect_for(self.sb, path, &|name| std::env::var_os(name))))
            .clone()
    }

    fn tick(&self) -> Result<(), Stop> {
        let n = self.steps.get() + 1;
        self.steps.set(n);
        if n.is_multiple_of(256) {
            (self.alive)()?;
        }
        Ok(())
    }

    /// Why `change` may not be applied, if it may not.
    pub fn refuse(&self, change: &Change) -> Result<Option<String>, Stop> {
        self.tick()?;
        let path = &change.path;
        if !self.write_roots.iter().any(|root| path.starts_with(root)) {
            return Ok(Some("outside allow.write".into()));
        }
        if self.sb.protected_by_name(path) || self.git_paths(path).touches(path) {
            return Ok(Some("protected".into()));
        }
        if change.inside {
            return Ok(None);
        }
        // Whatever the change removes of an existing directory goes with it: removal, a new
        // opaque directory, a file or link in its place. Everything in it must be unprotected.
        let live_dir = fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
        let destroys = match change.kind {
            Kind::Whiteout | Kind::File | Kind::Symlink(_) => true,
            Kind::Dir => change.replaces,
            Kind::Mode(_) => false,
        };
        if destroys && live_dir {
            if let Some(inner) = self.protected_inside(path)? {
                return Ok(Some(format!("it would remove the protected {}", self.sb.display(&inner))));
            }
        }
        // The parents must be the project's own directories, not links that lead elsewhere.
        for parent in path.ancestors().skip(1) {
            if !self.write_roots.iter().any(|root| parent.starts_with(root)) {
                break;
            }
            if fs::symlink_metadata(parent).is_ok_and(|m| m.file_type().is_symlink()) {
                return Ok(Some("its parent directory is a symbolic link".into()));
            }
        }
        Ok(None)
    }

    /// A protected entry somewhere below `dir`, found by looking at the whole subtree. A
    /// directory that cannot be read counts as protected: what cannot be examined is refused.
    fn protected_inside(&self, dir: &Path) -> Result<Option<PathBuf>, Stop> {
        let mut stack = vec![dir.to_owned()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else { return Ok(Some(dir)) };
            for entry in entries {
                self.tick()?;
                let Ok(entry) = entry else { return Ok(Some(dir)) };
                let path = entry.path();
                if self.sb.protected_by_name(&path) || self.git_paths(&path).touches(&path) {
                    return Ok(Some(path));
                }
                match entry.file_type() {
                    Ok(t) if t.is_dir() => stack.push(path),
                    Ok(_) => {}
                    Err(_) => return Ok(Some(path)),
                }
            }
        }
        Ok(None)
    }
}

// ---- applying ----

/// An error of [`apply`]: what happened, whether the project is as before, and where the
/// originals are if something could not be put back.
#[derive(Debug)]
pub struct ApplyError {
    pub message: String,
    /// The project is as it was before the call (nothing was changed, or all was rolled back).
    pub restored: bool,
    /// Directories that still hold moved-aside originals (only when `restored` is false).
    pub kept: Vec<PathBuf>,
}

impl ApplyError {
    fn clean(message: String) -> Self {
        Self { message, restored: true, kept: Vec::new() }
    }
}

enum Undo {
    /// `from` was moved to `aside`; `mode` is its permission to restore after moving it back.
    Moved {
        from: PathBuf,
        aside: PathBuf,
        mode: Option<u32>,
    },
    Placed {
        path: PathBuf,
        trash: PathBuf,
    },
    Chmod {
        path: PathBuf,
        mode: u32,
    },
}

fn nofollow() -> i32 {
    OFlags::NOFOLLOW.bits() as i32
}

/// Copies `from` to the new file `to`, which must not exist, with its mode and modification
/// time set through the open descriptor (a read-only mode must not get in the way).
fn prepare_file(from: &Path, to: &Path) -> io::Result<()> {
    let mut source = OpenOptions::new().read(true).custom_flags(nofollow()).open(from)?;
    let meta = source.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other(format!("{} is not a regular file any more", from.display())));
    }
    let mut target =
        OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(nofollow()).open(to)?;
    io::copy(&mut source, &mut target)?;
    target.set_permissions(fs::Permissions::from_mode(meta.mode() & KEEP_MODE))?;
    // Build tools compare modification times.
    target.set_times(FileTimes::new().set_modified(meta.modified()?))?;
    target.sync_all().ok();
    Ok(())
}

/// Builds a copy of the directory tree `from` at the new directory `to`. The top directory
/// stays 0700 (a directory can only be moved to another parent if it is writable); the caller
/// sets its final mode after the move. `links` makes a pair of files that were linked in the
/// program's tree a pair here.
fn prepare_tree(
    from: &Path,
    to: &Path,
    links: &mut HashMap<(u64, u64), PathBuf>,
    top: bool,
) -> io::Result<()> {
    DirBuilder::new().mode(0o700).create(to)?;
    let mut entries: Vec<_> = fs::read_dir(from)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let meta = fs::symlink_metadata(&source)?;
        if is_whiteout(&meta, &source) {
            continue;
        }
        let kind = meta.file_type();
        if kind.is_dir() {
            prepare_tree(&source, &target, links, false)?;
        } else if kind.is_file() {
            prepare_linked(&source, &target, &meta, links)?;
        } else if kind.is_symlink() {
            symlink(fs::read_link(&source)?, &target)?;
        }
    }
    if !top {
        fs::set_permissions(to, fs::Permissions::from_mode(fs::symlink_metadata(from)?.mode() & KEEP_MODE))?;
    }
    Ok(())
}

fn prepare_linked(
    from: &Path,
    to: &Path,
    meta: &fs::Metadata,
    links: &mut HashMap<(u64, u64), PathBuf>,
) -> io::Result<()> {
    if meta.nlink() > 1 {
        let id = (meta.dev(), meta.ino());
        if let Some(first) = links.get(&id) {
            if fs::hard_link(first, to).is_ok() {
                return Ok(());
            }
        }
        prepare_file(from, to)?;
        links.entry(id).or_insert_with(|| to.to_owned());
        return Ok(());
    }
    prepare_file(from, to)
}

fn move_aside(path: &Path, aside: &Path) -> io::Result<Option<u32>> {
    match fs::rename(path, aside) {
        Ok(()) => Ok(None),
        // A directory without write permission cannot be moved to another parent.
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            let meta = fs::symlink_metadata(path)?;
            if !meta.is_dir() {
                return Err(e);
            }
            let mode = meta.mode() & KEEP_MODE;
            fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700))?;
            fs::rename(path, aside).inspect_err(|_| {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
            })?;
            Ok(Some(mode))
        }
        Err(e) => Err(e),
    }
}

/// Puts everything back. Returns what could not be restored.
fn roll_back(journal: Vec<Undo>) -> Vec<String> {
    let mut failed = Vec::new();
    for undo in journal.into_iter().rev() {
        let result = match undo {
            Undo::Placed { path, trash } => fs::rename(&path, &trash),
            Undo::Moved { from, aside, mode } => fs::rename(&aside, &from).and_then(|()| match mode {
                Some(mode) => fs::set_permissions(&from, fs::Permissions::from_mode(mode)),
                None => Ok(()),
            }),
            Undo::Chmod { path, mode } => fs::set_permissions(&path, fs::Permissions::from_mode(mode)),
        };
        if let Err(e) = result {
            failed.push(e.to_string());
        }
    }
    failed
}

/// Applies `changes`, which `Policy` has accepted, to the project. `homes` pairs each write root
/// with a private directory to be created on the same file system, for new content and for
/// the originals that are replaced. `alive` is asked before anything in the project is touched;
/// once the commit has started it is finished or rolled back, never abandoned.
///
/// Returns how many changes were applied. On an error the project is as before unless
/// [`ApplyError::restored`] is false.
pub fn apply(
    changes: &[Change],
    homes: &[(PathBuf, PathBuf)],
    alive: &dyn Fn() -> Result<(), Stop>,
) -> Result<usize, ApplyError> {
    let home_of = |path: &Path| homes.iter().find(|(root, _)| path.starts_with(root)).map(|(_, h)| h.clone());
    let mut created: Vec<PathBuf> = Vec::new();
    let finish = |created: &[PathBuf]| {
        for dir in created {
            let _ = remove_tree(dir);
        }
    };
    for (_, home) in homes {
        if let Err(e) = DirBuilder::new().recursive(true).mode(0o700).create(home.parent().unwrap_or(home)) {
            finish(&created);
            return Err(ApplyError::clean(format!("cannot create {}: {e}", home.display())));
        }
        match DirBuilder::new().mode(0o700).create(home) {
            Ok(()) => created.push(home.clone()),
            Err(e) => {
                finish(&created);
                return Err(ApplyError::clean(format!("cannot create {}: {e}", home.display())));
            }
        }
    }

    // Phase 1: prepare. Nothing in the project is touched.
    let mut prepared: HashMap<usize, PathBuf> = HashMap::new();
    let mut links: HashMap<(u64, u64), PathBuf> = HashMap::new();
    let prepare = (|| -> Result<(), String> {
        for (i, change) in changes.iter().enumerate().filter(|(_, c)| !c.inside) {
            if i % 64 == 0 {
                alive()?;
            }
            let Some(home) = home_of(&change.path) else {
                return Err(format!("no staging home for {}", change.path.display()));
            };
            let temp = home.join(format!("new-{i}"));
            let made = match &change.kind {
                Kind::File => match fs::symlink_metadata(&change.upper) {
                    Ok(meta) => prepare_linked(&change.upper, &temp, &meta, &mut links),
                    Err(e) => Err(e),
                },
                Kind::Symlink(target) => symlink(target, &temp),
                Kind::Dir => prepare_tree(&change.upper, &temp, &mut links, true),
                Kind::Whiteout | Kind::Mode(_) => continue,
            };
            made.map_err(|e| format!("cannot prepare {}: {e}", change.path.display()))?;
            prepared.insert(i, temp);
        }
        alive()
    })();
    if let Err(e) = prepare {
        finish(&created);
        return Err(ApplyError::clean(format!("{e}; nothing was changed in the project")));
    }

    // Phase 2: commit, with a journal.
    let mut journal: Vec<Undo> = Vec::new();
    let mut final_modes: Vec<(PathBuf, u32)> = Vec::new();
    let mut count = 0;
    let commit = (|| -> io::Result<()> {
        for (i, change) in changes.iter().enumerate().filter(|(_, c)| !c.inside) {
            let home = home_of(&change.path).unwrap_or_default();
            let exists = fs::symlink_metadata(&change.path).is_ok();
            match &change.kind {
                Kind::Mode(mode) => {
                    let old = fs::symlink_metadata(&change.path)?.mode() & KEEP_MODE;
                    fs::set_permissions(&change.path, fs::Permissions::from_mode(*mode))?;
                    journal.push(Undo::Chmod { path: change.path.clone(), mode: old });
                }
                Kind::Whiteout => {
                    if exists {
                        let aside = home.join(format!("old-{i}"));
                        let mode = move_aside(&change.path, &aside)?;
                        journal.push(Undo::Moved { from: change.path.clone(), aside, mode });
                    }
                }
                Kind::File | Kind::Symlink(_) | Kind::Dir => {
                    if exists {
                        let aside = home.join(format!("old-{i}"));
                        let mode = move_aside(&change.path, &aside)?;
                        journal.push(Undo::Moved { from: change.path.clone(), aside, mode });
                    }
                    let temp =
                        prepared.remove(&i).ok_or_else(|| io::Error::other("content was not prepared"))?;
                    fs::rename(&temp, &change.path)?;
                    journal.push(Undo::Placed {
                        path: change.path.clone(),
                        trash: home.join(format!("trash-{i}")),
                    });
                    if change.kind == Kind::Dir {
                        let mode = fs::symlink_metadata(&change.upper)?.mode() & KEEP_MODE;
                        final_modes.push((change.path.clone(), mode));
                    }
                }
            }
            count += 1;
        }
        // A directory is made writable-to-us while it is filled; its real mode comes last.
        for (path, mode) in &final_modes {
            fs::set_permissions(path, fs::Permissions::from_mode(*mode))?;
        }
        Ok(())
    })();
    match commit {
        Ok(()) => {
            finish(&created);
            Ok(count)
        }
        Err(e) => {
            let failed = roll_back(journal);
            if failed.is_empty() {
                finish(&created);
                Err(ApplyError::clean(format!("{e}; the project was restored to its state before the call")))
            } else {
                Err(ApplyError {
                    message: format!(
                        "{e}; rolling back failed ({}): the original files are in the directories named below",
                        failed.join("; ")
                    ),
                    restored: false,
                    kept: created,
                })
            }
        }
    }
}

/// `remove_dir_all` that also takes directories whose mode forbids it.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    fn open_up(path: &Path) {
        if let Ok(meta) = fs::symlink_metadata(path) {
            if meta.is_dir() {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
                if let Ok(entries) = fs::read_dir(path) {
                    entries.flatten().for_each(|e| open_up(&e.path()));
                }
            }
        }
    }
    open_up(path);
    fs::remove_dir_all(path)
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

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use ader_config::Allow;
    use rustix::fs::{setxattr, XattrFlags};
    use tempfile::TempDir;

    use super::*;

    fn alive() -> Result<(), Stop> {
        Ok(())
    }

    struct Project {
        _dir: TempDir,
        root: PathBuf,
        upper: PathBuf,
        apply: PathBuf,
    }

    fn project() -> Project {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (root, upper, apply) =
            (base.join("project"), base.join("upper"), base.join("project/.ader/tmp/apply-1"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&upper).unwrap();
        Project { _dir: dir, root, upper, apply }
    }

    fn put(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn apply_all(p: &Project) -> Result<usize, ApplyError> {
        let found = collect(&p.root, &p.upper).unwrap();
        assert!(found.unsupported.is_empty(), "{:?}", found.unsupported);
        apply(&found.changes, &[(p.root.clone(), p.apply.clone())], &alive)
    }

    fn mark(path: &Path, name: &str, value: &[u8]) -> bool {
        setxattr(path, format!("user.overlay.{name}"), value, XattrFlags::empty()).is_ok()
    }

    #[test]
    fn an_opaque_directory_is_replaced_with_its_whole_new_content() {
        let p = project();
        put(&p.root.join("old/deep/before"), "b");
        put(&p.root.join("old/keep"), "k");
        // The program removed `old` and made `old/deep` again: with a new file, an empty
        // directory and a link.
        put(&p.upper.join("old/deep/after"), "a");
        fs::create_dir_all(p.upper.join("old/empty")).unwrap();
        symlink("deep/after", p.upper.join("old/link")).unwrap();
        if !mark(&p.upper.join("old"), "opaque", b"y") {
            return eprintln!("SKIPPED: no user xattrs here");
        }
        apply_all(&p).unwrap();
        assert_eq!(fs::read_to_string(p.root.join("old/deep/after")).unwrap(), "a");
        assert!(!p.root.join("old/deep/before").exists() && !p.root.join("old/keep").exists());
        assert!(p.root.join("old/empty").is_dir());
        assert!(fs::symlink_metadata(p.root.join("old/link")).unwrap().file_type().is_symlink());
        assert!(!p.apply.exists(), "the apply directory is removed");
    }

    #[test]
    fn a_read_only_file_moves_with_its_mode_and_time_and_leaves_no_leftovers() {
        let p = project();
        put(&p.root.join("a"), "old");
        put(&p.upper.join("z"), "content");
        fs::set_permissions(p.upper.join("z"), fs::Permissions::from_mode(0o444)).unwrap();
        let mtime = fs::metadata(p.upper.join("z")).unwrap().modified().unwrap();
        // `a` is gone, `z` is new.
        fs::write(p.upper.join("a"), "").unwrap();
        if !mark(&p.upper.join("a"), "whiteout", b"y") {
            return eprintln!("SKIPPED: no user xattrs here");
        }
        apply_all(&p).unwrap();
        assert!(!p.root.join("a").exists());
        let z = fs::metadata(p.root.join("z")).unwrap();
        assert_eq!((z.mode() & 0o777, z.modified().unwrap()), (0o444, mtime));
        assert_eq!(fs::read_to_string(p.root.join("z")).unwrap(), "content");
    }

    #[test]
    fn a_failure_halfway_puts_every_original_back() {
        if rustix::process::geteuid().is_root() {
            return eprintln!("SKIPPED: root ignores directory permissions");
        }
        let p = project();
        put(&p.root.join("a/x"), "x-old");
        put(&p.root.join("ro/y"), "y-old");
        put(&p.upper.join("a/x"), "x-new");
        put(&p.upper.join("ro/y"), "y-new");
        // The same mode in the upper directory, so that only the file under it is a change.
        fs::set_permissions(p.upper.join("ro"), fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(p.root.join("ro"), fs::Permissions::from_mode(0o555)).unwrap();
        let error = apply_all(&p).unwrap_err();
        fs::set_permissions(p.root.join("ro"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(p.upper.join("ro"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(error.restored, "{error:?}");
        assert_eq!(fs::read_to_string(p.root.join("a/x")).unwrap(), "x-old");
        assert_eq!(fs::read_to_string(p.root.join("ro/y")).unwrap(), "y-old");
        assert!(!p.apply.exists());
    }

    #[test]
    fn a_failure_while_preparing_changes_nothing() {
        let p = project();
        put(&p.root.join("a"), "old");
        put(&p.upper.join("a"), "new");
        put(&p.upper.join("b"), "new");
        let found = collect(&p.root, &p.upper).unwrap();
        // Someone put an entry where the first temporary file goes: it is not touched.
        let home = p.apply.clone();
        fs::create_dir_all(&home).unwrap();
        let error = apply(&found.changes, &[(p.root.clone(), home.clone())], &alive).unwrap_err();
        assert!(error.message.contains("cannot create"), "{error:?}");
        assert_eq!(fs::read_to_string(p.root.join("a")).unwrap(), "old");
        assert!(home.is_dir(), "a directory that was not created by apply is not removed");
    }

    #[test]
    fn cancel_before_the_commit_changes_nothing() {
        let p = project();
        put(&p.root.join("a"), "old");
        put(&p.upper.join("a"), "new");
        let found = collect(&p.root, &p.upper).unwrap();
        let cancelled = || Err::<(), _>("cancelled".to_owned());
        let error = apply(&found.changes, &[(p.root.clone(), p.apply.clone())], &cancelled).unwrap_err();
        assert!(error.restored && error.message.contains("cancelled"), "{error:?}");
        assert_eq!(fs::read_to_string(p.root.join("a")).unwrap(), "old");
    }

    #[test]
    fn directory_modes_and_hard_link_pairs_survive() {
        let p = project();
        put(&p.upper.join("d/one"), "same");
        fs::hard_link(p.upper.join("d/one"), p.upper.join("d/two")).unwrap();
        fs::set_permissions(p.upper.join("d"), fs::Permissions::from_mode(0o1555)).unwrap();
        apply_all(&p).unwrap();
        let (one, two) =
            (fs::metadata(p.root.join("d/one")).unwrap(), fs::metadata(p.root.join("d/two")).unwrap());
        assert_eq!(one.ino(), two.ino());
        assert_eq!(fs::metadata(p.root.join("d")).unwrap().mode() & 0o7777, 0o1555);
        fs::set_permissions(p.root.join("d"), fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn redirects_and_metacopy_are_rejected() {
        let p = project();
        put(&p.root.join("a/f"), "x");
        fs::create_dir_all(p.upper.join("b")).unwrap();
        put(&p.upper.join("c"), "x");
        if !mark(&p.upper.join("b"), "redirect", b"/a") {
            return eprintln!("SKIPPED: no user xattrs here");
        }
        mark(&p.upper.join("c"), "metacopy", b"");
        let found = collect(&p.root, &p.upper).unwrap();
        let paths: Vec<_> = found.unsupported.iter().map(|(p, _)| p.clone()).collect();
        assert!(paths.contains(&p.root.join("b")), "{paths:?}");
    }

    #[test]
    fn replacing_a_directory_that_holds_a_protected_file_by_a_file_is_refused() {
        let p = project();
        put(&p.root.join("vendor/lib/ader.toml"), "[allow]");
        put(&p.upper.join("vendor"), "now a file");
        let sb =
            Sandbox::new(&p.root, &Allow { read: vec![".".into()], write: vec![".".into()], exec: vec![] })
                .unwrap();
        let roots = vec![sb.root().to_owned()];
        let policy = Policy::new(&sb, &roots, &alive);
        let found = collect(sb.root(), &p.upper).unwrap();
        // The collection sees a file where a directory is.
        let change = &found.changes[0];
        let why = policy.refuse(change).unwrap().expect("refused");
        assert!(why.contains("protected"), "{why}");
    }
}
