//! `ader trust`: what a project asks for beyond what the user allows, and the section of the global file that allows it
//! (docs/config.md). Without that a cloned repository or another branch would start programs by asking for them.

use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use toml_edit::{Array, DocumentMut, Item, Table, TableLike, Value};

use crate::layer::{backend_name, check_lookup};
use crate::project::{self, SECTION};
use crate::toolchain::Places;
use crate::{layered, read_file, read_project, Config, ConfigError, GitAccess, Layer, SandboxBackend};

const EXEC: &str = "allow.exec";
const BACKEND: &str = "sandbox.backend";
/// What `ader trust` can allow. All other limits are for the user to change by hand.
const ASKABLE: [&str; 7] =
    ["allow.read", "allow.write", EXEC, "allow.net", crate::env_files::KEY, BACKEND, crate::git::KEY];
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
        let (Some(field), Some(asked)) = (field, &asked) else { return Err(error) };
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
        let insert = |text: &str| insert(text, &key, &field, value.clone()).ok_or_else(|| error.clone());
        after = insert(&after)?;
        section = insert(&section)?;
        asks.push(Ask { field, values });
    }
    Ok(Trust { project, asks, section, file: global_file.to_path_buf(), before, after })
}

/// What `asked` wants beyond `allowed`, and the value that allows it. A list keeps what is in it: another branch may
/// need that.
fn wish(field: &str, allowed: &Config, asked: &Config) -> (Vec<String>, Value) {
    let hosts = |config: &Config| config.allow.net.iter().map(ToString::to_string).collect();
    let (old, new): (Vec<String>, Vec<String>) = match field {
        "allow.read" => (allowed.allow.read.clone(), asked.allow.read.clone()),
        "allow.write" => (allowed.allow.write.clone(), asked.allow.write.clone()),
        "allow.net" => (hosts(allowed), hosts(asked)),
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

/// `text` with `field` of `[project."<key>"]` set to `value`. The rest keeps its form and its comments.
fn insert(text: &str, key: &str, field: &str, value: Value) -> Option<String> {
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
    child(section, part, table(true))?.insert(name, Item::Value(value));
    Some(doc.to_string())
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
        let now = read_file(&self.file, &self.file).map_err(|e| io::Error::other(e.to_string()))?;
        if now != self.before {
            return Err(io::Error::other("it changed in the meantime; run `ader trust` again"));
        }
        let mode = match self.before {
            Some(_) => fs::metadata(&self.file)?.permissions().mode() & 0o7777,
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
