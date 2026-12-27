//! `fs.*` host functions. Each is split into policy, budget and body for the pipeline.

use std::cell::Cell;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use ader_engine::{CallContext, HostError};
use ader_hooks::{
    open_nonblocking, open_regular, Exhausted, Meter, Redactor, Reservation, Violation, ViolationKind,
};
use ignore::WalkBuilder;
use serde_json::{json, Value};

use crate::args::{Args, Spec};
use crate::deny::Listing;
use crate::paths::Sandbox;
use crate::seen::{lock_parent, SeenFiles};

/// At most this many entries come back from `fs.list`.
const MAX_LIST_ENTRIES: usize = 5000;

/// The longest UTF-8 character: a smaller `length` could not make progress.
const MIN_PART_BYTES: u64 = 4;

pub const READ: Spec = Spec {
    function: "fs.read",
    shape: "{ path: string, offset?: number, length?: number }",
    known: &["path", "offset", "length"],
};
pub const WRITE: Spec =
    Spec { function: "fs.write", shape: "{ path: string, content: string }", known: &["path", "content"] };
pub const REMOVE: Spec = Spec { function: "fs.remove", shape: "{ path: string }", known: &["path"] };
pub const RENAME: Spec =
    Spec { function: "fs.rename", shape: "{ from: string, to: string }", known: &["from", "to"] };
pub const LIST: Spec = Spec {
    function: "fs.list",
    shape: "{ path?: string, recursive?: boolean }",
    known: &["path", "recursive"],
};

/// `budget.max_file_kb`.
#[derive(Debug, Clone, Copy)]
pub struct FileLimit {
    pub kb: u64,
}

impl FileLimit {
    pub fn bytes(self) -> u64 {
        self.kb.saturating_mul(1024)
    }

    pub(crate) fn violation(self, used_bytes: u64, message: String, hint: String) -> HostError {
        Violation {
            kind: ViolationKind::Budget,
            rule: "budget.max_file_kb".into(),
            limit: Some(self.kb),
            used: Some(used_bytes.div_ceil(1024)),
            message,
            hint,
        }
        .into()
    }
}

fn io_error(function: &str, what: &str, e: std::io::Error) -> HostError {
    HostError::new(format!("{function}: {what}: {e}"))
}

// fs.read

pub struct ReadReq {
    pub path: PathBuf,
    shown: String,
    /// `Some` when the script asked for a part.
    part: Option<(u64, Option<u64>)>,
}

pub fn read_policy(sb: &Sandbox, args: &Value) -> Result<ReadReq, HostError> {
    let a = Args::parse(&READ, args)?;
    let raw = a.string("path")?;
    let (offset, length) = (a.opt_u64("offset")?, a.opt_u64("length")?);
    if length.is_some_and(|l| l < MIN_PART_BYTES) {
        // A part is cut at character boundaries; a shorter one could be empty without being the end.
        return Err(a.error(format!("argument `length` must be at least {MIN_PART_BYTES} bytes")));
    }
    let path = sb.check_read(&raw)?;
    let part = (offset.is_some() || length.is_some()).then(|| (offset.unwrap_or(0), length));
    Ok(ReadReq { shown: sb.display(&path), path, part })
}

fn read_hint(limit: FileLimit) -> String {
    format!(
        "Read it in parts: tools.fs.read({{ path, offset, length }}) with length <= {} bytes; \
         total_bytes and eof tell you when you are done.",
        limit.bytes()
    )
}

fn no_bytes_left(full: Exhausted, shown: &str) -> HostError {
    let left = full.left;
    let hint = if left < MIN_PART_BYTES {
        "Read nothing more: finish with what you have, or say what is missing.".to_owned()
    } else {
        format!(
            "Read only what you still need, in parts: tools.fs.read({{ path, offset, length }}) with length <= \
             {left} bytes."
        )
    };
    let limit = full.limit;
    full.violation(
        format!("reading `{shown}` would pass the limit of {limit} MB per task; {left} bytes are left"),
        hint,
    )
    .into()
}

