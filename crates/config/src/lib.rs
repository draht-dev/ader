//! `ader.toml`. Every key has a default, so ader runs without a file. See draht-dev/ader#1.

mod deny;
mod env_files;
mod git;
mod layer;
mod mcp;
mod net;
mod project;
mod roles;
mod task_budget;
mod toolchain;
#[cfg(test)]
mod toolchain_tests;
mod trust;

use std::collections::BTreeMap;
use std::env;
use std::fmt;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Read};
use std::ops::Range;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use rustix::fs::OFlags;
use rustix::io::Errno;
use toml_edit::{Document, Item, TableLike};

use crate::toolchain::Places;

pub use deny::{is_env_file, CommandPattern, DenyPattern, DenyRule, PathPattern};
pub use git::GitAccess;
pub use layer::global_config_file;
pub use mcp::{Mcp, McpHost, McpServer, McpTransport, McpUrl, Part, Template};
pub use net::{parse_port, NetHost, NetRule, DEFAULT_PORTS};
pub use project::{gitdir_line, worktree};
pub use roles::{load_role, role_names, ModelChoice, RoleChain, ROUTER_FILE};
pub use toolchain::ReadGrant;
pub use trust::{ask, Ask, Trust};

/// Name of the config file inside the project root.
const FILE_NAME: &str = "ader.toml";
/// Larger files are refused before they are parsed.
const MAX_FILE_BYTES: u64 = 1024 * 1024;

const SECTIONS: &[&str] = &["model", "allow", "budget", "hooks", "code", "sandbox"];
const MODEL_KEYS: &[&str] = &["use", "effort", "max_tokens", "cache_ttl"];
const ALLOW_KEYS: &[&str] = &["read", "write", "exec", "net", "env_files"];
const BUDGET_KEYS: &[&str] = &[
    "max_file_kb",
    "script_s",
    "tokens",
    "declaration_tokens",
    "read_mb",
    "write_mb",
    "exec_max",
    "task_min",
];
const HOOKS_KEYS: &[&str] = &["log", "truncate_kb", "hint", "deny"];
const CODE_KEYS: &[&str] = &["graph"];
const SANDBOX_KEYS: &[&str] = &["backend", "bwrap_path", "read", "env", "git"];
/// Valid values of `sandbox.backend`.
pub const SANDBOX_BACKENDS: [&str; 4] = ["auto", "landlock", "bwrap", "off"];
/// Valid values of `model.effort`.
pub const EFFORT_LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// Valid values of `model.cache_ttl`.
pub const CACHE_TTLS: [&str; 2] = ["5m", "1h"];

const MAX_FILE_KB_LIMIT: u64 = 1_048_576;
const SCRIPT_S_LIMIT: u64 = 3600;
const TRUNCATE_KB_LIMIT: u64 = 65_536;

/// Keys that are on the roadmap. Rejected with a dedicated message so that a user who copies
/// them from the plan is not told they are misspelled.
const PLANNED_KEYS: &[&str] = &["budget.cost_usd"];

/// A problem in `ader.toml`, located by line and field where the parser can tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    /// File the error is about. [`Config::load`] uses the bare file name, not the absolute path.
    pub path: PathBuf,
    /// 1-based line of the offending key or value.
    pub line: Option<usize>,
    /// Dotted key, e.g. `budget.max_file_kb`.
    pub field: Option<String>,
    pub message: String,
    /// The global file could not be looked up: a component of its path is a dangling symlink, a
    /// symlink loop or cannot be examined. Callers report this like a loosening: with exit 2.
    pub global_lookup: bool,
    /// The file is valid, but a project value loosens a global rule (see [`Config::load_layered`]). Callers
    /// report this with a different exit code than a file that cannot be parsed.
    pub loosens: bool,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.path.display())?;
        if let Some(line) = self.line {
            write!(f, ":{line}")?;
        }
        if let Some(field) = &self.field {
            write!(f, ": {field}")?;
        }
        write!(f, ": {}", self.message)
    }
}

impl std::error::Error for ConfigError {}

