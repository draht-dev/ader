//! `fs.*` host functions. Each is split into policy, budget and body for the pipeline.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use ader_engine::{CallContext, HostError};
use ader_hooks::{open_nonblocking, open_regular, Redactor, Violation, ViolationKind};
use ignore::WalkBuilder;
use serde_json::{json, Value};

use crate::args::{Args, Spec};
use crate::paths::Sandbox;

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
    path: PathBuf,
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

pub fn read_budget(limit: FileLimit, req: &ReadReq) -> Result<(), HostError> {
    match req.part {
        None => {
            let Ok(meta) = fs::metadata(&req.path) else { return Ok(()) };
            if meta.is_file() && meta.len() > limit.bytes() {
                return Err(limit.violation(
                    meta.len(),
                    format!(
                        "`{}` is {} bytes, over the limit of {} KB per read",
                        req.shown,
                        meta.len(),
                        limit.kb
                    ),
                    read_hint(limit),
                ));
            }
        }
        Some((_, Some(length))) if length > limit.bytes() => {
            return Err(limit.violation(
                length,
                format!("a part of {length} bytes is over the limit of {} KB per read", limit.kb),
                read_hint(limit),
            ));
        }
        Some(_) => {}
    }
    Ok(())
}

pub fn read_body(limit: FileLimit, redactor: &Redactor, req: ReadReq) -> Result<Value, HostError> {
    let fail = |what: &str, e| io_error("fs.read", &format!("{what} `{}`", req.shown), e);
    let mut file =
        open_nonblocking(OpenOptions::new().read(true), &req.path).map_err(|e| fail("cannot open", e))?;
    let meta = file.metadata().map_err(|e| fail("cannot stat", e))?;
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
        let mut bytes = Vec::new();
        (&mut file).take(limit.bytes() + 1).read_to_end(&mut bytes).map_err(|e| fail("cannot read", e))?;
        if bytes.len() as u64 > limit.bytes() {
            // The file grew after the budget check.
            return Err(limit.violation(
                bytes.len() as u64,
                format!("`{}` is over the limit of {} KB per read", req.shown, limit.kb),
                read_hint(limit),
            ));
        }
        let text = String::from_utf8(bytes)
            .map_err(|e| not_utf8(format!("invalid byte at offset {}", e.utf8_error().valid_up_to())))?;
        // A redacted whole read is `{ text, redacted: true }`; an unredacted one stays a string.
        return Ok(match redactor.redact_part(text.as_bytes(), 0..text.len()) {
            None => Value::String(text),
            Some(out) => json!({ "text": String::from_utf8_lossy(&out), "redacted": true }),
        });
    };

    let total = meta.len();
    let offset = offset.min(total);
    let target_end = offset.saturating_add(length.unwrap_or(limit.bytes())).min(total);
    // The window is widened by one byte past the end, to see whether the cut lands inside a
    // character, and by `pad` on both sides, so a secret that straddles an edge of the part is
    // still found whole and every fragment of it can be replaced.
    let pad = redactor.max_secret_len().saturating_sub(1) as u64;
    let window_start = offset.saturating_sub(pad);
    let window_end = target_end.saturating_add(1).saturating_add(pad).min(total);
    file.seek(SeekFrom::Start(window_start)).map_err(|e| fail("cannot seek in", e))?;
    let mut window = Vec::new();
    file.take(window_end - window_start).read_to_end(&mut window).map_err(|e| fail("cannot read", e))?;

    let lead = (offset - window_start) as usize;
    let is_continuation = |b: u8| b & 0xC0 == 0x80;
    let mut start = lead;
    while start < window.len().min(lead + 3) && is_continuation(window[start]) {
        start += 1;
    }
    let mut end = lead + (target_end - offset) as usize;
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
    Ok(result)
}

fn not_regular(function: &str, shown: &str) -> HostError {
    HostError::new(format!(
        "{function}: `{shown}` is not a regular file (FIFO, socket or device); scripts may only use regular files and directories"
    ))
}

// fs.write

pub struct WriteReq {
    path: PathBuf,
    shown: String,
    content: String,
}

pub fn write_policy(sb: &Sandbox, args: &Value) -> Result<WriteReq, HostError> {
    let a = Args::parse(&WRITE, args)?;
    let (raw, content) = (a.string("path")?, a.string("content")?);
    let path = sb.check_write(&raw, true)?;
    Ok(WriteReq { shown: sb.display(&path), path, content })
}

pub fn write_budget(limit: FileLimit, req: &WriteReq) -> Result<(), HostError> {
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
    Ok(())
}

pub fn write_body(req: WriteReq) -> Result<Value, HostError> {
    let fail = |e| io_error("fs.write", &format!("cannot write `{}`", req.shown), e);
    if let Some(parent) = req.path.parent() {
        fs::create_dir_all(parent).map_err(fail)?;
    }
    // For a clear message: a FIFO without a reader would only fail to open with ENXIO.
    if fs::symlink_metadata(&req.path).is_ok_and(|meta| is_special(&meta)) {
        return Err(not_regular("fs.write", &req.shown));
    }
    // Not truncated on open: opening a FIFO for writing must not block, and the type is
    // checked on the descriptor before anything is cut (this also covers a swap after the check).
    let mut file = open_nonblocking(OpenOptions::new().write(true).create(true), &req.path).map_err(fail)?;
    let meta = file.metadata().map_err(fail)?;
    if !meta.is_file() {
        return Err(not_regular("fs.write", &req.shown));
    }
    if meta.nlink() > 1 {
        // Another name leads to this file (a hard link, possibly to one the path rules protect):
        // writing through would change it too. A new file takes this name instead.
        drop(file);
        replace_file(&req.path, meta.mode() & 0o777, req.content.as_bytes()).map_err(fail)?;
    } else {
        file.set_len(0).map_err(fail)?;
        file.write_all(req.content.as_bytes()).map_err(fail)?;
    }
    Ok(json!({ "bytes": req.content.len() }))
}

