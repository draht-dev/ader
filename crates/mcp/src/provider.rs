//! The servers of one task as a [`ToolProvider`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use ader_engine::{CallContext, HostError};
use ader_tools::{
    Launcher, Listing, NamespaceInfo, ProjectAccess, ServiceProgram, Source, ToolEntry, ToolProvider,
    TruncateField,
};
use serde_json::{json, Map, Value};

use crate::http::Http;
use crate::params::{self, Mirror};
use crate::rpc::{complete, list_tools, Fail, Limit, Reply};
use crate::stdio::Stdio;

/// How long starting and greeting a server may take: `npx -y` downloads it first. A call of a tool has the time
/// of its script.
const START_WAIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 30 });
/// How long listing its tools may take after that.
const LIST_WAIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 20 });
/// Tools left out that a namespace names, with the reason.
const NAMED_LEFT_OUT: usize = 5;

/// One server of the task.
pub(crate) struct Server {
    pub name: String,
    /// The namespace, as the catalog's path has it.
    pub namespace: String,
    pub connection: Connection,
}

pub(crate) enum Connection {
    Stdio {
        program: ServiceProgram,
        launcher: Arc<Launcher>,
        state: Mutex<Slot>,
    },
    Http {
        http: Http,
        /// By tool name, from the last listing.
        mirrors: Mutex<BTreeMap<String, Vec<Mirror>>>,
    },
}

#[derive(Default)]
pub(crate) struct Slot {
    running: Option<Box<Stdio>>,
    /// Was still busy when the task was cancelled. It is of no use and only has to end.
    cancelled: Option<Box<Stdio>>,
    /// The server was found to need `initialize`.
    legacy: bool,
}

/// What the catalog says of the namespace of server `name`. It can be looked up by that name too.
pub(crate) fn info(name: &str, namespace: &str) -> NamespaceInfo {
    let info = NamespaceInfo::new(&[namespace]);
    if name == namespace {
        info
    } else {
        info.alias(name)
    }
}

impl Server {
    /// Runs `exchange` with the program, started if it does not run. After a failure it is ended: what it
    /// would still answer belongs to a request nobody waits for. What it changed in the project is
    /// applied or refused before the result is given out.
    fn with_program<T>(
        &self,
        limit: Limit,
        exchange: impl FnOnce(&mut Stdio) -> Result<T, Fail>,
    ) -> Result<T, Fail> {
        let Connection::Stdio { program, launcher, state } = &self.connection else {
            return Err(Fail::protocol("it is no program"));
        };
        let offline = |fail: Fail| if launcher.is_offline(program) { fail.without_network() } else { fail };
        let mut slot = state.lock().unwrap_or_else(PoisonError::into_inner);
        // It waited for its turn, and may be over by now. Then the server is not its business.
        limit.check()?;
        drop(slot.cancelled.take());
        let running = slot.running.take().and_then(|s| s.if_usable());
        let mut server = match running {
            Some(server) => server,
            None => {
                let setup = limit.at_most(Instant::now() + START_WAIT);
                let server = Stdio::open(program, launcher, slot.legacy, setup).map_err(offline)?;
                slot.legacy = server.is_legacy();
                server
            }
        };
        let result = match exchange(&mut server) {
            // The task is over, and the user waits for all its servers to end. This one gets its time with
            // the others. In a sandbox its changes have to go before anything else happens in the project. When
            // only the script is over, the task goes on, and the server must not work on beside it.
            Err(Fail::Cancelled) if !server.is_confined() && limit.ctx.cancel.load(Ordering::SeqCst) => {
                slot.cancelled = Some(Box::new(server));
                return Err(Fail::Cancelled);
            }
            result => result.map_err(offline)?,
        };
        slot.running = server.settle(limit.ctx)?.map(Box::new);
        Ok(result)
    }