/// Effective configuration of one project.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub model: Model,
    pub allow: Allow,
    pub budget: Budget,
    pub hooks: Hooks,
    pub code: Code,
    pub sandbox: Sandbox,
    pub mcp: Mcp,
    /// Set when a project file was layered over a global one that limits paths. The path check
    /// of the merge is lexical; whoever resolves paths (symlinks) must check the resolved
    /// `allow` roots against this again each time it builds its host.
    pub floor: Option<Floor>,
    /// The global file this configuration was layered with, whether or not it exists. Whoever
    /// runs scripts must keep them from changing it (and its directory), however they name it.
    pub global_file: Option<PathBuf>,
    /// The global file lists network hosts and the project's list is empty. Nothing can be reached
    /// then, and whoever runs programs must hold them to that as it would to the list: a project cannot
    /// lift a limit by emptying it.
    pub net_emptied: bool,
}

/// The path rules of the global file, as written there.
#[derive(Debug, Clone, PartialEq)]
pub struct Floor {
    /// The global file, for messages.
    pub file: PathBuf,
    /// `None` when the global file does not set the field.
    pub read: Option<Vec<String>>,
    pub write: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    /// `provider/model-id`, e.g. `"anthropic/claude-haiku-5-5"`, or a role of `.draht/router.json` (see
    /// [`ModelChoice`]).
    pub use_: String,
    /// Provider effort level (`low` to `max`). `None` leaves the provider default.
    pub effort: Option<String>,
    /// Output cap per model response.
    pub max_tokens: u32,
    /// How long Anthropic keeps the cached prompt after its last use: `5m` or `1h`.
    pub cache_ttl: String,
}

/// Hard limits. Paths are relative to the project root; `"."` is the whole project.
#[derive(Debug, Clone, PartialEq)]
pub struct Allow {
    pub read: Vec<String>,
    pub write: Vec<String>,
    /// Program names `exec` may start. Empty: no program may run.
    pub exec: Vec<String>,
    /// Hosts `net.fetch` and the programs of `exec` may reach. Empty: no network. The model provider's
    /// own traffic is not bound by it.
    pub net: Vec<NetRule>,
    /// Whether `.env` files (see [`is_env_file`]) are like other files. If not, they are denied like a path of
    /// `hooks.deny`.
    pub env_files: bool,
}

/// Budgets of one task (one `ader -p` run).
#[derive(Debug, Clone, PartialEq)]
pub struct Budget {
    /// Per read or write.
    pub max_file_kb: u64,
    /// Per script.
    pub script_s: u64,
    /// Input plus output tokens per task.
    pub tokens: u64,
    /// Estimated tokens for tool signatures in the prefix. Zero leaves just the index.
    pub declaration_tokens: usize,
    /// Read with `fs.read` per task, in MB of 1,048,576 bytes.
    pub read_mb: u64,
    /// Written with `fs.write` per task, in MB of 1,048,576 bytes.
    pub write_mb: u64,
    /// Programs `exec` may start per task.
    pub exec_max: u64,
    /// `task_min`: how long a task may take, model and scripts together. `None`: no limit.
    pub task_time: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hooks {
    /// Write `.ader/audit.jsonl`.
    pub log: bool,
    /// Cap for a single host-function result before it is truncated; the rest goes to a file in `.ader/tmp/`.
    pub truncate_kb: u64,
    /// Add the "how to use codemode well" points to the tool description (draht-dev/ader#3).
    /// Off for the with/without comparison in the M1 gate (draht-dev/ader#7).
    pub hint: bool,
    /// Paths `fs.*` never touches and command lines `exec` never starts, whatever `allow` says.
    pub deny: Vec<DenyRule>,
}

/// The code graph behind `tools.code.*` (draht-dev/ader#22).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Code {
    /// Project-relative path of the `graph.json` that `draht-tools kg build` writes. `None`: the
    /// default, `.planning/codebase/graph.json`. `code.*` exists only when that file does.
    pub graph: Option<String>,
}

/// OS sandbox for programs started by `exec` (draht-dev/ader#13).
#[derive(Debug, Clone, PartialEq)]
pub struct Sandbox {
    pub backend: SandboxBackend,
    /// Absolute path of the `bwrap` to use. Without it only fixed system locations are tried,
    /// never `PATH` (a project must not be able to put its own `bwrap` there).
    pub bwrap_path: Option<PathBuf>,
    /// What programs may read and execute besides `allow.read` and the system files.
    pub read: Vec<ReadGrant>,
    /// Variables programs get on top of the ones the sandbox sets.
    pub env: Vec<(String, String)>,
    pub git: GitAccess,
}

