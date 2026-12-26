//! MCP client: the tools of the servers in `[mcp.<name>]`, callable by scripts as
//! `tools.<name>.<tool>(...)`. See docs/mcp.md.
//!
//! [`Servers::resolve`] looks up the secrets the configuration refers to, once and before anything runs.
//! [`Servers::attach`] adds the servers to the host of one task: they are started or contacted when a
//! script first needs them, and end when the host is dropped.
//!
//! The client is synchronous and small on purpose: tools only, over stdio and Streamable HTTP, in the
//! stateless revision 2026-07-28 and the older ones that begin with `initialize`.

mod http;
mod params;
mod provider;
mod rpc;
mod stdio;
#[cfg(test)]
#[path = "../tests/common/server.rs"]
mod test_server;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use ader_config::{ConfigError, Mcp, McpServer, McpTransport, Part, Template};
use ader_credentials::{is_protocol_text, MIN_CREDENTIAL_BYTES};
use ader_tools::{
    CatalogBuilder, CatalogError, Names, ServiceProgram, Source, ToolCatalog, ToolHost, OWN_NAMESPACES,
};

use crate::provider::{Connection, McpProvider, Server};

/// The configured servers with their secrets filled in.
#[derive(Clone, Default)]
pub struct Servers {
    servers: Vec<Resolved>,
    secrets: Vec<String>,
}

// The secrets must not reach a log through `{:?}`.
impl fmt::Debug for Servers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.servers.iter().map(|s| &s.name)).finish()
    }
}

#[derive(Clone)]
struct Resolved {
    name: String,
    namespace: String,
    transport: Transport,
}

#[derive(Clone)]
enum Transport {
    Stdio(ServiceProgram),
    Http { url: String, headers: Vec<(String, String)> },
}

impl Servers {
    /// Looks up every variable the enabled servers refer to. The error names the variable, never its value.
    pub fn resolve(config: &Mcp, lookup: &dyn Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let mut out = Self::default();
        let mut namespaces = namespaces(config);
        for (name, server, transport) in config.enabled() {
            let transport = match transport {
                McpTransport::Stdio { program, args, env } => Transport::Stdio(ServiceProgram {
                    name: program.clone(),
                    args: args.clone(),
                    env: out.fill(server, &format!("mcp.{name}.env"), env, false, lookup)?,
                    global: server.global,
                    sandbox: server.sandbox,
                }),
                McpTransport::Http { url, headers } => Transport::Http {
                    url: url.text.clone(),
                    headers: out.fill(server, &format!("mcp.{name}.headers"), headers, true, lookup)?,
                },
            };
            let namespace = namespaces.remove(name).unwrap_or_else(|| name.to_owned());
            out.servers.push(Resolved { name: name.to_owned(), namespace, transport });
        }
        Ok(out)
    }

    fn fill(
        &mut self,
        server: &McpServer,
        field: &str,
        values: &BTreeMap<String, Template>,
        header: bool,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Vec<(String, String)>, ConfigError> {
        let mut out = Vec::new();
        for (key, template) in values {
            let fail = |message: String| ConfigError {
                path: server.file.clone(),
                line: template.line,
                field: Some(format!("{field}.{key}")),
                message,
                global_lookup: false,
                loosens: false,
            };
            let mut text = String::new();
            for part in &template.parts {
                let var = match part {
                    Part::Text(literal) => {
                        text.push_str(literal);
                        continue;
                    }
                    Part::Var(var) => var,
                };
                let value = lookup(var).filter(|v| !v.trim().is_empty()).ok_or_else(|| {
                    fail(format!(
                        "the environment variable {var} is not set; set it or write `enabled = false`"
                    ))
                })?;
                // What the redactor would not mask must not pass as a secret.
                if value.trim().len() < MIN_CREDENTIAL_BYTES || is_protocol_text(value.trim()) {
                    return Err(fail(format!(
                        "the value of {var} is too short or too common to be masked in output (at least \
                         {MIN_CREDENTIAL_BYTES} bytes); if it is no secret, write it here directly"
                    )));
                }
                let usable = |b: u8| if header { matches!(b, b' '..=b'~') } else { b != 0 };
                let filled = if header { value.trim() } else { value.as_str() };
                if !filled.bytes().all(usable) {
                    return Err(fail(format!("the value of {var} has characters that cannot be used here")));
                }
                text.push_str(filled);
                self.keep_secret(&value);
            }
            out.push((key.clone(), text));
        }
        Ok(out)
    }

    /// Tools print a secret of several lines (a private key) line by line, so each line is one too.
    fn keep_secret(&mut self, value: &str) {
        self.secrets.push(value.to_owned());
        self.secrets.push(value.trim().to_owned());
        if value.trim().contains('\n') {
            self.secrets.extend(value.lines().map(|line| line.trim().to_owned()));
        }
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    /// Everything that has to be masked wherever ader shows, sends or stores text.
    pub fn secrets(&self) -> &[String] {
        &self.secrets
    }

    /// `catalog` with the names of the servers' namespaces, which is all the prompt says of them. Nothing
    /// here comes from a server.
    pub fn name_in(&self, catalog: &Arc<ToolCatalog>) -> Result<Arc<ToolCatalog>, CatalogError> {
        if self.is_empty() {
            return Ok(catalog.clone());
        }
        let mut builder = CatalogBuilder::from(&**catalog);
        for server in &self.servers {
            builder.add_namespace(provider::info(&server.name, &server.namespace));
        }
        builder.build().map(Arc::new)
    }

    /// Lets the scripts of `host` use the servers. Its catalog must come from [`Servers::name_in`], and its
    /// sandbox must be set up.
    #[must_use]
    pub fn attach(&self, host: ToolHost) -> ToolHost {
        if self.is_empty() {
            return host;
        }
        let launcher = Arc::new(host.launcher());
        let connect = |s: &Resolved| {
            let connection = match s.transport.clone() {
                Transport::Stdio(program) => {
                    Connection::Stdio { program, launcher: launcher.clone(), state: Mutex::default() }
                }
                Transport::Http { url, headers } => {
                    Connection::Http { http: http::Http::new(url, headers), mirrors: Mutex::default() }
                }
            };
            Arc::new(Server { name: s.name.clone(), namespace: s.namespace.clone(), connection })
        };
        let provider = McpProvider { servers: self.servers.iter().map(connect).collect() };
        let paths: Vec<_> = self.servers.iter().map(|s| vec![s.namespace.clone()]).collect();
        host.with_provider(Source::Mcp, Arc::new(provider)).with_late_namespaces(&Source::Mcp, &paths)
    }
}

/// The namespace of every server, as an identifier that the catalog leaves as it is. The servers of the global
/// file are named first, those that are switched off too, so that nothing in a project file moves or takes
/// their names. The first names of ader itself count as taken, whether the task has that namespace or not.
fn namespaces(config: &Mcp) -> BTreeMap<String, String> {
    let builtin = ToolCatalog::builtin();
    let own = builtin.entries().iter().filter_map(|tool| tool.id().split('.').next());
    let mut names = Names::default();
    own.chain(OWN_NAMESPACES.iter().copied()).for_each(|name| names.reserve(name));
    let mut out = BTreeMap::new();
    for global in [true, false] {
        let of_file = config.servers.iter().filter(|(_, server)| server.global == global);
        let named = names.assign(of_file.map(|(name, _)| name.as_str()));
        out.extend(named.into_iter().map(|(name, identifier)| (name.to_owned(), identifier)));
    }
    out
}
