//! JSON-RPC messages, the two protocol eras and what can go wrong in an exchange.

use std::time::Instant;

use ader_engine::{CallContext, HostError};
use ader_tools::misses_network;
use serde_json::{json, Map, Value};

/// The stateless revision: no handshake, every request says who asks.
pub(crate) const MODERN: &str = "2026-07-28";
/// Revisions that begin with `initialize`, newest first. The first one is what ader asks for.
const LEGACY: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// Longest message, either way.
pub(crate) const MAX_MESSAGE_BYTES: usize = ader_tools::MAX_LINE_BYTES;
/// Most tools of one server.
const MAX_TOOLS: usize = 2000;

const UNKNOWN_METHOD: i64 = -32601;
const HEADER_MISMATCH: i64 = -32020;
const MISSING_CAPABILITY: i64 = -32021;
const UNSUPPORTED_VERSION: i64 = -32022;

/// For a program in the sandbox.
const OFFLINE: &str = "in the sandbox it has no network. If it needs one (`npx -y` does), only the user can help, \
                       in the global ader.toml: install the server and list its folder in `sandbox.read`, or set \
                       `sandbox = false` for it (docs/mcp.md)";

/// How the server wants to be spoken to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Era {
    Modern,
    /// `initialize` settled on this revision.
    Legacy(String),
    /// The `initialize` request itself, before a revision is settled.
    Opening,
}

/// When an exchange ends: at its own limit, the script's deadline or a cancel.
#[derive(Clone, Copy)]
pub(crate) struct Limit<'a, 'c> {
    pub until: Instant,
    pub ctx: &'a CallContext<'c>,
}

impl Limit<'_, '_> {
    pub fn at_most(self, until: Instant) -> Self {
        Self { until: self.until.min(until), ..self }
    }

    pub fn check(&self) -> Result<(), Fail> {
        if self.ctx.is_cancelled() {
            Err(Fail::Cancelled)
        } else if Instant::now() >= self.until.min(self.ctx.deadline) {
            Err(Fail::Deadline)
        } else {
            Ok(())
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

/// An answer to a request.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Reply {
    Result(Value),
    Error(RpcError),
}

/// Why there is no answer that can be used.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Fail {
    Cancelled,
    Deadline,
    /// The deadline of a program that may have waited for a network it does not have.
    Offline,
    /// The program never ran.
    NotStarted(String),
    /// The program ended.
    Gone(String),
    /// The other side does not keep to the protocol.
    Protocol(String),
    /// The server answered with an error.
    Rpc(RpcError),
    Http {
        status: u16,
        rpc: Option<RpcError>,
    },
    Network(String),
    /// An error of the host itself (a violation), passed on as it is.
    Host(HostError),
}

impl Fail {
    pub fn protocol(message: impl Into<String>) -> Self {
        Self::Protocol(message.into())
    }

    /// The same failure of a program without a network, with what to do if that is the reason.
    pub fn without_network(self) -> Self {
        match self {
            Self::Deadline => Self::Offline,
            Self::Gone(why) if misses_network(&why) => Self::Gone(format!("{why}; {OFFLINE}")),
            other => other,
        }
    }