/// Which mechanism confines `exec`'d programs. `Off` is the only value that lets a program run
/// without confinement; every other value refuses `exec` when its mechanism does not work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxBackend {
    /// Bubblewrap with staging where it works, else Landlock + seccomp, else `exec` is refused
    /// (docs/sandbox.md says why bubblewrap comes first).
    Auto,
    Landlock,
    Bwrap,
    Off,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            model: Model {
                use_: "anthropic/claude-haiku-5-5".into(),
                effort: None,
                max_tokens: 32_000,
                cache_ttl: CACHE_TTLS[0].into(),
            },
            allow: Allow {
                read: vec![".".into()],
                write: vec![".".into()],
                exec: Vec::new(),
                net: Vec::new(),
                env_files: false,
            },
            budget: Budget {
                max_file_kb: 1024,
                script_s: 60,
                tokens: 200_000,
                declaration_tokens: 2000,
                read_mb: task_budget::READ_MB,
                write_mb: task_budget::WRITE_MB,
                exec_max: task_budget::EXEC_MAX,
                task_time: None,
            },
            hooks: Hooks { log: true, truncate_kb: 256, hint: true, deny: Vec::new() },
            code: Code::default(),
            sandbox: Sandbox {
                backend: SandboxBackend::Auto,
                bwrap_path: None,
                read: Vec::new(),
                env: Vec::new(),
                git: GitAccess::Read,
            },
            mcp: Mcp::default(),
            floor: None,
            global_file: None,
            net_emptied: false,
        }
    }
}

impl Config {
    /// Reads `<project_root>/ader.toml`; a missing file yields the defaults. Only a regular file
    /// of at most 1 MiB is read: a FIFO or device would block or never end, and a symbolic link
    /// could point anywhere. This ignores the global file; see [`Config::load_layered`].
    pub fn load(project_root: &Path) -> Result<Config, ConfigError> {
        let label = Path::new(FILE_NAME);
        match read_file(&project_root.join(FILE_NAME), label)? {
            Some(text) => {
                let layer = Layer::parse(&text, label, None)?;
                layer::check_project(&layer, label, None)?;
                layer::check_net(None, None, &layer, label)?;
                git::check(None, None, &layer, label)?;
                env_files::check(None, None, &layer, label)?;
                trust::check(None, None, &layer, label)?;
                let mcp = mcp::merge(None, Some(&layer), layer.config.sandbox.backend)?;
                Ok(Config { mcp, ..layer.config })
            }
            None => Ok(Config::default()),
        }
    }

    /// Parses `text`; `path` is only used to label errors. Absent keys keep their defaults.
    pub fn parse(text: &str, path: &Path) -> Result<Config, ConfigError> {
        Layer::parse(text, path, Some(&Places::new(&|n| env::var_os(n), None))).map(|layer| layer.config)
    }

    /// Like [`Config::load`], but `global_file` (see [`global_config_file`]) is read first and
    /// the project file may only narrow it. A global file that is plainly absent is a layer with no
    /// opinion; a path to it with a dangling symlink, a symlink loop or a component that cannot be
    /// examined is an error (`global_lookup`), never "no global file".
    pub fn load_layered(global_file: Option<&Path>, project_root: &Path) -> Result<Config, ConfigError> {
        let project = read_project(project_root, global_file)?;
        let global = match global_file {
            Some(file) => {
                layer::check_lookup(file)?;
                read_file(file, file)?
            }
            None => None,
        };
        layered(global.as_deref(), global_file, project.as_ref(), project_root)
    }

    /// Text for the system prompt describing what scripts may do. It is part of the cached
    /// prompt prefix, so it depends only on the effective values and never changes between
    /// runs: lists are sorted and de-duplicated, and nothing environment-specific is included.
    pub fn prompt_section(&self) -> String {
        let list = |items: &[String]| {
            let mut items = items.to_vec();
            items.sort();
            items.dedup();
            if items.is_empty() {
                "none".to_string()
            } else {
                items.join(", ")
            }
        };
        // Without a host nothing is said, so that such a task has the prefix it always had.
        let hosts = if self.allow.net.is_empty() {
            String::new()
        } else {
            let hosts: Vec<_> = self.allow.net.iter().map(NetRule::to_string).collect();
            format!("- network hosts (tools.net.fetch; programs through HTTP_PROXY): {}\n", list(&hosts))
        };
        let git = git::prompt_line(self);
        format!(
            "Host limits for scripts (from ader.toml):\n\
             - readable paths: {}\n\
             - writable paths: {}\n\
             - programs exec may start: {}\n\
             {hosts}\
             {git}\
             - max file size per read or write: {} KB\n\
             - max script run time: {} s\n\
             - token budget per task: {}\n\
             {}\
             Anything else is denied.\n",
            list(&self.allow.read),
            list(&self.allow.write),
            list(&self.allow.exec),
            self.budget.max_file_kb,
            self.budget.script_s,
            self.budget.tokens,
            task_budget::prompt_lines(self),
        )
    }
}

