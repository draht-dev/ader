//! `ader trust`: what a project asks for beyond what the user allows, and the section of the global file that allows it
//! (docs/config.md). Without that a cloned repository or another branch would start programs by asking for them.

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use rustix::fs::{flock, FlockOperation};
use rustix::io::Errno;
use toml_edit::{Array, DocumentMut, Item, Table, TableLike, Value};

use crate::layer::{backend_name, check_lookup, paths_within};
use crate::net::hosts_within;
use crate::project::{self, SECTION};
use crate::toolchain::Places;
use crate::{
    layered, read_file, read_project, Config, ConfigError, GitAccess, Layer, SandboxBackend, MAX_FILE_BYTES,
};

const EXEC: &str = "allow.exec";
const BACKEND: &str = "sandbox.backend";
/// What `ader trust` can allow. All other limits are for the user to change by hand.
const ASKABLE: [&str; 7] =
    ["allow.read", "allow.write", EXEC, "allow.net", crate::env_files::KEY, BACKEND, crate::git::KEY];
/// How long another `ader trust` may take to write.
const PATIENCE: Duration = Duration::from_secs(2);
pub(crate) const HOW: &str =
    "`ader trust` shows what this project asks for and can allow it for this project only";

pub(crate) fn can_allow(field: &str) -> bool {
    ASKABLE.contains(&field)
}

/// A project file starts no programs by itself and does not switch the sandbox off by itself, also where the global file
/// does not mention them. Where it does, [`crate::layer::narrow`] compares the two.
pub(crate) fn check(
    global: Option<&Layer>,
    global_path: Option<&Path>,
    project: &Layer,
    project_path: &Path,
) -> Result<(), ConfigError> {
    let off = project.config.sandbox.backend == SandboxBackend::Off;
    let asks = [
        (EXEC, !project.config.allow.exec.is_empty(), "allow programs", "list them in `exec` under [allow]"),
        (BACKEND, off, "switch the sandbox off", "set `backend = \"off\"` under [sandbox]"),
    ];
    for (key, asked, what, by_hand) in asks {
        let decided = global.is_some_and(|g| g.set.contains_key(key));
        let Some(line) = project.set.get(key).filter(|_| asked && !decided) else { continue };
        let file = global_path.map_or(String::new(), |p| format!(" {}", p.display()));
        return Err(ConfigError {
            path: project_path.to_path_buf(),
            line: *line,
            field: Some(key.to_owned()),
            message: format!(
                "a project file cannot {what} by itself: {HOW}; for all projects, {by_hand} in the global file{file}"
            ),
            loosens: true,
            global_lookup: false,
        });
    }
    Ok(())
}

/// Something a project asks for and the user has not allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    /// Dotted key, as `allow.exec`.
    pub field: String,
    /// Only what is new.
    pub values: Vec<String>,
}

/// The answer to [`ask`]. Nothing is written before [`Trust::save`].
#[derive(Debug)]
pub struct Trust {
    /// The folder the project is known by. In a worktree it is the one of the main checkout.
    pub project: PathBuf,
    /// Empty when the project asks for nothing that the user has not allowed.
    pub asks: Vec<Ask>,
    /// The lines that allow it.
    pub section: String,
    file: PathBuf,
    /// The global file as it was read, and as it will be.
    before: Option<String>,
    after: String,
}