/// Holds what the call is about to read: the file's size, or the part of it that exists.
pub fn read_budget<'m>(
    limit: FileLimit,
    task: &'m Meter,
    req: &ReadReq,
) -> Result<Reservation<'m>, HostError> {
    // A file that cannot be examined holds nothing; the read itself reports why.
    let size = fs::metadata(&req.path).ok().filter(fs::Metadata::is_file).map_or(0, |meta| meta.len());
    let need = match req.part {
        None => {
            if size > limit.bytes() {
                return Err(limit.violation(
                    size,
                    format!("`{}` is {size} bytes, over the limit of {} KB per read", req.shown, limit.kb),
                    read_hint(limit),
                ));
            }
            size
        }
        Some((_, Some(length))) if length > limit.bytes() => {
            return Err(limit.violation(
                length,
                format!("a part of {length} bytes is over the limit of {} KB per read", limit.kb),
                read_hint(limit),
            ));
        }
        Some((offset, length)) => length.unwrap_or(limit.bytes()).min(size.saturating_sub(offset)),
    };
    task.reserve(need).map_err(|full| no_bytes_left(full, &req.shown))
}

/// Why a whole file was not read to its end.
enum Stopped {
    Io(io::Error),
    /// It has more than this many bytes.
    TooLarge(u64),
    Budget(Exhausted),
}

/// How much more of a file that grew is held at a time.
const GROW_BYTES: u64 = 64 * 1024;

/// Reads to the end of `file`, which can hold more than when its size was looked up: what is read
/// beyond the reservation is reserved first, except for the one byte that tells whether there is any.
fn read_whole(file: &mut fs::File, max: u64, held: &mut Reservation<'_>) -> Result<Vec<u8>, Stopped> {
    let mut bytes = Vec::new();
    loop {
        let room = held.held().min(max) - bytes.len() as u64;
        let read = Read::by_ref(file).take(room).read_to_end(&mut bytes);
        held.spend(bytes.len() as u64);
        read.map_err(Stopped::Io)?;
        let mut next = Vec::new();
        Read::by_ref(file).take(1).read_to_end(&mut next).map_err(Stopped::Io)?;
        if next.is_empty() {
            return Ok(bytes);
        }
        let len = bytes.len() as u64;
        if len >= max {
            return Err(Stopped::TooLarge(len + 1));
        }
        held.grow(GROW_BYTES.min(max - len)).map_err(Stopped::Budget)?;
        bytes.append(&mut next);
        held.spend(bytes.len() as u64);
    }
}

/// Reads a part, the `asked` bytes after `lead`, and what lies around it. The bytes of the part that
/// were read are charged, whatever becomes of them; those around it, which only help to find
/// secrets and the ends of characters, are not.
pub(crate) fn read_window(
    mut file: impl Read,
    lead: usize,
    asked: usize,
    held: &mut Reservation<'_>,
) -> io::Result<Vec<u8>> {
    let mut window = Vec::new();
    let read = file.read_to_end(&mut window);
    held.spend(window.len().saturating_sub(lead).min(asked) as u64);
    read.map(|_| window)
}