/// The project's own file, if there is one.
fn read_project(root: &Path, global_file: Option<&Path>) -> Result<Option<Layer>, ConfigError> {
    let label = Path::new(FILE_NAME);
    let Some(text) = read_file(&root.join(FILE_NAME), label)? else { return Ok(None) };
    let project = Layer::parse(&text, label, None)?;
    layer::check_project(&project, label, global_file)?;
    Ok(Some(project))
}

/// The rules of [`Config::load_layered`]. `global` is the text of the global file, `root` the project's folder.
fn layered(
    global: Option<&str>,
    global_file: Option<&Path>,
    project: Option<&Layer>,
    root: &Path,
) -> Result<Config, ConfigError> {
    let label = Path::new(FILE_NAME);
    let global_label = global_file.unwrap_or(label);
    let global = match global {
        Some(text) => {
            let places = Places::new(&|name| env::var_os(name), global_file);
            let layer = Layer::parse(text, global_label, Some(&places))?;
            Some(project::apply(layer, global_label, root)?)
        }
        None => None,
    };
    if let Some(project) = project {
        layer::check_net(global.as_ref(), global_file, project, label)?;
        git::check(global.as_ref(), global_file, project, label)?;
        env_files::check(global.as_ref(), global_file, project, label)?;
        trust::check(global.as_ref(), global_file, project, label)?;
    }
    let mut config = match (&global, project) {
        (Some(global), Some(project)) => layer::narrow(global, global_label, project, label)?,
        (Some(only), None) => only.config.clone(),
        (None, Some(only)) => only.config.clone(),
        (None, None) => Config::default(),
    };
    config.mcp = mcp::merge(global.as_ref(), project, config.sandbox.backend)?;
    config.global_file = global_file.map(Path::to_path_buf);
    Ok(config)
}

/// `label` names the file in messages. `None` when it does not exist.
fn read_file(path: &Path, label: &Path) -> Result<Option<String>, ConfigError> {
    let name = label.display();
    let unreadable = |message: String| ConfigError {
        path: label.to_path_buf(),
        line: None,
        field: None,
        message: format!("cannot read file: {message}"),
        loosens: false,
        global_lookup: false,
    };
    // `O_NONBLOCK` keeps the open of a FIFO from waiting for a writer; the type is checked
    // on the descriptor, so nothing can change between the check and the read.
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NONBLOCK | OFlags::NOFOLLOW).bits() as i32)
        .open(path);
    let file = match opened {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(Errno::LOOP.raw_os_error()) => {
            return Err(unreadable(format!("{name} is a symbolic link; refusing to follow it")))
        }
        Err(e) => return Err(unreadable(e.to_string())),
    };
    let kind = file.metadata().map_err(|e| unreadable(e.to_string()))?.file_type();
    if !kind.is_file() {
        let what = if kind.is_dir() {
            "a directory"
        } else if kind.is_fifo() {
            "a FIFO"
        } else {
            "not a file"
        };
        return Err(unreadable(format!("{name} is not a regular file (it is {what})")));
    }
    let mut text = String::new();
    // One byte more than the limit tells a file at the limit from one above it, even if
    // the file grows while it is read.
    file.take(MAX_FILE_BYTES + 1).read_to_string(&mut text).map_err(|e| unreadable(e.to_string()))?;
    if text.len() as u64 > MAX_FILE_BYTES {
        return Err(unreadable(format!("{name} is larger than 1 MiB")));
    }
    Ok(Some(text))
}

/// One parsed file: the values (defaults where the file is silent) and which keys it set.
#[derive(Debug, Clone, PartialEq)]
pub struct Layer {
    pub config: Config,
    /// Dotted key (`budget.tokens`) to the 1-based line it is set on.
    pub set: BTreeMap<String, Option<usize>>,
    /// What the global file says about single projects.
    projects: Vec<project::Section>,
}