/// Compares the project in `root` with the global file. An error is one that allowing cannot solve.
pub fn ask(global_file: &Path, root: &Path) -> Result<Trust, ConfigError> {
    let asked = read_project(root, Some(global_file))?;
    check_lookup(global_file)?;
    let before = read_file(global_file, global_file)?;
    let project = project::identity(root);
    let mut after = before.clone().unwrap_or_default();
    let mut section = String::new();
    let mut asks: Vec<Ask> = Vec::new();
    // Each round allows one key, and none is allowed twice.
    while let Err(error) = layered(Some(&after), Some(global_file), asked.as_ref(), root) {
        let field = error.field.clone().filter(|f| error.loosens && can_allow(f));
        let (Some(field), Some(asked)) = (field, &asked) else {
            // Its lines are those of the draft. Without what the draft allows, the user's own file has the same error.
            let mut rest = asked;
            if let Some(rest) = &mut rest {
                rest.set.retain(|key, _| !asks.iter().any(|ask| ask.field == *key));
            }
            return Err(layered(before.as_deref(), Some(global_file), rest.as_ref(), root)
                .err()
                .unwrap_or(error));
        };
        if asks.iter().any(|ask| ask.field == field) {
            return Err(error);
        }
        let places = Places::new(&|name| std::env::var_os(name), Some(global_file));
        let global = Layer::parse(&after, global_file, Some(&places))?;
        let key = match project::find(&global, global_file, root)? {
            Some(section) => section.key.clone(),
            None => project.to_str().map(str::to_owned).ok_or_else(|| ConfigError {
                message: format!("the path {project:?} is not UTF-8, so the global file cannot name it"),
                ..error.clone()
            })?,
        };
        let allowed = project::apply(global, global_file, root)?;
        let (values, value) = wish(&field, &allowed.config, &asked.config);
        let insert = |text: &str| insert(text, &key, &field, &values, &value).ok_or_else(|| error.clone());
        after = insert(&after)?;
        section = insert(&section)?;
        asks.push(Ask { field, values });
    }
    if let Some(before) = before.as_deref().filter(|_| !asks.is_empty()) {
        after = like(before, after);
    }
    if !asks.is_empty() && after.len() as u64 > MAX_FILE_BYTES {
        return Err(ConfigError {
            path: global_file.to_path_buf(),
            line: None,
            field: None,
            message: "no room for another section: it would be larger than 1 MiB".to_owned(),
            loosens: false,
            global_lookup: false,
        });
    }
    Ok(Trust { project, asks, section, file: global_file.to_path_buf(), before, after })
}

/// What `asked` wants beyond `allowed`, and the value that allows it. A list keeps what is in it: another branch may
/// need that.
fn wish(field: &str, allowed: &Config, asked: &Config) -> (Vec<String>, Value) {
    let paths = |old: &[String], new: &[String]| {
        let more = new.iter().filter(|path| paths_within(old, std::slice::from_ref(path)).is_some());
        (old.to_vec(), more.cloned().collect())
    };
    let (old, new): (Vec<String>, Vec<String>) = match field {
        "allow.read" => paths(&allowed.allow.read, &asked.allow.read),
        "allow.write" => paths(&allowed.allow.write, &asked.allow.write),
        "allow.net" => {
            let (old, new) = (&allowed.allow.net, &asked.allow.net);
            let more = new.iter().filter(|host| hosts_within(old, std::slice::from_ref(host)).is_some());
            (old.iter().map(ToString::to_string).collect(), more.map(ToString::to_string).collect())
        }
        EXEC => (allowed.allow.exec.clone(), asked.allow.exec.clone()),
        BACKEND => {
            let name = backend_name(asked.sandbox.backend);
            return (vec![name.to_owned()], name.into());
        }
        crate::git::KEY => {
            let commit = asked.sandbox.git == GitAccess::Commit;
            let name = if commit { "commit" } else { "read" };
            return (vec![name.to_owned()], name.into());
        }
        _ => return (vec![asked.allow.env_files.to_string()], asked.allow.env_files.into()),
    };
    let mut more: Vec<String> = Vec::new();
    for entry in new {
        if !old.contains(&entry) && !more.contains(&entry) {
            more.push(entry);
        }
    }
    let all: Array = old.iter().chain(&more).map(String::as_str).collect();
    (more, all.into())
}

/// `text` with `field` of `[project."<key>"]` set to `value`, or with `more` added to the list that is there. The rest
/// keeps its form and its comments.
fn insert(text: &str, key: &str, field: &str, more: &[String], value: &Value) -> Option<String> {
    let mut doc: DocumentMut = text.parse().ok()?;
    let (part, name) = field.split_once('.')?;
    let table = |dotted: bool| {
        let mut table = Table::new();
        table.set_dotted(dotted);
        table.set_implicit(!dotted);
        Item::Table(table)
    };
    let projects = child(doc.as_table_mut(), SECTION, table(false))?;
    let mut section = Table::new();
    // Without it a new section would stick to the line above.
    section.decor_mut().set_prefix(if text.trim().is_empty() { "" } else { "\n" });
    let section = child(projects, key, Item::Table(section))?;
    let part = child(section, part, table(true))?;
    match part.get_mut(name).and_then(Item::as_value_mut) {
        Some(Value::Array(list)) => more.iter().for_each(|entry| append(list, entry)),
        Some(old) => {
            let decor = old.decor().clone();
            *old = value.clone();
            *old.decor_mut() = decor;
        }
        None => {
            part.insert(name, Item::Value(value.clone()));
        }
    }
    Some(doc.to_string())
}