pub fn read_body(
    limit: FileLimit,
    redactor: &Redactor,
    seen: &SeenFiles,
    req: ReadReq,
    mut held: Reservation<'_>,
) -> Result<Value, HostError> {
    let fail = |what: &str, e| io_error("fs.read", &format!("{what} `{}`", req.shown), e);
    let mut file =
        open_nonblocking(OpenOptions::new().read(true), &req.path).map_err(|e| fail("cannot open", e))?;
    let meta = file.metadata().map_err(|e| fail("cannot stat", e))?;
    if meta.is_dir() {
        return Err(directory("fs.read", &req.shown));
    }
    if !meta.is_file() {
        return Err(not_regular("fs.read", &req.shown));
    }
    let not_utf8 = |detail: String| {
        HostError::new(format!(
            "fs.read: `{}` is not valid UTF-8 text ({detail}); fs.read does not decode binary files",
            req.shown
        ))
    };
    let Some((offset, length)) = req.part else {
        let bytes = read_whole(&mut file, limit.bytes(), &mut held).map_err(|why| match why {
            Stopped::Io(e) => fail("cannot read", e),
            // The file grew after the budget check.
            Stopped::TooLarge(len) => limit.violation(
                len,
                format!("`{}` is over the limit of {} KB per read", req.shown, limit.kb),
                read_hint(limit),
            ),
            Stopped::Budget(full) => no_bytes_left(full, &req.shown),
        })?;
        let text = String::from_utf8(bytes)
            .map_err(|e| not_utf8(format!("invalid byte at offset {}", e.utf8_error().valid_up_to())))?;
        seen.whole(&req.path, Some(&meta), text.as_bytes());
        // A redacted whole read is `{ text, redacted: true }`; an unredacted one stays a string.
        return Ok(match redactor.redact_part(text.as_bytes(), 0..text.len()) {
            None => Value::String(text),
            Some(out) => json!({ "text": String::from_utf8_lossy(&out), "redacted": true }),
        });
    };

    let total = meta.len();
    let offset = offset.min(total);
    let target_end = offset.saturating_add(length.unwrap_or(limit.bytes())).min(total);
    // More than was held only when the file grew after the budget check.
    while held.held() < target_end - offset {
        let more = target_end - offset - held.held();
        held.grow(more).map_err(|full| no_bytes_left(full, &req.shown))?;
    }
    // The window is widened by one byte past the end, to see whether the cut lands inside a
    // character, and by `pad` on both sides, so a secret that straddles an edge of the part is
    // still found whole and every fragment of it can be replaced.
    let pad = redactor.max_secret_len().saturating_sub(1) as u64;
    let window_start = offset.saturating_sub(pad);
    let window_end = target_end.saturating_add(1).saturating_add(pad).min(total);
    file.seek(SeekFrom::Start(window_start)).map_err(|e| fail("cannot seek in", e))?;
    let (lead, asked) = ((offset - window_start) as usize, (target_end - offset) as usize);
    let window = read_window(file.take(window_end - window_start), lead, asked, &mut held)
        .map_err(|e| fail("cannot read", e))?;
    if window.len() < lead + asked {
        return Err(HostError::new(format!(
            "fs.read: `{}` became shorter while it was read; read it again",
            req.shown
        )));
    }
    let is_continuation = |b: u8| b & 0xC0 == 0x80;
    let mut start = lead;
    while start < window.len().min(lead + 3) && is_continuation(window[start]) {
        start += 1;
    }
    let mut end = lead + asked;
    let mut back = 0;
    while end > start && end < window.len() && is_continuation(window[end]) && back < 3 {
        end -= 1;
        back += 1;
    }
    let end = end.max(start);
    let raw = std::str::from_utf8(&window[start..end]).map_err(|e| {
        not_utf8(format!("invalid byte at offset {}", window_start + (start + e.valid_up_to()) as u64))
    })?;
    let real_offset = window_start + start as u64;
    let (text, redacted) = match redactor.redact_part(&window, start..end) {
        None => (raw.to_owned(), false),
        Some(out) => (String::from_utf8_lossy(&out).into_owned(), true),
    };
    let mut result = json!({
        "text": text,
        "offset": real_offset,
        "bytes": end - start,
        "total_bytes": total,
        "eof": real_offset + (end - start) as u64 >= total,
    });
    if redacted {
        result["redacted"] = json!(true);
    }
    seen.part(&req.path, &meta, limit.bytes());
    Ok(result)
}

fn directory(function: &str, shown: &str) -> HostError {
    HostError::new(format!("{function}: `{shown}` is a directory. Use tools.fs.list to list its entries."))
}

fn not_regular(function: &str, shown: &str) -> HostError {
    HostError::new(format!(
        "{function}: `{shown}` is not a regular file (FIFO, socket or device); scripts may only use regular files and directories"
    ))
}

// fs.write

pub struct WriteReq {
    pub path: PathBuf,
    shown: String,
    content: String,
}

pub fn write_policy(sb: &Sandbox, args: &Value) -> Result<WriteReq, HostError> {
    let a = Args::parse(&WRITE, args)?;
    let (raw, content) = (a.string("path")?, a.string("content")?);
    let path = sb.check_write(&raw, true)?;
    Ok(WriteReq { shown: sb.display(&path), path, content })
}

/// Holds the size of the content.
pub fn write_budget<'m>(
    limit: FileLimit,
    task: &'m Meter,
    req: &WriteReq,
) -> Result<Reservation<'m>, HostError> {
    let len = req.content.len() as u64;
    if len > limit.bytes() {
        return Err(limit.violation(
            len,
            format!(
                "content for `{}` is {len} bytes, over the limit of {} KB per write",
                req.shown, limit.kb
            ),
            format!(
                "Write at most {} bytes per call; split the content across several files.",
                limit.bytes()
            ),
        ));
    }
    task.reserve(len).map_err(|full| {
        let Exhausted { limit, left, .. } = full;
        full.violation(
            format!(
                "writing {len} bytes to `{}` would pass the limit of {limit} MB per task; {left} bytes are left",
                req.shown
            ),
            "Every write counts in full, also over an existing file. Write only what is still needed, or finish \
             and say what is missing."
                .into(),
        )
        .into()
    })
}