impl Layer {
    /// Parses `text`; `path` is only used to label errors. Without `places` it is a project file: what
    /// `sandbox.read` and `sandbox.env` say there is not looked at, only that they are set.
    pub(crate) fn parse(text: &str, path: &Path, places: Option<&Places>) -> Result<Layer, ConfigError> {
        let src = Source { text, path, places };
        let doc = Document::parse(text).map_err(|e| {
            let field = e.span().and_then(|span| src.field_at(span.start));
            src.error(e.span(), field.as_deref(), e.message())
        })?;
        let mut layer = Layer { config: Config::default(), set: BTreeMap::new(), projects: Vec::new() };
        let mut projects = None;

        for (name, item) in doc.as_table().iter() {
            let span = section_span(doc.as_table(), name, item);
            if name == "mcp" {
                layer.config.mcp = src.mcp(item, &mut layer.set)?;
                continue;
            }
            if name == project::SECTION {
                layer.set.insert(name.to_owned(), src.error(span, None, "").line);
                projects = Some(item);
                continue;
            }
            if !SECTIONS.contains(&name) {
                return Err(src.error(
                    span,
                    Some(name),
                    format!("unknown section; valid sections: {}, mcp, project", SECTIONS.join(", ")),
                ));
            }
            src.section(name, item, span, &mut layer)?;
        }
        // Last, because they build on the rest of the file wherever they are in it.
        if let Some(item) = projects {
            layer.projects = src.projects(item, &layer)?;
        }
        Ok(layer)
    }
}

/// Every key the parser accepts, as `section.key`, except those of a server (`mcp.<name>.key`), whose name is
/// free. The layering tests walk this list, so a key added to the parser cannot escape them.
pub fn known_fields() -> Vec<String> {
    let permissions = mcp::PERMISSIONS.iter().map(|key| format!("mcp.{key}"));
    SECTIONS
        .iter()
        .flat_map(|section| valid_keys(section).iter().map(move |key| format!("{section}.{key}")))
        .chain(permissions)
        .collect()
}

fn valid_keys(section: &str) -> &'static [&'static str] {
    match section {
        "model" => MODEL_KEYS,
        "allow" => ALLOW_KEYS,
        "budget" => BUDGET_KEYS,
        "code" => CODE_KEYS,
        "sandbox" => SANDBOX_KEYS,
        _ => HOOKS_KEYS,
    }
}

/// Source text plus label, used to turn byte spans into located errors.
struct Source<'a> {
    text: &'a str,
    path: &'a Path,
    places: Option<&'a Places>,
}