    fn list(&self, limit: Limit) -> Result<Listing, Fail> {
        let (tools, greeting) = match &self.connection {
            Connection::Stdio { .. } => self.with_program(limit, |server| {
                let greeting = server.greeting.clone();
                let limit = limit.at_most(Instant::now() + LIST_WAIT);
                let tools = list_tools(&greeting, |params| server.request("tools/list", params, limit))?;
                Ok((tools, greeting))
            })?,
            Connection::Http { http, .. } => {
                let greeting = http.session(limit.at_most(Instant::now() + START_WAIT))?.greeting.clone();
                let limit = limit.at_most(Instant::now() + LIST_WAIT);
                let ask = |params| http.request("tools/list", params, &Vec::new(), limit);
                (list_tools(&greeting, ask)?, greeting)
            }
        };
        let mut left_out = Vec::new();
        let mut names = BTreeSet::new();
        let mut found = Vec::new();
        let mut mirrored = BTreeMap::new();
        for tool in &tools {
            let name = tool.get("name").and_then(Value::as_str).unwrap_or_default();
            let checked = check(tool, name, &names).and_then(|()| match &self.connection {
                Connection::Http { .. } => params::mirrors(&tool["inputSchema"]),
                Connection::Stdio { .. } => Ok(Vec::new()),
            });
            match checked {
                Ok(mirrors) => {
                    names.insert(name.to_owned());
                    mirrored.insert(name.to_owned(), mirrors);
                    found.push(self.entry(name, tool));
                }
                Err(why) => left_out.push(format!("`{name}` ({why})")),
            }
        }
        if let Connection::Http { mirrors, .. } = &self.connection {
            *mirrors.lock().unwrap_or_else(PoisonError::into_inner) = mirrored;
        }
        let mut instructions = String::new();
        if tools.is_empty() {
            instructions = "This server has no tools. ".to_owned();
        }
        if !left_out.is_empty() {
            let more = left_out.len().saturating_sub(NAMED_LEFT_OUT);
            left_out.truncate(NAMED_LEFT_OUT);
            instructions = format!("Tools with a broken definition are left out: {}", left_out.join(", "));
            instructions.push_str(&if more > 0 { format!(" and {more} more. ") } else { ". ".to_owned() });
        }
        instructions.push_str(&greeting.instructions);
        Ok(Listing { info: info(&self.name, &self.namespace).instructions(&instructions), tools: found })
    }

    fn entry(&self, name: &str, tool: &Value) -> ToolEntry {
        let description = tool.get("description").or_else(|| tool.get("title")).and_then(Value::as_str);
        ToolEntry::new(&[&self.namespace], name, Source::Mcp)
            .description(description.unwrap_or_default())
            .input_schema(tool["inputSchema"].clone())
            .output_schema(result_schema(tool.get("outputSchema").filter(|s| s.is_object())))
    }

    fn call(&self, tool: &str, args: &Value, limit: Limit) -> Result<Reply, Fail> {
        let mut request = Map::new();
        request.insert("name".into(), tool.into());
        request.insert("arguments".into(), args.clone());
        match &self.connection {
            Connection::Stdio { .. } => {
                self.with_program(limit, |server| server.request("tools/call", request, limit))
            }
            Connection::Http { http, mirrors } => {
                // Not held during the request: calls of one script run at the same time.
                let known = mirrors.lock().unwrap_or_else(PoisonError::into_inner).get(tool).cloned();
                let mirrors = known.unwrap_or_default();
                let mut headers = vec![("Mcp-Name".to_owned(), params::encode(tool))];
                headers
                    .extend(params::headers(&mirrors, args).map_err(|why| Fail::Host(HostError::new(why)))?);
                http.request("tools/call", request, &headers, limit)
            }
        }
    }
}

/// Whether a listed tool can be offered at all.
fn check(tool: &Value, name: &str, taken: &BTreeSet<String>) -> Result<(), String> {
    if name.is_empty() {
        Err("it has no name".into())
    } else if taken.contains(name) {
        Err("a second tool of that name".into())
    } else if !tool.get("inputSchema").is_some_and(Value::is_object) {
        Err("it has no input schema".into())
    } else {
        Ok(())
    }
}