/// Writes `content` to a new file next to `path` and renames it over `path`.
fn replace_file(path: &Path, mode: u32, content: &[u8]) -> io::Result<()> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let temp = path.with_file_name(format!(".{name}.ader-{}-{nanos}.tmp", std::process::id()));
    // `create_new` never opens an existing path, so nothing planted there is written to.
    let mut file = open_regular(OpenOptions::new().write(true).create_new(true).mode(mode), &temp)?;
    let written = file.write_all(content).and_then(|()| fs::rename(&temp, path));
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

// fs.remove

pub struct RemoveReq {
    path: PathBuf,
    shown: String,
}

pub fn remove_policy(sb: &Sandbox, args: &Value) -> Result<RemoveReq, HostError> {
    let a = Args::parse(&REMOVE, args)?;
    let path = sb.check_write(&a.string("path")?, false)?;
    Ok(RemoveReq { shown: sb.display(&path), path })
}

pub fn remove_body(req: RemoveReq) -> Result<Value, HostError> {
    let meta = fs::symlink_metadata(&req.path)
        .map_err(|e| io_error("fs.remove", &format!("cannot remove `{}`", req.shown), e))?;
    if is_special(&meta) {
        return Err(not_regular("fs.remove", &req.shown));
    }
    let result = if meta.is_dir() { fs::remove_dir(&req.path) } else { fs::remove_file(&req.path) };
    result.map_err(|e| {
        let note = if meta.is_dir() { " (only empty directories can be removed)" } else { "" };
        io_error("fs.remove", &format!("cannot remove `{}`{note}", req.shown), e)
    })?;
    Ok(json!({ "removed": true }))
}

/// A FIFO, socket or device. Symlinks are not special: remove and rename act on the link.
fn is_special(meta: &fs::Metadata) -> bool {
    let kind = meta.file_type();
    !(kind.is_file() || kind.is_dir() || kind.is_symlink())
}

// fs.rename

pub struct RenameReq {
    from: PathBuf,
    to: PathBuf,
    shown: String,
}

pub fn rename_policy(sb: &Sandbox, args: &Value) -> Result<RenameReq, HostError> {
    let a = Args::parse(&RENAME, args)?;
    let (raw_from, raw_to) = (a.string("from")?, a.string("to")?);
    let (from, to) = (sb.check_write(&raw_from, false)?, sb.check_write(&raw_to, false)?);
    Ok(RenameReq { shown: format!("{} -> {}", sb.display(&from), sb.display(&to)), from, to })
}

pub fn rename_body(req: RenameReq) -> Result<Value, HostError> {
    let fail = |e| io_error("fs.rename", &format!("cannot rename {}", req.shown), e);
    if fs::symlink_metadata(&req.from).is_ok_and(|meta| is_special(&meta)) {
        return Err(not_regular("fs.rename", &req.shown));
    }
    if let Some(parent) = req.to.parent() {
        fs::create_dir_all(parent).map_err(fail)?;
    }
    fs::rename(&req.from, &req.to).map_err(fail)?;
    Ok(json!({ "renamed": true }))
}

// fs.list

pub struct ListReq {
    path: PathBuf,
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

/// Stops a listing that outlived the script or whose task was cancelled.
fn check_alive(ctx: &CallContext<'_>) -> Result<(), HostError> {
    if ctx.cancel.load(Ordering::Relaxed) {
        return Err(HostError::new("fs.list: cancelled"));
    }
    if Instant::now() >= ctx.deadline {
        return Err(HostError::new("fs.list: stopped at the script's time limit"));
    }
    Ok(())
}

pub fn list_body(sb: &Sandbox, req: ListReq, ctx: &CallContext<'_>) -> Result<Value, HostError> {
    let fail =
        |e: &dyn std::fmt::Display| HostError::new(format!("fs.list: cannot list `{}`: {e}", req.shown));
    let mut found: Vec<(String, PathBuf, bool)> = Vec::new();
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
                if e.file_name() == ".git" {
                    return false;
                }
                if e.file_type().is_some_and(|t| t.is_dir()) && !ignore_files_are_safe(e.path()) {
                    if let Ok(mut dirs) = record.lock() {
                        dirs.push(e.path().to_path_buf());
                    }
                    return false;
                }
                true
            })
            .build();
        for entry in walker {
            check_alive(ctx)?;
            let entry = entry.map_err(|e| fail(&e))?;
            if entry.depth() == 0 {
                continue;
            }
            let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
            found.push((sb.display(entry.path()), entry.into_path(), is_dir));
        }
        let entered_not = unsafe_dirs.lock().map(|dirs| dirs.clone()).unwrap_or_default();
        found.extend(entered_not.into_iter().map(|path| (sb.display(&path), path, true)));
    } else {
        for entry in fs::read_dir(&req.path).map_err(|e| fail(&e))? {
            check_alive(ctx)?;
            let entry = entry.map_err(|e| fail(&e))?;
            // A recursive listing that cannot use the ignore files is its first level only.
            if req.recursive && entry.file_name() == ".git" {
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
    Ok(result)
}