impl Source<'_> {
    fn error(
        &self,
        span: Option<Range<usize>>,
        field: Option<&str>,
        message: impl Into<String>,
    ) -> ConfigError {
        let line = span.and_then(|s| self.text.get(..s.start)).map(|before| before.matches('\n').count() + 1);
        ConfigError {
            path: self.path.to_path_buf(),
            line,
            field: field.map(str::to_string),
            message: message.into(),
            loosens: false,
            global_lookup: false,
        }
    }

    /// Puts the values of one of the [`SECTIONS`] into `out`, in place of what it has for these keys.
    fn section(
        &self,
        name: &str,
        item: &Item,
        span: Option<Range<usize>>,
        out: &mut Layer,
    ) -> Result<(), ConfigError> {
        let Some(table) = item.as_table_like() else {
            return Err(self.error(span, Some(name), format!("expected a table, got {}", describe(item))));
        };
        self.check_keys(table, name, valid_keys(name))?;
        let config = &mut out.config;
        match name {
            "model" => self.model(table, &mut config.model)?,
            "allow" => self.allow(table, &mut config.allow)?,
            "budget" => self.budget(table, &mut config.budget)?,
            "code" => self.code(table, &mut config.code)?,
            "sandbox" => self.sandbox(table, &mut config.sandbox)?,
            _ => self.hooks(table, &mut config.hooks)?,
        }
        for (key, item) in table.iter() {
            let key_span = table.get_key_value(key).and_then(|(k, _)| k.span()).or_else(|| item.span());
            out.set.insert(format!("{name}.{key}"), self.error(key_span, None, "").line);
        }
        Ok(())
    }

    /// Rejects planned and unknown keys, in document order.
    fn check_keys(&self, table: &dyn TableLike, section: &str, valid: &[&str]) -> Result<(), ConfigError> {
        for (key, item) in table.iter() {
            let field = format!("{section}.{key}");
            let span = table.get_key_value(key).and_then(|(k, _)| k.span()).or_else(|| item.span());
            if PLANNED_KEYS.contains(&field.as_str()) {
                return Err(self.error(
                    span,
                    Some(&field),
                    format!("{field} is planned but not built yet; remove it"),
                ));
            }
            if !valid.contains(&key) {
                return Err(self.error(
                    span,
                    Some(&field),
                    format!("unknown key; valid keys: {}", valid.join(", ")),
                ));
            }
        }
        Ok(())
    }

    fn model(&self, table: &dyn TableLike, out: &mut Model) -> Result<(), ConfigError> {
        if let Some(item) = table.get("use") {
            let value = self.string(item, "model.use")?;
            let valid = ModelChoice::parse(&value).is_some() && !value.contains(char::is_whitespace);
            if !valid {
                return Err(self.error(
                    item.span(),
                    Some("model.use"),
                    format!("expected \"provider/model\" or a role name, got {}", describe(item)),
                ));
            }
            out.use_ = value;
        }
        if let Some(item) = table.get("effort") {
            let value = self.string(item, "model.effort")?;
            if !EFFORT_LEVELS.contains(&value.as_str()) {
                return Err(self.error(
                    item.span(),
                    Some("model.effort"),
                    format!("expected one of {}, got {}", EFFORT_LEVELS.join(", "), describe(item)),
                ));
            }
            out.effort = Some(value);
        }
        if let Some(item) = table.get("max_tokens") {
            let value = self.positive(item, "model.max_tokens")?;
            out.max_tokens =
                u32::try_from(value).map_err(|_| self.positive_error(item, "model.max_tokens"))?;
        }
        if let Some(item) = table.get("cache_ttl") {
            let value = self.string(item, "model.cache_ttl")?;
            if !CACHE_TTLS.contains(&value.as_str()) {
                return Err(self.error(
                    item.span(),
                    Some("model.cache_ttl"),
                    format!("expected one of {}, got {}", CACHE_TTLS.join(", "), describe(item)),
                ));
            }
            out.cache_ttl = value;
        }
        Ok(())
    }

    fn allow(&self, table: &dyn TableLike, out: &mut Allow) -> Result<(), ConfigError> {
        if let Some(item) = table.get("read") {
            out.read = self.paths(item, "allow.read")?;
        }
        if let Some(item) = table.get("write") {
            out.write = self.paths(item, "allow.write")?;
        }
        if let Some(item) = table.get("exec") {
            out.exec = self.programs(item, "allow.exec")?;
        }
        if let Some(item) = table.get("net") {
            out.net = self.hosts(item, "allow.net")?;
        }
        if let Some(item) = table.get("env_files") {
            out.env_files = self.boolean(item, env_files::KEY)?;
        }
        Ok(())
    }

    fn budget(&self, table: &dyn TableLike, out: &mut Budget) -> Result<(), ConfigError> {
        if let Some(item) = table.get("max_file_kb") {
            out.max_file_kb = self.bounded(item, "budget.max_file_kb", MAX_FILE_KB_LIMIT)?;
        }
        if let Some(item) = table.get("script_s") {
            out.script_s = self.bounded(item, "budget.script_s", SCRIPT_S_LIMIT)?;
        }
        if let Some(item) = table.get("tokens") {
            out.tokens = self.positive(item, "budget.tokens")?;
        }
        if let Some(item) = table.get("declaration_tokens") {
            out.declaration_tokens =
                item.as_integer().and_then(|n| usize::try_from(n).ok()).ok_or_else(|| {
                    self.error(
                        item.span(),
                        Some("budget.declaration_tokens"),
                        "expected a non-negative integer",
                    )
                })?;
        }
        self.task_budgets(table, out)
    }

    fn code(&self, table: &dyn TableLike, out: &mut Code) -> Result<(), ConfigError> {
        if let Some(item) = table.get("graph") {
            let raw = self.string(item, "code.graph")?;
            let normalized = self.relative_path(&raw, item.span(), "code.graph")?;
            if normalized == "." {
                return Err(self.error(
                    item.span(),
                    Some("code.graph"),
                    "must name a file, not the project root",
                ));
            }
            out.graph = Some(normalized);
        }
        Ok(())
    }

    fn hooks(&self, table: &dyn TableLike, out: &mut Hooks) -> Result<(), ConfigError> {
        if let Some(item) = table.get("log") {
            out.log = self.boolean(item, "hooks.log")?;
        }
        if let Some(item) = table.get("truncate_kb") {
            out.truncate_kb = self.bounded(item, "hooks.truncate_kb", TRUNCATE_KB_LIMIT)?;
        }
        if let Some(item) = table.get("hint") {
            out.hint = self.boolean(item, "hooks.hint")?;
        }
        if let Some(item) = table.get("deny") {
            out.deny = self.deny(item, "hooks.deny")?;
        }
        Ok(())
    }

    fn sandbox(&self, table: &dyn TableLike, out: &mut Sandbox) -> Result<(), ConfigError> {
        if let Some(item) = table.get("backend") {
            let value = self.string(item, "sandbox.backend")?;
            out.backend = match value.as_str() {
                "auto" => SandboxBackend::Auto,
                "landlock" => SandboxBackend::Landlock,
                "bwrap" => SandboxBackend::Bwrap,
                "off" => SandboxBackend::Off,
                _ => {
                    return Err(self.error(
                        item.span(),
                        Some("sandbox.backend"),
                        format!("expected one of {}, got {}", SANDBOX_BACKENDS.join(", "), describe(item)),
                    ))
                }
            };
        }
        if let Some(item) = table.get("bwrap_path") {
            let value = self.string(item, "sandbox.bwrap_path")?;
            if !Path::new(&value).is_absolute() || value.contains('\0') {
                return Err(self.error(
                    item.span(),
                    Some("sandbox.bwrap_path"),
                    format!("expected an absolute path, got {}", describe(item)),
                ));
            }
            out.bwrap_path = Some(PathBuf::from(value));
        }
        if let (Some(places), Some(item)) = (self.places, table.get("read")) {
            out.read = self.sandbox_read(places, item)?;
        }
        if let (Some(places), Some(item)) = (self.places, table.get("env")) {
            out.env = self.sandbox_env(places, item)?;
        }
        if let Some(item) = table.get("git") {
            out.git = self.sandbox_git(item)?;
        }
        Ok(())
    }

    fn positive_error(&self, item: &Item, field: &str) -> ConfigError {
        self.error(item.span(), Some(field), format!("expected a positive integer, got {}", describe(item)))
    }

    fn positive(&self, item: &Item, field: &str) -> Result<u64, ConfigError> {
        item.as_integer()
            .and_then(|n| u64::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or_else(|| self.positive_error(item, field))
    }

    /// A positive integer of at most `max`.
    fn bounded(&self, item: &Item, field: &str, max: u64) -> Result<u64, ConfigError> {
        let value = self.positive(item, field)?;
        if value > max {
            return Err(self.error(
                item.span(),
                Some(field),
                format!("expected an integer from 1 to {max}, got {}", describe(item)),
            ));
        }
        Ok(value)
    }

    /// Dotted key of the entry the parser complained about at byte `at`, read off the text:
    /// the last `[table]` header above it plus the key on its line. `toml_edit` reports
    /// duplicate keys and integer overflow by span only.
    fn field_at(&self, at: usize) -> Option<String> {
        let before = self.text.get(..at)?;
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        let line = self.text[line_start..].lines().next()?;
        let key = line.split('=').next()?.trim();
        let simple =
            |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "_-.".contains(c));
        if !simple(key) {
            return None;
        }
        let table = before[..line_start].lines().rev().map(str::trim).find(|l| l.starts_with('['));
        match table.map(|t| t.trim_start_matches('[').split(']').next().unwrap_or("").trim()) {
            Some(t) if simple(t) => Some(format!("{t}.{key}")),
            Some(_) => None,
            None => Some(key.to_string()),
        }
    }

    fn boolean(&self, item: &Item, field: &str) -> Result<bool, ConfigError> {
        item.as_bool().ok_or_else(|| {
            self.error(item.span(), Some(field), format!("expected a boolean, got {}", describe(item)))
        })
    }

    fn string(&self, item: &Item, field: &str) -> Result<String, ConfigError> {
        item.as_str().filter(|s| !s.is_empty()).map(str::to_string).ok_or_else(|| {
            self.error(
                item.span(),
                Some(field),
                format!("expected a non-empty string, got {}", describe(item)),
            )
        })
    }

    fn strings(&self, item: &Item, field: &str) -> Result<Vec<String>, ConfigError> {
        let array = item.as_array().ok_or_else(|| {
            self.error(
                item.span(),
                Some(field),
                format!("expected an array of non-empty strings, got {}", describe(item)),
            )
        })?;
        array
            .iter()
            .map(|v| match v.as_str() {
                Some(s) if !s.is_empty() => Ok(s.to_string()),
                _ => Err(self.error(
                    v.span(),
                    Some(field),
                    format!("expected an array of non-empty strings, got entry {}", v.to_string().trim()),
                )),
            })
            .collect()
    }

    /// Bare program names: no path separators, `..` or blanks, so a name cannot point at a file.
    fn programs(&self, item: &Item, field: &str) -> Result<Vec<String>, ConfigError> {
        let array = item.as_array();
        let names = self.strings(item, field)?;
        for (i, name) in names.iter().enumerate() {
            let reason = if name.trim().is_empty() {
                Some("must not be blank".to_owned())
            } else if name.contains(char::is_whitespace) {
                let program = name.split_whitespace().next().unwrap_or_default();
                Some(format!("is no program name: list only the program, `{program}`, without its arguments"))
            } else if name.contains(['/', '\\', '\0']) || name.contains("..") {
                Some("must be a bare program name without \"/\", \"\\\", NUL or \"..\"".to_owned())
            } else {
                None
            };
            if let Some(reason) = reason {
                let span = array.and_then(|a| a.get(i)).and_then(|v| v.span());
                return Err(self.error(span, Some(field), format!("program {name:?} {reason}")));
            }
        }
        Ok(names)
    }

    /// Project-relative paths without `..`, normalized so `./src/` and `src` are the same entry.
    fn paths(&self, item: &Item, field: &str) -> Result<Vec<String>, ConfigError> {
        let array = item.as_array();
        let raw = self.strings(item, field)?;
        let mut out = Vec::with_capacity(raw.len());
        for (i, entry) in raw.iter().enumerate() {
            let span = array.and_then(|a| a.get(i)).and_then(|v| v.span());
            // Only the star: `[id]` and `(group)` are common folder names.
            if entry.contains('*') {
                return Err(self.error(
                    span,
                    Some(field),
                    format!("`{field}` takes paths, not patterns; `.` is the whole project"),
                ));
            }
            out.push(self.relative_path(entry, span, field)?);
        }
        Ok(out)
    }

    fn relative_path(
        &self,
        entry: &str,
        span: Option<Range<usize>>,
        field: &str,
    ) -> Result<String, ConfigError> {
        if entry.trim().is_empty() || entry.contains(['\\', '\0']) {
            return Err(self.error(
                span,
                Some(field),
                format!("path {entry:?} must not be blank or contain \"\\\" or NUL"),
            ));
        }
        let mut parts = Vec::new();
        for component in Path::new(entry).components() {
            match component {
                Component::Normal(p) => parts.push(p.to_string_lossy().into_owned()),
                Component::CurDir => {}
                Component::ParentDir => {
                    return Err(self.error(
                        span,
                        Some(field),
                        format!("path {entry:?} must not contain \"..\""),
                    ));
                }
                Component::RootDir | Component::Prefix(_) => {
                    return Err(self.error(
                        span,
                        Some(field),
                        format!("path {entry:?} must be relative to the project root"),
                    ));
                }
            }
        }
        Ok(if parts.is_empty() { ".".to_string() } else { parts.join("/") })
    }
}

/// The value as written, for "got ..." in messages.
fn describe(item: &Item) -> String {
    match item {
        Item::Value(v) => v.to_string().trim().to_string(),
        Item::Table(_) => "a table".to_string(),
        Item::ArrayOfTables(_) => "an array of tables".to_string(),
        Item::None => "nothing".to_string(),
    }
}

/// Span of a top-level entry. Implicit tables (`[mcp.x]` without `[mcp]`) carry no span of
/// their own, so fall back to the first child key.
fn section_span(parent: &dyn TableLike, name: &str, item: &Item) -> Option<Range<usize>> {
    let own = parent.get_key_value(name).and_then(|(k, _)| k.span()).or_else(|| item.span());
    own.or_else(|| {
        let table = item.as_table_like()?;
        table.iter().find_map(|(k, _)| table.get_key_value(k)?.0.span())
    })
}