/// The type of what a script gets, see [`output`].
fn result_schema(structured: Option<&Value>) -> Value {
    let mut schema = json!({
        "type": "object",
        "properties": {
            "text": {"type": "string"},
            "other": {"type": "array", "items": {}},
            "omitted_bytes": {"type": "number"},
            "full_output": {"type": "string"},
        },
        "required": ["text"],
    });
    if let Some(structured) = structured {
        let mut structured = structured.clone();
        nest_references(&mut structured);
        schema["properties"]["structured"] = structured;
        schema["required"] = json!(["text", "structured"]);
    } else {
        schema["properties"]["structured"] = json!({});
    }
    schema
}

/// References are resolved from the root of a schema, and this one is now a part of another.
fn nest_references(schema: &mut Value) {
    match schema {
        Value::Object(object) => {
            for (key, value) in object {
                match value {
                    Value::String(target) if key == "$ref" && (target == "#" || target.starts_with("#/")) => {
                        target.insert_str(1, "/properties/structured");
                    }
                    value => nest_references(value),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(nest_references),
        _ => {}
    }
}

/// What a script gets for a result: `text`, all text blocks; `structured`, the structured content; and
/// `other`, every other block as it came. `promised`: the tool declares an output schema.
fn output(server: &str, tool: &str, result: Value, promised: bool) -> Result<Value, HostError> {
    let fail = |why: &str| Fail::protocol(why).into_host_error(server);
    let mut result = complete(result).map_err(|e| e.into_host_error(server))?;
    let structured = result.get_mut("structuredContent").map(Value::take);
    let blocks = match result.get_mut("content").map(Value::take) {
        Some(Value::Array(blocks)) => blocks,
        None if structured.is_some() => Vec::new(),
        _ => return Err(fail("its result has no list of content")),
    };
    let mut texts = Vec::new();
    let mut other = Vec::new();
    for block in blocks {
        match block.get("text").and_then(Value::as_str) {
            Some(text) if block["type"] == "text" => texts.push(text.to_owned()),
            _ => other.push(block),
        }
    }
    let text = texts.join("\n");
    let is_error = result.get("isError").and_then(Value::as_bool).unwrap_or(false);
    if !is_error && promised && structured.is_none() {
        return Err(fail("the tool ran, but its result lacks the structured content it declares"));
    }
    let mut out = Map::new();
    if let Some(structured) = structured {
        out.insert("structured".into(), structured);
    }
    if !other.is_empty() {
        out.insert("other".into(), other.into());
    }
    if is_error {
        let text = if text.is_empty() { "the tool failed and gave no reason".to_owned() } else { text };
        out.insert("server".into(), server.into());
        out.insert("tool".into(), tool.into());
        return Err(HostError { name: "McpToolError".into(), message: text, fields: out });
    }
    out.insert("text".into(), text.into());
    Ok(out.into())
}

pub(crate) struct McpProvider {
    pub servers: Vec<Arc<Server>>,
}

impl McpProvider {
    fn server(&self, namespace: &[String]) -> Result<&Server, HostError> {
        let found = self.servers.iter().find(|s| namespace.first() == Some(&s.namespace));
        found.map(Arc::as_ref).ok_or_else(|| {
            HostError::new(format!("no MCP server is configured for `{}`", namespace.join(".")))
        })
    }

    /// A program may write whatever `exec` may. One outside the sandbox does what it wants when it wants, like
    /// a server behind a URL, so taking turns with it would hold up others for nothing. What a server says about
    /// its tools (`readOnlyHint`) is not relied on.
    fn access(&self, namespace: &[String]) -> ProjectAccess {
        match self.server(namespace).map(|s| &s.connection) {
            Ok(Connection::Http { .. }) => ProjectAccess::None,
            Ok(Connection::Stdio { program, .. }) if !program.sandbox => ProjectAccess::None,
            _ => ProjectAccess::Write,
        }
    }
}

/// Each program is given a moment to end by itself. They get it at the same time.
impl Drop for McpProvider {
    fn drop(&mut self) {
        thread::scope(|scope| {
            for server in &self.servers {
                let Connection::Stdio { state, .. } = &server.connection else { continue };
                let mut slot = state.lock().unwrap_or_else(PoisonError::into_inner);
                for server in [slot.running.take(), slot.cancelled.take()].into_iter().flatten() {
                    // Without a thread it ends here and now.
                    let _ = thread::Builder::new().spawn_scoped(scope, move || drop(server));
                }
            }
        });
    }
}

impl ToolProvider for McpProvider {
    fn project_access(&self, tool: &ToolEntry) -> ProjectAccess {
        self.access(&tool.namespace)
    }

    /// The launcher checks the program when it starts a server; a URL was checked with the configuration.
    fn policy(&self, _tool: &ToolEntry, _args: &Value) -> Result<(), HostError> {
        Ok(())
    }

    fn budget(&self, _tool: &ToolEntry, _args: &Value) -> Result<(), HostError> {
        Ok(())
    }

    fn truncate(&self, _tool: &ToolEntry) -> &'static [TruncateField<'static>] {
        &[TruncateField { field: "text", prefix: "" }]
    }

    fn call(&self, tool: &ToolEntry, args: &Value, ctx: &CallContext<'_>) -> Result<Value, HostError> {
        let server = self.server(&tool.namespace)?;
        let fail = |e: Fail| e.into_host_error(&server.name);
        let result = match server.call(&tool.name, args, Limit { until: ctx.deadline, ctx }).map_err(fail)? {
            Reply::Result(result) => result,
            Reply::Error(error) => return Err(fail(Fail::Rpc(error))),
        };
        let required = tool.output_schema.as_ref().and_then(|s| s["required"].as_array());
        let promised = required.is_some_and(|r| r.iter().any(|name| name == "structured"));
        output(&server.name, &tool.name, result, promised)
    }

    fn list(&self, namespace: &[String], ctx: &CallContext<'_>) -> Result<Listing, HostError> {
        let server = self.server(namespace)?;
        server.list(Limit { until: ctx.deadline, ctx }).map_err(|e| e.into_host_error(&server.name))
    }

    fn list_access(&self, namespace: &[String]) -> ProjectAccess {
        self.access(namespace)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;
    use crate::test_server::{self, greeting, result, Answer};

    /// Greeting a server and listing its tools each have their time, over HTTP as over stdio (here both
    /// have two seconds).
    #[test]
    fn a_slow_greeting_takes_no_time_from_the_listing() {
        let list = |greets: Duration, lists: Duration| {
            let slow = test_server::Server::start(move |request| match request.method() {
                "server/discover" => {
                    thread::sleep(greets);
                    Answer::json(200, &result(request, &greeting()))
                }
                _ => {
                    thread::sleep(lists);
                    Answer::json(200, &result(request, &json!({"tools": []})))
                }
            });
            let http = Http::new(slow.url.clone(), Vec::new());
            let connection = Connection::Http { http, mirrors: Mutex::default() };
            let server = Server { name: "docs".into(), namespace: "docs".into(), connection };
            let cancel = AtomicBool::new(false);
            let ctx = CallContext::new(Instant::now() + Duration::from_secs(60), &cancel);
            server.list(Limit { until: ctx.deadline, ctx: &ctx }).map(|_| ())
        };
        let (short, long) = (Duration::from_millis(1300), Duration::from_millis(2600));
        thread::scope(|scope| {
            let both = scope.spawn(|| list(short, short));
            let greeting = scope.spawn(|| list(long, Duration::ZERO));
            let listing = scope.spawn(|| list(Duration::ZERO, long));
            assert_eq!(both.join().unwrap(), Ok(()));
            assert_eq!(greeting.join().unwrap(), Err(Fail::Deadline));
            assert_eq!(listing.join().unwrap(), Err(Fail::Deadline));
        });
    }
}