/// Count the bytes that reached the file, even on a short write, for the budget and rollback.
fn write_counted(file: &mut fs::File, content: &[u8], done: &mut usize) -> io::Result<()> {
    while *done < content.len() {
        match file.write(&content[*done..]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => *done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Sets `changed` once something in the project is another than before, also when the call fails after that.
pub fn write_body(
    seen: &SeenFiles,
    req: WriteReq,
    mut held: Reservation<'_>,
    changed: &Cell<bool>,
) -> Result<Value, HostError> {
    let unchanged = |e| req.unchanged(e);
    if let Some(parent) = req.path.parent().filter(|dir| !dir.is_dir()) {
        let missing = |dir: &&Path| fs::symlink_metadata(dir).is_err();
        let top = parent.ancestors().take_while(missing).last();
        let made = fs::create_dir_all(parent);
        changed.set(top.is_some_and(|dir| !missing(&dir)));
        made.map_err(|e| req.not_created(e))?;
    }
    // For a clear message: a FIFO without a reader would only fail to open with ENXIO.
    if let Ok(meta) = fs::symlink_metadata(&req.path) {
        if meta.is_dir() {
            return Err(directory("fs.write", &req.shown));
        }
        if is_special(&meta) {
            return Err(not_regular("fs.write", &req.shown));
        }
        seen.check("fs.write", &req.path, &req.shown, Some(&meta))?;
    }
    // A writable parent alone must not grant writes to a read-only file. Check the descriptor
    // without truncating or creating the destination, even when we expect to replace it.
    let original = match open_nonblocking(OpenOptions::new().write(true), &req.path) {
        Ok(file) => {
            let meta = file.metadata().map_err(unchanged)?;
            if !meta.is_file() {
                return Err(not_regular("fs.write", &req.shown));
            }
            Some((file, meta))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(unchanged(e)),
    };
    let mut written = 0;
    let result = replace_file(seen, &req, original.as_ref().map(|(_, meta)| meta), &mut written);
    let version = match (result, original) {
        (Ok(meta), _) => {
            changed.set(true);
            meta
        }
        (Err(ReplaceError::Refused(e)), _) => return Err(e),
        // A hard link can also name a protected file. Never write through it.
        (Err(ReplaceError::Unavailable(_)), Some((mut file, meta))) if meta.nlink() == 1 => {
            let _lock = lock_parent(&req.path);
            seen.check("fs.write", &req.path, &req.shown, None)?;
            changed.set(true);
            write_in_place(seen, &req, &mut file, &meta, &mut held, written)?;
            file.metadata().ok()
        }
        (Err(ReplaceError::Unavailable(e) | ReplaceError::Failed(e)), old) => {
            held.spend(written as u64);
            return Err(if old.is_none() { req.not_created(e) } else { unchanged(e) });
        }
    };
    held.spend(req.content.len() as u64);
    // Stat the descriptor under the directory lock, hash our bytes after releasing it.
    seen.whole(&req.path, version.as_ref(), req.content.as_bytes());
    Ok(json!({ "bytes": req.content.len() }))
}

impl WriteReq {
    fn unchanged(&self, error: io::Error) -> HostError {
        HostError::new(format!("fs.write: cannot write `{}`: {error}. The file is unchanged.", self.shown))
    }

    fn not_created(&self, error: io::Error) -> HostError {
        let shown = &self.shown;
        HostError::new(format!("fs.write: cannot write `{shown}`: {error}. No destination file was created."))
    }
}

enum ReplaceError {
    Unavailable(io::Error),
    Failed(io::Error),
    Refused(HostError),
}

impl From<io::Error> for ReplaceError {
    fn from(e: io::Error) -> Self {
        Self::Failed(e)
    }
}

/// Only a failure to create or rename the sibling can justify trying in place. In
/// particular a write error, including a full disk, must leave the original alone.
fn sibling_error(e: io::Error) -> ReplaceError {
    match e.kind() {
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem | io::ErrorKind::ResourceBusy => {
            ReplaceError::Unavailable(e)
        }
        _ => ReplaceError::Failed(e),
    }
}

fn replace_file(
    seen: &SeenFiles,
    req: &WriteReq,
    old: Option<&fs::Metadata>,
    done: &mut usize,
) -> Result<Option<fs::Metadata>, ReplaceError> {
    const KEEP_MODE: u32 = 0o1777; // Permissions and sticky bit, never set-id.
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let temp = req.path.with_file_name(format!(".ader-{}-{nanos}.tmp", std::process::id()));
    // `create_new` never opens an existing path, so nothing planted there is written to.
    let mode = if old.is_some() { 0o600 } else { 0o666 };
    let mut file = open_nonblocking(OpenOptions::new().write(true).create_new(true).mode(mode), &temp)
        .map_err(sibling_error)?;
    let result = (|| {
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::other("temporary file is not a regular file").into());
        }
        if old.is_some_and(|m| (m.uid(), m.gid()) != (meta.uid(), meta.gid())) {
            return Err(ReplaceError::Unavailable(io::Error::other(
                "replacing this file would change its owner or group",
            )));
        }
        write_counted(&mut file, req.content.as_bytes(), done)?;
        if let Some(old) = old {
            // Apply after creation so the umask cannot remove any of the original bits.
            file.set_permissions(fs::Permissions::from_mode(old.mode() & KEEP_MODE))?;
        }
        let _lock = lock_parent(&req.path);
        seen.check("fs.write", &req.path, &req.shown, None).map_err(ReplaceError::Refused)?;
        fs::rename(&temp, &req.path).map_err(sibling_error)?;
        Ok(file.metadata().ok())
    })();
    if result.is_err() {
        fs::remove_file(&temp).map_err(|e| {
            io::Error::other(format!("cannot remove temporary file `{}`: {e}", temp.display()))
        })?;
    }
    result
}

/// Save only the bytes the write can overwrite. The tail remains intact until every byte
/// has been written, so a failed write only needs the overwritten prefix and the old length.
fn write_in_place(
    seen: &SeenFiles,
    req: &WriteReq,
    file: &mut fs::File,
    meta: &fs::Metadata,
    held: &mut Reservation<'_>,
    written: usize,
) -> Result<(), HostError> {
    held.spend(written as u64);
    let unchanged = |e| req.unchanged(e);
    let len = req.content.len() as u64;
    let mut saved = vec![0; meta.len().min(len) as usize];
    if !saved.is_empty() {
        let mut reader = open_regular(OpenOptions::new().read(true), &req.path).map_err(unchanged)?;
        let current = reader.metadata().map_err(unchanged)?;
        if (current.dev(), current.ino()) != (meta.dev(), meta.ino()) {
            return Err(unchanged(io::Error::other("the file changed before writing")));
        }
        reader.read_exact(&mut saved).map_err(unchanged)?;
    }
    if file.metadata().map_err(unchanged)?.nlink() != 1 {
        return Err(unchanged(io::Error::other("the file gained another link")));
    }
    seen.check("fs.write", &req.path, &req.shown, None).inspect_err(|_| held.spend(0))?;
    let mut done = 0;
    let write = write_counted(file, req.content.as_bytes(), &mut done).and_then(|()| file.set_len(len));
    if let Err(e) = write {
        // A failed rename already charged the full content. Count a retry only once.
        held.spend(written.max(done) as u64);
        let restore = file.write_all_at(&saved[..saved.len().min(done)], 0);
        let truncate = if done as u64 > meta.len() { file.set_len(meta.len()) } else { Ok(()) };
        if let Err(why) = restore.and(truncate) {
            return Err(HostError::new(format!(
                "fs.write: cannot write `{}`: {e}. Restoring it failed: {why}. The file may be damaged.",
                req.shown
            )));
        }
        return Err(unchanged(e));
    }
    Ok(())
}

// fs.remove

pub struct RemoveReq {
    pub path: PathBuf,
    shown: String,
}

pub fn remove_policy(sb: &Sandbox, args: &Value) -> Result<RemoveReq, HostError> {
    let a = Args::parse(&REMOVE, args)?;
    let path = sb.check_write(&a.string("path")?, false)?;
    Ok(RemoveReq { shown: sb.display(&path), path })
}

pub fn remove_body(seen: &SeenFiles, req: RemoveReq) -> Result<Value, HostError> {
    let _lock = lock_parent(&req.path);
    let meta = fs::symlink_metadata(&req.path)
        .map_err(|e| io_error("fs.remove", &format!("cannot remove `{}`", req.shown), e))?;
    if is_special(&meta) {
        return Err(not_regular("fs.remove", &req.shown));
    }
    seen.check("fs.remove", &req.path, &req.shown, Some(&meta))?;
    let result = if meta.is_dir() { fs::remove_dir(&req.path) } else { fs::remove_file(&req.path) };
    result.map_err(|e| {
        let note = if meta.is_dir() { " (only empty directories can be removed)" } else { "" };
        io_error("fs.remove", &format!("cannot remove `{}`{note}", req.shown), e)
    })?;
    seen.removed(&req.path);
    Ok(json!({ "removed": true }))
}

/// A FIFO, socket or device. Symlinks are not special: remove and rename act on the link.
fn is_special(meta: &fs::Metadata) -> bool {
    let kind = meta.file_type();
    !(kind.is_file() || kind.is_dir() || kind.is_symlink())
}

// fs.rename

pub struct RenameReq {
    pub from: PathBuf,
    pub to: PathBuf,
    shown: String,
}

pub fn rename_policy(sb: &Sandbox, args: &Value) -> Result<RenameReq, HostError> {
    let a = Args::parse(&RENAME, args)?;
    let (raw_from, raw_to) = (a.string("from")?, a.string("to")?);
    let (from, to) = sb.check_rename(&raw_from, &raw_to)?;
    Ok(RenameReq { shown: format!("{} -> {}", sb.display(&from), sb.display(&to)), from, to })
}

/// Sets `changed` unless it failed and left nothing behind.
pub fn rename_body(
    sb: &Sandbox,
    seen: &SeenFiles,
    req: RenameReq,
    changed: &Cell<bool>,
) -> Result<Value, HostError> {
    let fail = |e| io_error("fs.rename", &format!("cannot rename {}", req.shown), e);
    let source = fs::symlink_metadata(&req.from).map_err(|e| {
        io_error("fs.rename", &format!("cannot access source `{}`", sb.display(&req.from)), e)
    })?;
    if is_special(&source) {
        return Err(not_regular("fs.rename", &req.shown));
    }

    // On failure remove only empty directories that this call actually created.
    let mut missing = Vec::new();
    for dir in req.to.ancestors().skip(1) {
        if dir.try_exists().map_err(fail)? {
            break;
        }
        missing.push(dir);
    }
    let mut created = Vec::new();
    changed.set(true);
    let result: Result<(), HostError> = (|| {
        for dir in missing.into_iter().rev() {
            fs::create_dir(dir).map_err(fail)?;
            created.push(dir);
        }
        let _lock = lock_parent(&req.to);
        seen.check("fs.rename", &req.to, &sb.display(&req.to), None)?;
        fs::rename(&req.from, &req.to).map_err(fail)?;
        seen.renamed(&req.from, &req.to, &source);
        Ok(())
    })();
    if let Err(error) = result {
        for dir in created.into_iter().rev() {
            fs::remove_dir(dir).map_err(|e| {
                HostError::new(format!(
                    "{}. Cannot remove new directory `{}`: {e}",
                    error.message,
                    dir.display()
                ))
            })?;
        }
        changed.set(false);
        return Err(error);
    }
    sb.git.renamed(&req.from, &req.to);
    Ok(json!({ "renamed": true }))
}

// fs.list

pub struct ListReq {
    pub path: PathBuf,
    shown: String,
    recursive: bool,
}

pub fn list_policy(sb: &Sandbox, args: &Value) -> Result<ListReq, HostError> {
    let a = Args::parse(&LIST, args)?;
    let raw = a.opt_string("path")?.unwrap_or_else(|| ".".into());
    let recursive = a.opt_bool("recursive")?.unwrap_or(false);
    let path = sb.check_read(&raw)?;
    Ok(ListReq { shown: sb.display(&path), path, recursive })
}

/// Ignore files the `ignore` crate reads in a directory. It opens them with a blocking open,
/// so a FIFO named like one would stall the listing.
const IGNORE_FILES: [&str; 3] = [".gitignore", ".ignore", ".git/info/exclude"];

/// Whether every ignore file of `dir` is missing or a regular file (not a link to one).
pub(crate) fn ignore_files_are_safe(dir: &Path) -> bool {
    IGNORE_FILES.iter().all(|name| match fs::symlink_metadata(dir.join(name)) {
        Ok(meta) => meta.is_file(),
        // `.git` of a submodule is a file: there is no `.git/info/exclude` below it.
        Err(e) => matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory),
    })
}

/// Stops a walk through a directory that outlived the script or whose task was cancelled.
pub(crate) fn check_alive(function: &str, ctx: &CallContext<'_>) -> Result<(), HostError> {
    if ctx.is_cancelled() {
        return Err(HostError::new(format!("{function}: cancelled")));
    }
    if Instant::now() >= ctx.deadline {
        return Err(HostError::new(format!("{function}: stopped at the script's time limit")));
    }
    Ok(())
}

/// `deny` tells what is left out; the result says how many entries that were.
pub fn list_body(
    sb: &Sandbox,
    req: ListReq,
    deny: Option<Listing>,
    ctx: &CallContext<'_>,
) -> Result<Value, HostError> {
    let fail =
        |e: &dyn std::fmt::Display| HostError::new(format!("fs.list: cannot list `{}`: {e}", req.shown));
    let mut found: Vec<(String, PathBuf, bool)> = Vec::new();
    // A denied directory counts as one entry: it is not entered.
    let denied = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&denied);
    let left_out = move |path: &Path| {
        let out = deny.as_ref().is_some_and(|deny| deny.leaves_out(path));
        count.fetch_add(u64::from(out), Ordering::Relaxed);
        out
    };
    // The walker comes back only with an entry its filter lets through. So the filter leaves out
    // directories alone, and none once the time is over; files are left out where every one is
    // preceded by a look at cancel and deadline.
    let (dir_left_out, deadline) = (left_out.clone(), ctx.deadline);
    // The crate also reads the ignore files of every directory above the start, so those count.
    let walkable = req.recursive && req.path.ancestors().all(ignore_files_are_safe);
    if walkable {
        // A directory whose ignore file is not a regular file is listed but not entered: the
        // check runs before the crate looks into the directory.
        let unsafe_dirs = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&unsafe_dirs);
        let walker = WalkBuilder::new(&req.path)
            .hidden(false)
            .parents(false)
            .git_global(false)
            .require_git(false)
            .filter_entry(move |e| {
                if e.depth() == 0 {
                    return true;
                }
                let is_dir = e.file_type().is_some_and(|t| t.is_dir());
                if e.file_name() == ".git"
                    || (is_dir && (Instant::now() >= deadline || dir_left_out(e.path())))
                {
                    return false;
                }
                if is_dir && !ignore_files_are_safe(e.path()) {
                    if let Ok(mut dirs) = record.lock() {
                        dirs.push(e.path().to_path_buf());
                    }
                    return false;
                }
                true
            })
            .build();
        for entry in walker {
            check_alive("fs.list", ctx)?;
            let entry = entry.map_err(|e| fail(&e))?;
            if entry.depth() == 0 {
                continue;
            }
            let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
            if is_dir || !left_out(entry.path()) {
                found.push((sb.display(entry.path()), entry.into_path(), is_dir));
            }
        }
        check_alive("fs.list", ctx)?;
        let entered_not = unsafe_dirs.lock().map(|dirs| dirs.clone()).unwrap_or_default();
        found.extend(entered_not.into_iter().map(|path| (sb.display(&path), path, true)));
    } else {
        for entry in fs::read_dir(&req.path).map_err(|e| fail(&e))? {
            check_alive("fs.list", ctx)?;
            let entry = entry.map_err(|e| fail(&e))?;
            // A recursive listing that cannot use the ignore files is its first level only.
            if (req.recursive && entry.file_name() == ".git") || left_out(&entry.path()) {
                continue;
            }
            let is_dir = entry.file_type().map_err(|e| fail(&e))?.is_dir();
            found.push((sb.display(&entry.path()), entry.path(), is_dir));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    let total = found.len();
    found.truncate(MAX_LIST_ENTRIES);
    let entries = found
        .into_iter()
        .map(|(shown, path, is_dir)| {
            let size = if is_dir { 0 } else { fs::symlink_metadata(&path).map_err(|e| fail(&e))?.len() };
            Ok(json!({ "path": shown, "type": if is_dir { "dir" } else { "file" }, "size": size }))
        })
        .collect::<Result<Vec<_>, HostError>>()?;
    let mut result = json!({ "entries": entries, "truncated": total > MAX_LIST_ENTRIES });
    if total > MAX_LIST_ENTRIES {
        result["total"] = json!(total);
    }
    let denied = denied.load(Ordering::Relaxed);
    if denied > 0 {
        result["denied"] = json!(denied);
    }
    Ok(result)
}
