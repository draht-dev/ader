//! `[mcp]`: the MCP servers of a task, and what a project file may do with them (docs/mcp.md).
//!
//! A server is `[mcp.<name>]` with either `command` and `env` (stdio) or `url` and `headers`
//! (Streamable HTTP). Secrets are written as references to environment variables (`$NAME`); this crate
//! only reads the names, whoever starts the servers looks the values up.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;

use ader_credentials::{CREDENTIAL_VARS, FD_VAR, HANDOVER_OTHER};
use toml_edit::{Item, TableLike};

use crate::{describe, ConfigError, Layer, SandboxBackend, Source};

/// Keys directly under `[mcp]`: what the global file lets project files do. Everything else there is
/// a server.
const PROJECT_ENV: &str = "project_env";
const PROJECT_HOSTS: &str = "project_hosts";
pub(crate) const PERMISSIONS: [&str; 2] = [PROJECT_ENV, PROJECT_HOSTS];
const SERVER_KEYS: &[&str] = &["command", "env", "sandbox", "url", "headers", "enabled"];
/// Longest name of a server. Its identifier in scripts is as long at most, and never cut.
const MAX_SERVER_NAME_CHARS: usize = 64;
/// Headers that carry a credential by definition, so their value must be a reference.
const CREDENTIAL_HEADERS: &[&str] = &["authorization", "proxy-authorization", "cookie"];
/// Headers the client writes itself.
const CLIENT_HEADERS: &[&str] = &[
    "accept",
    "connection",
    "content-length",
    "content-type",
    "expect",
    "host",
    "keep-alive",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Mcp {
    /// By name. A disabled server stays here; [`Mcp::enabled`] leaves it out.
    pub servers: BTreeMap<String, McpServer>,
    /// Variables a project file's servers may reference. Global file only.
    pub project_env: Vec<String>,
    /// Addresses a project file's servers may use. Global file only.
    pub project_hosts: Vec<McpHost>,
}

impl Mcp {
    /// The servers a task has, sorted by name.
    pub fn enabled(&self) -> impl Iterator<Item = (&str, &McpServer, &McpTransport)> {
        self.servers
            .iter()
            .filter(|(_, s)| s.enabled)
            .filter_map(|(name, s)| Some((name.as_str(), s, s.transport.as_ref()?)))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct McpServer {
    pub enabled: bool,
    /// From the user's own file, not from the project's: its program need not be in `allow.exec`.
    pub global: bool,
    /// `false`: the program runs outside the OS sandbox. Only the global file can say so.
    pub sandbox: bool,
    /// The line of the key `sandbox`, if the file has it.
    sandbox_set: Option<Option<usize>>,
    /// `None` only for an entry that just switches a server off.
    pub transport: Option<McpTransport>,
    /// The file and line the server is defined on, for messages.
    pub file: PathBuf,
    pub line: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum McpTransport {
    /// A program that speaks MCP on stdin and stdout.
    Stdio { program: String, args: Vec<String>, env: BTreeMap<String, Template> },
    /// A Streamable HTTP endpoint.
    Http { url: McpUrl, headers: BTreeMap<String, Template> },
}

impl McpTransport {
    fn templates(&self) -> impl Iterator<Item = (&'static str, &String, &Template)> {
        let (key, map) = match self {
            Self::Stdio { env, .. } => ("env", env),
            Self::Http { headers, .. } => ("headers", headers),
        };
        map.iter().map(move |(name, template)| (key, name, template))
    }
}

/// A value of `env` or `headers`: text with references to environment variables in it.
#[derive(Debug, Clone, PartialEq)]
pub struct Template {
    pub parts: Vec<Part>,
    pub line: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    Text(String),
    /// Name of an environment variable.
    Var(String),
}

impl Template {
    pub fn vars(&self) -> impl Iterator<Item = &str> {
        self.parts.iter().filter_map(|p| match p {
            Part::Var(name) => Some(name.as_str()),
            Part::Text(_) => None,
        })
    }

    /// `$NAME` and `${NAME}` are references, `$$` is a dollar sign.
    fn parse(text: &str) -> Result<Vec<Part>, String> {
        let mut parts = Vec::new();
        let mut literal = String::new();
        let mut rest = text;
        while let Some(at) = rest.find('$') {
            literal.push_str(&rest[..at]);
            rest = &rest[at + 1..];
            if let Some(after) = rest.strip_prefix('$') {
                literal.push('$');
                rest = after;
                continue;
            }
            let (name, after) = match rest.strip_prefix('{') {
                Some(braced) => braced.split_once('}').unwrap_or(("", "")),
                None => rest.split_at(rest.bytes().take_while(|b| is_name_byte(*b)).count()),
            };
            if !is_env_name(name) {
                return Err(
                    "`$` must start a reference like $NAME or ${NAME}; write $$ for a dollar sign".into()
                );
            }
            if !literal.is_empty() {
                parts.push(Part::Text(std::mem::take(&mut literal)));
            }
            parts.push(Part::Var(name.to_owned()));
            rest = after;
        }
        literal.push_str(rest);
        if !literal.is_empty() {
            parts.push(Part::Text(literal));
        }
        Ok(parts)
    }
}

/// An `http(s)` URL without credentials or fragment. Its host has only characters that no URL
/// parser reads differently, so what the allowlist compared is what is connected to.
#[derive(Debug, Clone, PartialEq)]
pub struct McpUrl {
    pub text: String,
    pub https: bool,
    /// As [`McpHost::host`].
    pub host: String,
    /// The port, also when it is the scheme's default.
    pub port: u16,
}

impl McpUrl {
    fn parse(text: &str) -> Result<Self, &'static str> {
        let (https, rest) = match (text.strip_prefix("https://"), text.strip_prefix("http://")) {
            (Some(rest), _) => (true, rest),
            (_, Some(rest)) => (false, rest),
            _ => return Err("must start with https:// or http://"),
        };
        if !text.bytes().all(|b| b.is_ascii_graphic()) || text.contains(['#', '\\']) {
            return Err("must be plain ASCII without blanks, \"\\\" or a fragment");
        }
        if has_reference(text) {
            return Err("cannot hold a reference; put the secret into `headers`");
        }
        let authority = &rest[..rest.find(['/', '?']).unwrap_or(rest.len())];
        if authority.contains('@') {
            return Err("must not hold a user name or password; put the secret into `headers`");
        }
        let (host, port) = split_authority(authority).ok_or("has no valid host and port")?;
        Ok(Self { text: text.to_owned(), https, host, port: port.unwrap_or(default_port(https)) })
    }

    fn is_loopback(&self) -> bool {
        let v6 = self.host.strip_prefix('[').and_then(|h| h.strip_suffix(']'));
        self.host == "localhost"
            || self.host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
            || v6.is_some_and(|ip| ip.parse::<Ipv6Addr>().is_ok_and(|ip| ip.is_loopback()))
    }

    /// How [`Mcp::project_hosts`] would list this address.
    fn address(&self) -> String {
        if self.port == default_port(self.https) {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// An entry of [`Mcp::project_hosts`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpHost {
    /// A name in lower case or an address; one of IPv6 has brackets and its one short form.
    pub host: String,
    /// `None` is the default port of whatever scheme is used.
    pub port: Option<u16>,
}

impl McpHost {
    fn permits(&self, url: &McpUrl) -> bool {
        self.host == url.host && self.port.unwrap_or(default_port(url.https)) == url.port
    }
}

fn default_port(https: bool) -> u16 {
    if https {
        443
    } else {
        80
    }
}

/// `host` or `host:port`, the host as in [`McpHost`]. `None` unless it is a name or an address of plain
/// characters.
fn split_authority(text: &str) -> Option<(String, Option<u16>)> {
    let (host, port) = match text.strip_prefix('[') {
        Some(rest) => {
            let (address, after) = rest.split_once(']')?;
            let address: Ipv6Addr = address.parse().ok()?;
            (format!("[{address}]"), if after.is_empty() { None } else { Some(after.strip_prefix(':')?) })
        }
        None => match text.split_once(':') {
            Some((host, port)) => (host.to_owned(), Some(port)),
            None => (text.to_owned(), None),
        },
    };
    let host = host.to_ascii_lowercase();
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"-._".contains(&b);
    if host.is_empty() || !(host.starts_with('[') || host.bytes().all(plain)) {
        return None;
    }
    let port = match port {
        Some(p) if p.bytes().all(|b| b.is_ascii_digit()) => Some(p.parse().ok().filter(|p| *p > 0)?),
        Some(_) => return None,
        None => None,
    };
    Some((host, port))
}

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_env_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with(|c: char| c.is_ascii_digit()) && name.bytes().all(is_name_byte)
}

/// Whether text that is taken literally looks like it was meant as a reference.
fn has_reference(text: &str) -> bool {
    text.split('$').skip(1).any(|s| s.starts_with(|c: char| c == '{' || c == '_' || c.is_ascii_alphabetic()))
}

/// RFC 9110 `token`.
fn is_token(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// Variables of ader itself: provider credentials, their endpoints and the proxy, the handover.
fn is_reserved_var(name: &str) -> bool {
    CREDENTIAL_VARS.contains(&name) || HANDOVER_OTHER.contains(&name) || name == FD_VAR
}

fn at(table: &dyn TableLike, key: &str, item: &Item) -> Option<std::ops::Range<usize>> {
    table.get_key_value(key).and_then(|(k, _)| k.span()).or_else(|| item.span())
}

impl Source<'_> {
    /// Reads the `[mcp]` section and notes in `set` which of its keys the file has.
    pub(crate) fn mcp(
        &self,
        item: &Item,
        set: &mut BTreeMap<String, Option<usize>>,
    ) -> Result<Mcp, ConfigError> {
        let mut out = Mcp::default();
        let Some(table) = item.as_table_like() else {
            return Err(self.error(
                item.span(),
                Some("mcp"),
                format!("expected a table, got {}", describe(item)),
            ));
        };
        for (name, item) in table.iter() {
            let field = format!("mcp.{name}");
            let span = at(table, name, item);
            let line = self.error(span.clone(), None, "").line;
            set.insert(field.clone(), line);
            match name {
                PROJECT_ENV => out.project_env = self.project_env(item, &field)?,
                PROJECT_HOSTS => out.project_hosts = self.project_hosts(item, &field)?,
                _ => {
                    let Some(server) = item.as_table_like() else {
                        return Err(self.error(
                            span,
                            Some(&field),
                            format!(
                                "expected a server table [mcp.<name>], got {}; other keys here: {PROJECT_ENV}, {PROJECT_HOSTS}",
                                describe(item)
                            ),
                        ));
                    };
                    if name.trim().is_empty() || name.chars().any(char::is_control) {
                        return Err(self.error(span, Some("mcp"), format!("server name {name:?} is blank")));
                    }
                    if name.chars().count() > MAX_SERVER_NAME_CHARS {
                        let why = format!("a server name has at most {MAX_SERVER_NAME_CHARS} characters");
                        return Err(self.error(span, Some(&field), why));
                    }
                    // `tools` is the root of every name in a script, so nothing below it can be called that.
                    if name == "tools" {
                        return Err(self.error(span, Some(&field), "a server cannot be called `tools`"));
                    }
                    for (key, item) in server.iter() {
                        let line = self.error(at(server, key, item), None, "").line;
                        set.insert(format!("{field}.{key}"), line);
                    }
                    let server = self.mcp_server(server, &field, line)?;
                    out.servers.insert(name.to_owned(), server);
                }
            }
        }
        Ok(out)
    }

    fn mcp_server(
        &self,
        table: &dyn TableLike,
        field: &str,
        line: Option<usize>,
    ) -> Result<McpServer, ConfigError> {
        self.check_keys(table, field, SERVER_KEYS)?;
        let sub = |key: &str| format!("{field}.{key}");
        let enabled = table.get("enabled").map_or(Ok(true), |i| self.boolean(i, &sub("enabled")))?;
        // Whether it goes with the rest is `merge`'s to say: in a project file it is refused in any case.
        let sandbox = table.get("sandbox").map_or(Ok(true), |i| self.boolean(i, &sub("sandbox")))?;
        // A key that belongs to the other transport would be ignored: an error instead.
        let misplaced = |key: &str, needs: &str| match table.get(key) {
            None => Ok(()),
            Some(item) => {
                Err(self.error(at(table, key, item), Some(&sub(key)), format!("only goes with `{needs}`")))
            }
        };
        let transport = match (table.get("command"), table.get("url")) {
            (Some(_), Some(url)) => {
                return Err(self.error(
                    at(table, "url", url),
                    Some(&sub("url")),
                    "a server has either `command` or `url`, not both",
                ))
            }
            (Some(command), None) => {
                misplaced("headers", "url")?;
                let (program, args) = self.mcp_command(command, &sub("command"))?;
                let env = self.templates(table.get("env"), &sub("env"), Values::Env)?;
                Some(McpTransport::Stdio { program, args, env })
            }
            (None, Some(url)) => {
                misplaced("env", "command")?;
                let text = self.string(url, &sub("url"))?;
                let parsed = McpUrl::parse(&text)
                    .map_err(|why| self.error(url.span(), Some(&sub("url")), format!("the URL {why}")))?;
                let headers = self.templates(table.get("headers"), &sub("headers"), Values::Headers)?;
                Some(McpTransport::Http { url: parsed, headers })
            }
            (None, None) => {
                misplaced("env", "command")?;
                misplaced("headers", "url")?;
                if enabled {
                    return Err(ConfigError {
                        line,
                        ..self.error(None, Some(field), "needs `command` (stdio) or `url` (HTTP)")
                    });
                }
                None
            }
        };
        let sandbox_set = table.get("sandbox").map(|i| self.error(at(table, "sandbox", i), None, "").line);
        let file = self.path.to_path_buf();
        Ok(McpServer { enabled, global: false, sandbox, sandbox_set, transport, file, line })
    }

    /// A program name as in `allow.exec`, and its arguments, which are taken as they are.
    fn mcp_command(&self, item: &Item, field: &str) -> Result<(String, Vec<String>), ConfigError> {
        let array = item.as_array().filter(|a| !a.is_empty()).ok_or_else(|| {
            self.error(
                item.span(),
                Some(field),
                format!("expected an array of a program name and its arguments, got {}", describe(item)),
            )
        })?;
        let mut words = Vec::with_capacity(array.len());
        for value in array {
            let word = value.as_str().ok_or_else(|| {
                self.error(
                    value.span(),
                    Some(field),
                    format!("expected an array of strings, got entry {}", value.to_string().trim()),
                )
            })?;
            if has_reference(word) || word.contains('\0') {
                return Err(self.error(
                    value.span(),
                    Some(field),
                    "an argument cannot hold a reference or NUL (every process can read arguments); use `env`",
                ));
            }
            words.push(word.to_owned());
        }
        let program = words.remove(0);
        if program.trim().is_empty() || program.contains(['/', '\\']) || program.contains("..") {
            return Err(self.error(
                array.get(0).and_then(|v| v.span()),
                Some(field),
                format!("program {program:?} must be a bare program name, which is looked up on PATH"),
            ));
        }
        Ok((program, words))
    }

    fn templates(
        &self,
        item: Option<&Item>,
        field: &str,
        kind: Values,
    ) -> Result<BTreeMap<String, Template>, ConfigError> {
        let mut out: BTreeMap<String, Template> = BTreeMap::new();
        let Some(item) = item else { return Ok(out) };
        let Some(table) = item.as_table_like() else {
            return Err(self.error(
                item.span(),
                Some(field),
                format!("expected a table of strings, got {}", describe(item)),
            ));
        };
        for (name, item) in table.iter() {
            let field = format!("{field}.{name}");
            let fail = |why: String| self.error(at(table, name, item), Some(&field), why);
            // The value is not repeated: it may be a secret that was written here by mistake.
            let text = item.as_str().ok_or_else(|| fail("expected a string".to_owned()))?;
            if text.contains('\0') {
                return Err(fail("the value holds NUL".to_owned()));
            }
            let parts = Template::parse(text).map_err(fail)?;
            if let Some(why) = kind.problem(name, &parts) {
                return Err(fail(format!("`{name}` {why}")));
            }
            if kind == Values::Headers && out.keys().any(|k| k.eq_ignore_ascii_case(name)) {
                return Err(fail(format!("header `{name}` is given twice")));
            }
            let line = self.error(at(table, name, item), None, "").line;
            out.insert(name.to_owned(), Template { parts, line });
        }
        Ok(out)
    }

    fn project_env(&self, item: &Item, field: &str) -> Result<Vec<String>, ConfigError> {
        let names = self.strings(item, field)?;
        for name in &names {
            let why = if !is_env_name(name) {
                "is not a variable name"
            } else if is_reserved_var(name) {
                "belongs to ader itself; a project file can never reference it"
            } else {
                continue;
            };
            return Err(self.error(item.span(), Some(field), format!("{name:?} {why}")));
        }
        Ok(names)
    }

    fn project_hosts(&self, item: &Item, field: &str) -> Result<Vec<McpHost>, ConfigError> {
        let host = |entry: String| {
            split_authority(&entry).map(|(host, port)| McpHost { host, port }).ok_or_else(|| {
                let why = format!("{entry:?} is not a host or host:port (no scheme, path or wildcard)");
                self.error(item.span(), Some(field), why)
            })
        };
        self.strings(item, field)?.into_iter().map(host).collect()
    }
}

/// What a table of [`Template`]s is for.
#[derive(Clone, Copy, PartialEq)]
enum Values {
    Env,
    Headers,
}

impl Values {
    fn problem(self, name: &str, parts: &[Part]) -> Option<String> {
        match self {
            Self::Env => (!is_env_name(name)).then(|| "is not a variable name".to_owned()),
            Self::Headers => header_problem(name, parts),
        }
    }
}

fn header_problem(name: &str, parts: &[Part]) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    if !is_token(name) {
        Some("is not a header name".into())
    } else if CLIENT_HEADERS.contains(&lower.as_str()) || lower.starts_with("mcp-") {
        Some("is a header the client writes itself".into())
    } else if CREDENTIAL_HEADERS.contains(&lower.as_str()) && !parts.iter().any(|p| matches!(p, Part::Var(_)))
    {
        Some("carries a credential: write it as a reference like \"Bearer $NAME\"".into())
    } else if parts
        .iter()
        .any(|p| matches!(p, Part::Text(t) if !t.bytes().all(|b| b == b' ' || b.is_ascii_graphic())))
    {
        Some("must be plain ASCII on one line".into())
    } else {
        None
    }
}

/// The servers in effect. A project file may switch off a server of the global file, and may add
/// servers of its own; one that references a variable or names a host needs the global file's
/// permission, because a cloned repository could otherwise send either anywhere.
pub(crate) fn merge(
    global: Option<&Layer>,
    project: Option<&Layer>,
    backend: SandboxBackend,
) -> Result<Mcp, ConfigError> {
    let mut out = global.map(|g| g.config.mcp.clone()).unwrap_or_default();
    for (name, server) in &mut out.servers {
        server.global = true;
        if let (Some(line), None | Some(McpTransport::Http { .. })) = (server.sandbox_set, &server.transport)
        {
            return Err(ConfigError {
                path: server.file.clone(),
                line,
                field: Some(format!("mcp.{name}.sandbox")),
                message: "only goes with `command`".to_owned(),
                global_lookup: false,
                loosens: false,
            });
        }
    }
    let Some(project) = project else { return Ok(out) };
    for (name, server) in &project.config.mcp.servers {
        let refuse = |key: &str, line: Option<usize>, message: String| {
            let field = format!("mcp.{name}{key}");
            ConfigError {
                path: server.file.clone(),
                line: line.or_else(|| project.set.get(&field).copied().flatten()),
                field: Some(field),
                message,
                loosens: true,
                global_lookup: false,
            }
        };
        // The same name is the same server. Two names that scripts would write alike are two servers: the
        // catalog numbers the project's.
        if let Some(global) = out.servers.get_mut(name) {
            let at = format!(
                "{}{}",
                global.file.display(),
                global.line.map_or(String::new(), |line| format!(":{line}"))
            );
            if server.transport.is_some() {
                return Err(refuse(
                    "",
                    None,
                    format!("the global file defines `{name}` ({at}); a project file may only switch it off (enabled = false)"),
                ));
            }
            global.enabled &= server.enabled;
            continue;
        }
        if let (true, Some(transport)) = (server.enabled, &server.transport) {
            for (key, entry, template) in transport.templates() {
                for var in template.vars() {
                    let why = if is_reserved_var(var) {
                        format!("`{var}` belongs to ader itself; a project file can never reference it")
                    } else if !out.project_env.iter().any(|allowed| allowed == var) {
                        format!(
                            "a project file may reference `{var}` only if the global file lists it in mcp.{PROJECT_ENV}"
                        )
                    } else {
                        continue;
                    };
                    return Err(refuse(&format!(".{key}.{entry}"), template.line, why));
                }
            }
            match transport {
                McpTransport::Http { url, headers } => {
                    if !out.project_hosts.iter().any(|host| host.permits(url)) {
                        let address = url.address();
                        return Err(refuse(
                            ".url",
                            None,
                            format!("a project file may use `{address}` only if the global file lists it in mcp.{PROJECT_HOSTS}"),
                        ));
                    }
                    if !url.https && !url.is_loopback() && headers.values().any(|t| t.vars().next().is_some())
                    {
                        return Err(refuse(
                            ".url",
                            None,
                            "a project file may send a referenced variable only over https://".to_owned(),
                        ));
                    }
                }
                McpTransport::Stdio { .. } if backend == SandboxBackend::Off => {
                    return Err(refuse(
                        ".command",
                        None,
                        "a server of a project file runs only inside the OS sandbox, which is off here; define it in the global file".to_owned(),
                    ));
                }
                McpTransport::Stdio { .. } => {}
            }
        }
        out.servers.insert(name.clone(), server.clone());
    }
    // Such a server needs no entry in `allow.exec`, starts in the project and takes code from there (`npx`), and
    // the sandbox is what holds it.
    let own_choice = global.is_some_and(|g| g.set.contains_key("sandbox.backend"));
    if backend == SandboxBackend::Off && !own_choice {
        let relies = |(_, s): &(&String, &McpServer)| {
            s.global && s.enabled && s.sandbox && matches!(s.transport, Some(McpTransport::Stdio { .. }))
        };
        if let Some((name, server)) = out.servers.iter().find(relies) {
            let line = server.line.map_or(String::new(), |line| format!(":{line}"));
            return Err(ConfigError {
                path: PathBuf::from(crate::FILE_NAME),
                line: project.set.get("sandbox.backend").copied().flatten(),
                field: Some("sandbox.backend".to_owned()),
                message: format!(
                    "the MCP server `{name}` of the global file ({}{line}) runs in the sandbox; a project file may \
                     switch that off only together with the server (`[mcp.{name}]` enabled = false)",
                    server.file.display()
                ),
                global_lookup: false,
                loosens: true,
            });
        }
    }
    Ok(out)
}

/// What only the global file may say: the field a project file sets all the same, its line and the reason.
pub(crate) fn check_project(project: &Layer) -> Option<(String, Option<usize>, &'static str)> {
    let permission = PERMISSIONS.iter().find_map(|key| {
        let field = format!("mcp.{key}");
        let line = *project.set.get(&field)?;
        Some((
            field,
            line,
            "only the global file may set this: it says what the servers of a project file may do",
        ))
    });
    permission.or_else(|| {
        project.config.mcp.servers.iter().find_map(|(name, server)| {
            let why = "only the global file may set this: it says which server runs outside the sandbox";
            Some((format!("mcp.{name}.sandbox"), server.sandbox_set?, why))
        })
    })
}