    /// The error a script gets. `kind` tells a server that is down from one that refused.
    pub fn into_host_error(self, server: &str) -> HostError {
        let mut fields = Map::new();
        let (kind, text) = match self {
            Self::Host(error) => return error,
            Self::Cancelled => ("cancelled", "the call was cancelled".to_owned()),
            Self::Deadline => ("timeout", "no answer within the time limit".to_owned()),
            Self::Offline => ("timeout", format!("no answer within the time limit; {OFFLINE}")),
            Self::NotStarted(why) | Self::Gone(why) => ("crashed", why),
            Self::Protocol(why) => ("protocol", why),
            Self::Network(why) => ("network", why),
            Self::Rpc(error) | Self::Http { rpc: Some(error), .. } => {
                fields.insert("code".into(), error.code.into());
                if let Some(data) = error.data {
                    fields.insert("data".into(), data);
                }
                ("rpc", format!("{} (code {})", error.message, error.code))
            }
            Self::Http { status, rpc: None } => {
                fields.insert("status".into(), status.into());
                let hint = match status {
                    300..=399 => "; redirects are not followed, configure the final URL",
                    401 | 403 => "; check the credential in `headers`",
                    404 | 405 => "; the URL is not a Streamable HTTP endpoint",
                    _ => "",
                };
                ("http", format!("HTTP status {status}{hint}"))
            }
        };
        fields.insert("server".into(), server.into());
        fields.insert("kind".into(), kind.into());
        HostError { name: "McpError".into(), message: format!("MCP server `{server}`: {text}"), fields }
    }
}

/// A request, or a notification without an `id`, as the era writes it.
pub(crate) fn message(
    era: &Era,
    id: Option<u64>,
    method: &str,
    params: Map<String, Value>,
) -> Result<Vec<u8>, Fail> {
    let mut params = params;
    if *era == Era::Modern {
        params.insert(
            "_meta".into(),
            json!({
                "io.modelcontextprotocol/protocolVersion": MODERN,
                "io.modelcontextprotocol/clientInfo": client_info(),
                "io.modelcontextprotocol/clientCapabilities": {},
            }),
        );
    }
    let mut out = json!({"jsonrpc": "2.0", "method": method});
    if let Some(id) = id {
        out["id"] = id.into();
    }
    if !params.is_empty() {
        out["params"] = Value::Object(params);
    }
    let bytes = out.to_string().into_bytes();
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(Fail::protocol(format!("the arguments are larger than {MAX_MESSAGE_BYTES} bytes")));
    }
    Ok(bytes)
}

fn client_info() -> Value {
    json!({"name": "ader", "version": env!("CARGO_PKG_VERSION")})
}

/// A message from the server.
#[derive(Debug, PartialEq)]
pub(crate) enum Incoming {
    /// `None`: an error about a message whose id the server could not read.
    Reply(Option<u64>, Reply),
    /// A request of the server, with its id as it was written.
    Request(Value, String),
    Notification,
}

/// The messages in `text`: one, or a batch (revision 2025-03-26). `None` when it is not JSON-RPC.
pub(crate) fn parse(text: &[u8]) -> Option<Vec<Incoming>> {
    match serde_json::from_slice(text).ok()? {
        Value::Array(items) => items.into_iter().map(incoming).collect(),
        one => Some(vec![incoming(one)?]),
    }
}

fn incoming(message: Value) -> Option<Incoming> {
    let Value::Object(mut message) = message else { return None };
    let id = message.remove("id");
    if let Some(method) = message.get("method") {
        let method = method.as_str()?.to_owned();
        return Some(match id {
            Some(id) if !id.is_null() => Incoming::Request(id, method),
            _ => Incoming::Notification,
        });
    }
    let reply = match (message.remove("result"), message.remove("error")) {
        (Some(result), None) => Reply::Result(result),
        (None, Some(error)) => Reply::Error(rpc_error(&error)?),
        _ => return None,
    };
    match (id, &reply) {
        (Some(Value::Number(n)), _) => Some(Incoming::Reply(Some(n.as_u64()?), reply)),
        (None | Some(Value::Null), Reply::Error(_)) => Some(Incoming::Reply(None, reply)),
        // An id that ader did not give.
        _ => None,
    }
}

fn rpc_error(error: &Value) -> Option<RpcError> {
    Some(RpcError {
        code: error.get("code")?.as_i64()?,
        message: error.get("message").and_then(Value::as_str).unwrap_or("no message").to_owned(),
        data: error.get("data").filter(|d| !d.is_null()).cloned(),
    })
}

/// What the answer to `server/discover` says about the era. `Ok(None)`: speak the older protocol.
/// The fallback does not depend on one error code: old servers answer a method they do not know, or
/// a request before `initialize`, in many ways.
pub(crate) fn discovered(reply: Reply) -> Result<Option<Greeting>, Fail> {
    let supports = |versions: Option<&Value>, wanted: &[&str]| {
        versions
            .and_then(Value::as_array)
            .is_some_and(|v| v.iter().filter_map(Value::as_str).any(|v| wanted.contains(&v)))
    };
    let unsupported = |versions: Option<&Value>| {
        let versions = versions.map_or("none".to_owned(), Value::to_string);
        Fail::protocol(format!("it speaks no protocol revision ader knows (it names {versions})"))
    };
    match reply {
        Reply::Result(result) => {
            let versions = result.get("supportedVersions");
            if supports(versions, &[MODERN]) {
                Ok(Some(Greeting::from(&result)))
            } else if supports(versions, &LEGACY) || versions.is_none() {
                Ok(None)
            } else {
                Err(unsupported(versions))
            }
        }
        Reply::Error(error) if error.code == UNSUPPORTED_VERSION => {
            let versions = error.data.as_ref().and_then(|d| d.get("supported"));
            if supports(versions, &LEGACY) {
                Ok(None)
            } else {
                Err(unsupported(versions))
            }
        }
        Reply::Error(error) if [HEADER_MISMATCH, MISSING_CAPABILITY].contains(&error.code) => {
            Err(Fail::Rpc(error))
        }
        Reply::Error(_) => Ok(None),
    }
}