/// Adds `entry` at the end of `list`, on a line of its own if the others have one. A comment stays with the entry it
/// follows.
fn append(list: &mut Array, entry: &str) {
    let text = |raw: Option<&toml_edit::RawString>| raw.and_then(|raw| raw.as_str()).unwrap_or("").to_owned();
    let mut after = String::new();
    let mut indent = None;
    let last = list.len().checked_sub(1).and_then(|last| list.get_mut(last));
    if let Some(last) = last {
        after = text(last.decor().suffix());
        indent = text(last.decor().prefix()).rsplit_once('\n').map(|(_, indent)| indent.to_owned());
        last.decor_mut().set_suffix("");
    }
    after += &text(Some(list.trailing()));
    let (before, end) = match after.rsplit_once('\n') {
        Some((comment, end)) => {
            let indent = indent.unwrap_or_else(|| format!("{end}    "));
            (format!("{comment}\n{indent}"), format!("\n{end}"))
        }
        None if list.is_empty() => (String::new(), after),
        None => (" ".to_owned(), after),
    };
    list.push_formatted(Value::from(entry).decorated(before, ""));
    list.set_trailing(end);
}

/// `after` with the line ends and the byte order mark of `before`, which the parser drops.
fn like(before: &str, after: String) -> String {
    let lines = before.matches('\n').count();
    let windows = lines > 0 && before.matches("\r\n").count() == lines;
    let after = if windows { after.replace("\r\n", "\n").replace('\n', "\r\n") } else { after };
    let marked = before.starts_with('\u{feff}') && !after.starts_with('\u{feff}');
    if marked {
        format!("\u{feff}{after}")
    } else {
        after
    }
}

/// Keeps two `ader trust` from writing at the same time, until it is dropped.
fn lock(dir: &Path) -> io::Result<File> {
    let lock = File::open(dir)?;
    let until = Instant::now() + PATIENCE;
    loop {
        match flock(&lock, FlockOperation::NonBlockingLockExclusive) {
            // Some file systems have no locks.
            Ok(()) | Err(Errno::NOTSUP | Errno::NOLCK | Errno::NOSYS) => return Ok(lock),
            Err(Errno::WOULDBLOCK | Errno::INTR) if Instant::now() < until => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(Errno::WOULDBLOCK) => return Err(io::Error::other("another program holds its folder")),
            Err(e) => return Err(e.into()),
        }
    }
}

fn child<'a>(parent: &'a mut dyn TableLike, key: &str, new: Item) -> Option<&'a mut dyn TableLike> {
    if !parent.contains_key(key) {
        parent.insert(key, new);
    }
    parent.get_mut(key)?.as_table_like_mut()
}

impl Trust {
    pub fn file(&self) -> &Path {
        &self.file
    }

    /// Writes the global file: all of it or nothing, and not over what someone else wrote since [`ask`].
    pub fn save(&self) -> io::Result<()> {
        let dir = self.file.parent().ok_or(io::ErrorKind::InvalidInput)?;
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let _lock = lock(dir)?;
        let now = read_file(&self.file, &self.file).map_err(|e| io::Error::other(e.to_string()))?;
        if now != self.before {
            return Err(io::Error::other("it changed in the meantime; run `ader trust` again"));
        }
        let mode = match self.before {
            Some(_) => {
                let meta = fs::metadata(&self.file)?;
                if meta.nlink() > 1 {
                    return Err(io::Error::other(
                        "it has another name (a hard link), which would keep the old text; add the lines by hand",
                    ));
                }
                meta.permissions().mode() & 0o7777
            }
            None => 0o600,
        };
        let temp = dir.join(format!(".ader.toml.{}", std::process::id()));
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
        let written = file
            .write_all(self.after.as_bytes())
            .and_then(|()| file.set_permissions(Permissions::from_mode(mode)))
            .and_then(|()| file.sync_all())
            .and_then(|()| fs::rename(&temp, &self.file));
        if written.is_err() {
            let _ = fs::remove_file(&temp);
        }
        written
    }
}
