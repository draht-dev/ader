//! Path policy: resolve symlinks first, then check against the allow lists.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use ader_config::{Allow, Floor};
use ader_engine::HostError;
use ader_hooks::{spill_dir, Violation, ViolationKind};

use crate::{gitconfig, gitindex};

#[derive(Clone)]
pub struct Sandbox {
    pub(crate) git: Arc<gitindex::Index>,
    pub(crate) index_limit: usize,
    root: PathBuf,
    read: Vec<PathBuf>,
    write: Vec<PathBuf>,
    read_names: Vec<String>,
    write_names: Vec<String>,
    /// The directory of the global config file, symlinks resolved. See [`Sandbox::protect_global_config`].
    global_dir: Option<PathBuf>,
    /// Every entry the kernel walks while looking the global file up: each prefix of its path, each
    /// hop of every symlink and every directory entered on the way, also one left again through
    /// `..`. Named as `resolve(.., false)` names an entry (the directory above it resolved).
    lookup: Vec<PathBuf>,
    /// The first lookup entry that does not exist (not named by a symlink). Creating it, or anything
    /// below it (which creates it), would make the global file appear, so the whole subtree is protected.
    absent: Option<PathBuf>,
}

impl Sandbox {
    pub fn new(root: &Path, allow: &Allow) -> io::Result<Self> {
        let mut sandbox = Self {
            git: Arc::default(),
            index_limit: gitconfig::SCAN_ENTRIES,
            root: root.canonicalize()?,
            read: Vec::new(),
            write: Vec::new(),
            read_names: allow.read.clone(),
            write_names: allow.write.clone(),
            global_dir: None,
            lookup: Vec::new(),
            absent: None,
        };
        let resolve_all = |names: &[String]| -> io::Result<Vec<PathBuf>> {
            names
                .iter()
                .map(|n| {
                    sandbox
                        .resolve(n, true)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.message))
                })
                .collect()
        };
        let (read, write) = (resolve_all(&allow.read)?, resolve_all(&allow.write)?);
        sandbox.read = read;
        sandbox.write = write;
        Ok(sandbox)
    }

    /// Makes the global config file `file` unwritable for every host function whatever
    /// `allow.write` says and wherever the project is: another project would inherit what a script
    /// changed there. Protected are its directory, resolved like every path (also when it does not
    /// exist yet), and the whole lookup chain: every entry on the way to the file, every symlink met
    /// (each hop) and the ancestors of all of these. None can be removed, moved, replaced or created
    /// over, or the next run would find no file and load the defaults.
    /// `file` must be absolute: a relative one would mean a directory of the project.
    pub fn protect_global_config(&mut self, file: &Path) -> io::Result<()> {
        let dir = match file.parent() {
            Some(dir) if file.is_absolute() => dir,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("the global config file {} is not an absolute path", file.display()),
                ))
            }
        };
        let (lookup, absent) = lookup_chain(file)?;
        let stopped = absent.is_some();
        // Past a plain absence `dir` need not resolve (`missing/../store`); the absent entry in the chain
        // already keeps it from being created.
        self.global_dir = match canonical(dir, true) {
            Ok(dir) => Some(dir),
            Err(_) if stopped => None,
            Err(e) => return Err(e),
        };
        self.lookup = lookup;
        self.absent = absent;
        Ok(())
    }

    /// The resolved directory of the global config file, if there is one.
    pub(crate) fn config_dir(&self) -> Option<&Path> {
        self.global_dir.as_deref()
    }

    /// The real directories among the lookup entries (not links to one).
    pub(crate) fn lookup_dirs(&self) -> impl Iterator<Item = &Path> {
        self.lookup.iter().filter(|e| fs::symlink_metadata(e).is_ok_and(|m| m.is_dir())).map(PathBuf::as_path)
    }

    /// `path` is part of the global config: its directory or something in it, or an entry of the
    /// lookup chain.
    pub(crate) fn in_config(&self, path: &Path) -> bool {
        self.global_dir.as_deref().is_some_and(|dir| path.starts_with(dir))
            || self.lookup.iter().any(|e| e == path)
            || self.absent.as_deref().is_some_and(|a| path.starts_with(a))
    }

    /// `path` is a directory above part of the global config: moving or removing it carries that
    /// part away.
    pub(crate) fn holds_config(&self, path: &Path) -> bool {
        let above = |p: &Path| p != path && p.starts_with(path);
        self.global_dir.as_deref().is_some_and(above) || self.lookup.iter().any(|e| above(e))
    }

    pub fn read_roots(&self) -> &[PathBuf] {
        &self.read
    }

    pub fn write_roots(&self) -> &[PathBuf] {
        &self.write
    }

    /// The roots as `allow` spells them.
    pub fn root_names(&self) -> impl Iterator<Item = &String> {
        self.read_names.iter().chain(&self.write_names)
    }

    /// Checks that every resolved `allow` root of this sandbox lies inside a resolved root of the
    /// global file's rules, resolving both the way every call does (symlinks followed, also
    /// through a suffix that does not exist yet). The merge of the config files can only compare
    /// names; a project entry can name a symlink that leaves the global one.
    pub fn check_floor(&self, floor: &Floor) -> Result<(), String> {
        let global_for = |names: &Option<Vec<String>>| -> Result<Option<Vec<PathBuf>>, String> {
            let Some(names) = names else { return Ok(None) };
            let allow = Allow {
                read: names.clone(),
                write: names.clone(),
                exec: Vec::new(),
                net: Vec::new(),
                env_files: false,
            };
            let global = Self::new(&self.root, &allow).map_err(|e| {
                format!("the global file {} names a path that cannot be resolved: {e}", floor.file.display())
            })?;
            Ok(Some(global.read))
        };
        let fields = [
            ("allow.read", &self.read_names, &self.read, global_for(&floor.read)?),
            ("allow.write", &self.write_names, &self.write, global_for(&floor.write)?),
        ];
        for (field, names, roots, global) in fields {
            let Some(global) = global else { continue };
            for (name, root) in names.iter().zip(roots) {
                if !global.iter().any(|g| root.starts_with(g)) {
                    return Err(format!(
                        "{field}: `{name}` resolves to {}, outside the global rule in {} (a project file may only narrow the global one)",
                        root.display(),
                        floor.file.display()
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Absolute, normalized path with symlinks resolved. With `follow_last = false` a symlink
    /// in the final position is kept as is, so remove and rename act on the link itself.
    pub fn resolve(&self, raw: &str, follow_last: bool) -> Result<PathBuf, HostError> {
        if raw.contains('\0') {
            return Err(HostError::new(format!("path {raw:?} contains a NUL byte")));
        }
        let raw_path = Path::new(raw);
        let joined = if raw_path.is_absolute() { raw_path.to_path_buf() } else { self.root.join(raw_path) };
        let mut normalized = PathBuf::new();
        for component in joined.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    normalized.pop();
                }
                other => normalized.push(other.as_os_str()),
            }
        }
        canonical(&normalized, follow_last)
            .map_err(|e| HostError::new(format!("cannot resolve path `{raw}`: {e}")))
    }

    pub fn check_read(&self, raw: &str) -> Result<PathBuf, HostError> {
        let path = self.resolve(raw, true)?;
        if self.read.iter().any(|root| path.starts_with(root)) || self.is_spill_file(&path) {
            return Ok(path);
        }
        Err(outside("allow.read", "read", raw, &self.read_names))
    }

    /// Output that `exec` spilled stays readable whatever `allow.read` says: the model is told
    /// to read the rest of it with `fs.read`. Only a regular file with one link counts: a hard
    /// link planted there (by an allowed program) would otherwise open any file of the user's.
    /// A path that does not exist yet is let through; reading it fails by itself.
    fn is_spill_file(&self, path: &Path) -> bool {
        if !path.starts_with(spill_dir(&self.root)) {
            return false;
        }
        match fs::symlink_metadata(path) {
            Ok(meta) => meta.is_file() && meta.nlink() == 1,
            Err(e) => e.kind() == io::ErrorKind::NotFound,
        }
    }

    pub fn check_write(&self, raw: &str, follow_last: bool) -> Result<PathBuf, HostError> {
        let path = self.resolve(raw, follow_last)?;
        let git = gitconfig::indexed(self, &[&path], None)?;
        self.check_change(raw, path, follow_last, &git)
    }

    pub fn check_rename(&self, from: &str, to: &str) -> Result<(PathBuf, PathBuf), HostError> {
        let src = self.resolve(from, false)?;
        let dest = self.resolve(to, false)?;
        let git = gitconfig::indexed(self, &[&src, &dest], Some(Relocation { from: &src, to: &dest }))?;
        Ok((self.check_change(from, src, false, &git)?, self.check_change(to, dest, false, &git)?))
    }

    fn check_change(
        &self,
        raw: &str,
        path: PathBuf,
        follow_last: bool,
        git: &gitconfig::Repositories,
    ) -> Result<PathBuf, HostError> {
        // A write follows a final symlink, but the name the script used still counts: a link
        // named `HEAD` or `.git` is refused whatever it points to.
        let link = if follow_last { self.resolve(raw, false).ok().filter(|l| *l != path) } else { None };
        let protected = |p: &Path| self.protected_by_name(p) || git.touches(p);
        if protected(&path) || link.as_deref().is_some_and(protected) {
            return Err(Violation {
                kind: ViolationKind::Policy,
                rule: "protected".into(),
                limit: None,
                used: None,
                message: format!("`{raw}` is protected and cannot be written, removed or renamed"),
                hint: "`.git/`, `.ader/` and `ader.toml` (at any depth), the global configuration directory (also through a symlink), files named `commondir` or `gitdir`, the git hooks \
                       directory, hooks and git settings behind a link, config files that git includes, the links \
                       and directories on the way to them and the project root itself are never writable from a script; change them by hand. Files \
                       named `HEAD` and directories containing one are reserved for git."
                    .into(),
            }
            .into());
        }
        if self.write.iter().any(|root| path.starts_with(root)) {
            return Ok(path);
        }
        Err(outside("allow.write", "write to", raw, &self.write_names))
    }

    /// What a script may never change by name, independently of Git configuration. Besides
    /// `.git`, `.ader`, `ader.toml`, `commondir` and `gitdir`, two rules keep a script from
    /// planting a git directory, whose `config` runs programs for whoever runs `git` there:
    ///
    /// * R1: an entry named `HEAD` (ASCII case ignored) is never created, overwritten, removed
    ///   or moved, and nothing is moved onto that name, whatever its type. Only the last
    ///   component counts: a missing directory on the way is made by the write, and a
    ///   directory is no `HEAD` for git (it wants a file or a symlink).
    /// * R2: a directory that directly contains an entry named `HEAD` of any type is treated
    ///   like `.git`: nothing at or beneath it changes. Its ancestors may still be moved or
    ///   removed: the repository travels intact and nothing can be added to it.
    ///
    /// Why this closes the class: git takes a directory for a git directory only if it has
    /// `HEAD`, whatever else it accepts for `objects`, `refs` or `commondir` (directories,
    /// files, symlinks). A script cannot create that entry (R1), and where one exists it
    /// cannot add anything beside it (R2), so it can neither build a git directory nor change
    /// the `config` of one that exists; nothing depends on what git accepts for the other
    /// parts. The price: a project file literally named `HEAD` is read-only for scripts, and
    /// so is every directory that holds one.
    pub(crate) fn protected_by_name(&self, path: &Path) -> bool {
        self.name_rules(path, true)
    }

    /// Like [`Sandbox::protected_by_name`], except that a directory which only lies above the
    /// global config is not protected: it may be a write root of which just the config part stays
    /// unwritable.
    pub(crate) fn protected_inside(&self, path: &Path) -> bool {
        self.name_rules(path, false)
    }

    fn name_rules(&self, path: &Path, with_ancestors: bool) -> bool {
        // ASCII case-insensitive: on a case-insensitive file system `.GIT` is `.git`.
        let is =
            |c: Component, name: &str| c.as_os_str().to_str().is_some_and(|s| s.eq_ignore_ascii_case(name));
        if path == self.root || path.components().any(|c| is(c, ".git")) {
            return true;
        }
        // The global config with its lookup chain, and the ancestors that could carry them away.
        if self.in_config(path) || (with_ancestors && self.holds_config(path)) {
            return true;
        }
        // At any depth: `ader -C sub` would load `sub/ader.toml` and use `sub/.ader/`.
        if let Ok(rel) = path.strip_prefix(&self.root) {
            if rel.components().any(|c| is(c, ".ader") || is(c, "ader.toml")) {
                return true;
            }
        }
        // `commondir` and `gitdir` files make a directory a git directory (or point git at one).
        if path.components().next_back().is_some_and(|c| is(c, "commondir") || is(c, "gitdir")) {
            return true;
        }
        // R1 and R2.
        if path.components().next_back().is_some_and(|c| is(c, "HEAD"))
            || path.ancestors().take_while(|a| a.starts_with(&self.root)).any(holds_head)
        {
            return true;
        }
        false
    }

    /// Path relative to the project root with `/` separators; `.` for the root itself.
    pub fn display(&self, path: &Path) -> String {
        match path.strip_prefix(&self.root) {
            Ok(rel) if rel.as_os_str().is_empty() => ".".into(),
            Ok(rel) => {
                rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")
            }
            Err(_) => path.to_string_lossy().into_owned(),
        }
    }
}

fn outside(rule: &str, verb: &str, raw: &str, roots: &[String]) -> HostError {
    Violation {
        kind: ViolationKind::Policy,
        rule: rule.into(),
        limit: None,
        used: None,
        message: format!("cannot {verb} `{raw}`: outside {rule}"),
        hint: format!(
            "{rule} allows only these paths (relative to the project root): {}. Use a path under one of them.",
            roots.iter().map(|r| format!("`{r}`")).collect::<Vec<_>>().join(", ")
        ),
    }
    .into()
}

/// Canonicalizes the deepest existing ancestor and appends the rest, so paths that do not
/// exist yet are still checked through any symlink in front of them.
fn canonical(path: &Path, follow_last: bool) -> io::Result<PathBuf> {
    if !follow_last {
        if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
            return Ok(canonical(parent, true)?.join(name));
        }
    }
    let mut rest = Vec::new();
    let mut current = path;
    loop {
        match current.canonicalize() {
            Ok(mut resolved) => {
                resolved.extend(rest.iter().rev());
                return Ok(resolved);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if current.symlink_metadata().is_ok() {
                    return Err(io::Error::new(io::ErrorKind::NotFound, "dangling symlink"));
                }
                match (current.parent(), current.file_name()) {
                    (Some(parent), Some(name)) => {
                        rest.push(name.to_owned());
                        current = parent;
                    }
                    _ => return Err(e),
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// Every entry the kernel walks while resolving `file`, named as it is once the
/// directory above it is resolved: each prefix of the path as spelled, each symlink hop and every
/// directory entered while resolving a link target, also one that only leads to a `..`. A part that
/// does not exist yet counts too, but the walk stops there: a plainly absent entry (not named by a
/// link) means there is no file, as for the config loader, and what lies beyond it is not looked at.
/// The second value is that absent entry.
pub(crate) fn lookup_chain(file: &Path) -> io::Result<(Vec<PathBuf>, Option<PathBuf>)> {
    let mut chain = Vec::new();
    let (_, absent) = walk_links(file, None, true, |entry, _| chain.push(entry.to_owned()))?;
    chain.sort();
    chain.dedup();
    // A real directory with another entry of the chain below it is only an ancestor of that entry
    // (`holds_config` covers it) and its other entries are free. One with nothing of the chain
    // below it (it was entered and left again through `..`) stays: removing it breaks the walk.
    let real_dir = |p: &PathBuf| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    let keep: Vec<bool> = chain
        .iter()
        .map(|p| !real_dir(p) || !chain.iter().any(|other| other != p && other.starts_with(p)))
        .collect();
    let mut keep = keep.into_iter();
    chain.retain(|_| keep.next().unwrap_or(true));
    Ok((chain, absent))
}

/// Resolve a Git path as it would be looked up after a proposed rename. While traversing the
/// destination, read the links that will travel with it from their current locations.
#[derive(Clone, Copy)]
pub(crate) struct Relocation<'a> {
    pub from: &'a Path,
    pub to: &'a Path,
}

impl Relocation<'_> {
    pub fn destination(&self, path: &Path) -> PathBuf {
        path.strip_prefix(self.from).map_or_else(|_| path.to_owned(), |suffix| self.to.join(suffix))
    }

    fn original(&self, path: &Path) -> Option<PathBuf> {
        if let Ok(suffix) = path.strip_prefix(self.to) {
            Some(self.from.join(suffix))
        } else if path.starts_with(self.from) {
            None
        } else {
            Some(path.to_owned())
        }
    }
}

/// Keep each symbolic link itself, even when the final hooks directory does not yet exist, and each
/// directory that is left again through `..`.
pub(crate) fn git_lookup(
    path: &Path,
    moved: Option<Relocation<'_>>,
    links: &mut Vec<PathBuf>,
    crossed: &mut Vec<PathBuf>,
) -> Result<PathBuf, (PathBuf, io::Error)> {
    let mut last = PathBuf::new();
    walk_links(path, moved, false, |entry, met| {
        // An absolute path takes the place of the one before.
        last.push(entry);
        match met {
            Met::Link => links.push(entry.to_owned()),
            Met::Left => crossed.push(entry.to_owned()),
            Met::Other => {}
        }
    })
    .map(|(resolved, _)| resolved)
    .map_err(|e| (last, e))
}

/// What [`walk_links`] meets.
enum Met {
    Link,
    /// Any other entry, or none.
    Other,
    /// A directory, resolved, that a `..` leads out of.
    Left,
}

fn walk_links(
    file: &Path,
    moved: Option<Relocation<'_>>,
    stop_at_absence: bool,
    mut visit: impl FnMut(&Path, Met),
) -> io::Result<(PathBuf, Option<PathBuf>)> {
    const MAX_LINKS: usize = 40;
    let names = |path: &Path, from_link: bool| -> VecDeque<(OsString, bool)> {
        path.components()
            .filter(|c| !matches!(c, Component::RootDir | Component::Prefix(_) | Component::CurDir))
            .map(|c| (c.as_os_str().to_owned(), from_link))
            .collect()
    };
    let (mut resolved, mut todo, mut links) = (PathBuf::from("/"), names(file, false), 0);
    let mut absent = None;
    while let Some((name, from_link)) = todo.pop_front() {
        if name == ".." {
            visit(&resolved, Met::Left);
            resolved.pop();
            continue;
        }
        let entry = resolved.join(&name);
        let original;
        let source = if let Some(m) = moved {
            let Some(path) = m.original(&entry) else {
                // Nothing will remain at the old location.
                resolved = entry;
                continue;
            };
            original = path;
            &original
        } else {
            &entry
        };
        let meta = fs::symlink_metadata(source);
        let link = meta.as_ref().is_ok_and(|m| m.is_symlink());
        visit(&entry, if link { Met::Link } else { Met::Other });
        match meta {
            Ok(meta) if meta.file_type().is_symlink() => {
                links += 1;
                if links > MAX_LINKS {
                    return Err(io::Error::other(format!(
                        "too many symbolic links on the way to {}",
                        file.display()
                    )));
                }
                let target = fs::read_link(source)?;
                if target.is_absolute() {
                    resolved = PathBuf::from("/");
                }
                for name in names(&target, true).into_iter().rev() {
                    todo.push_front(name);
                }
            }
            Ok(_) => resolved = entry,
            Err(e) if e.kind() == io::ErrorKind::NotFound && !from_link && stop_at_absence => {
                absent = Some(entry);
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => resolved = entry,
            Err(e) => return Err(e),
        }
    }
    Ok((resolved, absent))
}

fn holds_head(dir: &Path) -> bool {
    if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return false;
    }
    match fs::read_dir(dir) {
        Ok(mut entries) => {
            entries.any(|e| e.map_or(true, |e| e.file_name().as_bytes().eq_ignore_ascii_case(b"HEAD")))
        }
        // A directory that cannot be listed cannot be shown to be free of `HEAD`.
        Err(e) => e.kind() != io::ErrorKind::NotFound,
    }
}