/// What a server says about itself.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Greeting {
    pub instructions: String,
    /// It names what it offers, and tools are not among it.
    pub no_tools: bool,
}

impl From<&Value> for Greeting {
    fn from(result: &Value) -> Self {
        let instructions = result.get("instructions").and_then(Value::as_str).unwrap_or_default();
        let capabilities = result.get("capabilities").and_then(Value::as_object);
        let no_tools = capabilities.is_some_and(|c| c.get("tools").is_none_or(Value::is_null));
        Self { instructions: instructions.to_owned(), no_tools }
    }
}

pub(crate) fn initialize_params() -> Map<String, Value> {
    let params = json!({"protocolVersion": LEGACY[0], "capabilities": {}, "clientInfo": client_info()});
    params.as_object().cloned().unwrap_or_default()
}

/// The revision the server chose in its answer to `initialize`.
pub(crate) fn initialized(reply: Reply) -> Result<(Era, Greeting), Fail> {
    let result = match reply {
        Reply::Result(result) => result,
        Reply::Error(error) => return Err(Fail::Rpc(error)),
    };
    match result.get("protocolVersion").and_then(Value::as_str) {
        Some(version) if LEGACY.contains(&version) => {
            Ok((Era::Legacy(version.to_owned()), Greeting::from(&result)))
        }
        version => {
            Err(Fail::protocol(format!("it wants protocol revision {version:?}, which ader does not know")))
        }
    }
}

/// `resultType` of a result: absent before 2026-07-28, which means complete.
pub(crate) fn complete(result: Value) -> Result<Value, Fail> {
    match result.get("resultType").map(|t| t.as_str().unwrap_or_default()) {
        None | Some("complete") => Ok(result),
        Some("input_required") => Err(Fail::protocol(
            "it asks for more input (elicitation, sampling or roots), which ader does not offer to servers",
        )),
        Some(_) => Err(Fail::protocol("its result has an unknown resultType")),
    }
}

/// All pages of `tools/list`; `ask` makes one request. A server without tools need not know the method, so
/// that is an empty list too.
pub(crate) fn list_tools(
    greeting: &Greeting,
    mut ask: impl FnMut(Map<String, Value>) -> Result<Reply, Fail>,
) -> Result<Vec<Value>, Fail> {
    if greeting.no_tools {
        return Ok(Vec::new());
    }
    let mut tools = Vec::new();
    let mut cursors: Vec<String> = Vec::new();
    loop {
        let mut params = Map::new();
        if let Some(cursor) = cursors.last() {
            params.insert("cursor".into(), cursor.as_str().into());
        }
        let result = match ask(params) {
            Ok(Reply::Result(result)) => complete(result)?,
            Ok(Reply::Error(error)) | Err(Fail::Http { rpc: Some(error), .. })
                if error.code == UNKNOWN_METHOD && cursors.is_empty() =>
            {
                return Ok(tools)
            }
            Ok(Reply::Error(error)) => return Err(Fail::Rpc(error)),
            Err(e) => return Err(e),
        };
        let Some(page) = result.get("tools").and_then(Value::as_array) else {
            return Err(Fail::protocol("its answer to tools/list has no list of tools"));
        };
        tools.extend(page.iter().cloned());
        if tools.len() > MAX_TOOLS {
            return Err(Fail::protocol(format!("it lists more than {MAX_TOOLS} tools")));
        }
        // An empty cursor is a cursor like any other.
        match result.get("nextCursor") {
            None | Some(Value::Null) => return Ok(tools),
            Some(Value::String(next)) if !cursors.contains(next) && cursors.len() < MAX_TOOLS => {
                cursors.push(next.clone());
            }
            Some(_) => return Err(Fail::protocol("the pages of its tools/list do not end")),
        }
    }
}
