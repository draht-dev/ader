//! Namespaces whose tools are listed only when a script first asks for them.
//!
//! The prompt prefix just names them, so what a server answers never changes it, and no server is
//! started for a task that does not use it. A script asks by name (`api("docs")`), with a search, or
//! by calling a tool (`tools.docs.search(...)`); the engine is told `docs.*` until the tools are known.
//! A namespace that cannot be listed fails the call that asked for it and nothing else.

use std::cell::RefCell;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use ader_engine::{CallContext, HostError};
use ader_hooks::{Prepared, Until};
use serde_json::{json, Value};

use crate::catalog::{NamespaceInfo, Source, ToolEntry};
use crate::discovery::{check_args, literal, loose};
use crate::{lock_refusal, not_started, refusal, ToolHost};

/// Longest reason a search answer gives for a namespace it had to leave out.
const REASON_CHARS: usize = 300;

/// What a provider lists for one namespace.
#[derive(Debug, Clone, Default)]
pub struct Listing {
    /// Its `path` and `aliases` are replaced by the namespace's.
    pub info: NamespaceInfo,
    pub tools: Vec<ToolEntry>,
}

pub(crate) struct Late {
    source: Source,
    /// As the catalog named it at first, with the aliases a listing has to keep.
    info: NamespaceInfo,
    /// The namespace as scripts write it.
    id: String,
    state: Mutex<State>,
}

#[derive(Clone)]
enum State {
    Unlisted,
    Listed,
    /// The last attempt failed. A script that asks by name gets another one.
    Failed(String),
}

impl Late {
    fn state(&self) -> State {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn is_listed(&self) -> bool {
        matches!(self.state(), State::Listed)
    }

    /// Whether `name`, in any spelling `api()` takes, is this namespace or something in it.
    fn is_named_by(&self, name: &str) -> bool {
        let wanted = loose(name);
        let wanted = wanted.strip_prefix("mcp.").unwrap_or(&wanted);
        let path = self.info.path.join(".");
        let mut own = [&self.id, &path].into_iter().chain(&self.info.aliases);
        own.any(|own| is_in(wanted, &loose(own)))
    }
}

/// Whether `name` is `namespace` or something in it.
fn is_in(name: &str, namespace: &str) -> bool {
    name.strip_prefix(namespace).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// What one argument of `api()` needs listed.
enum Ask<'a> {
    Nothing,
    These(Vec<&'a Late>),
    All,
}

impl ToolHost {
    /// Lists the tools of these namespaces through `source`'s provider ([`crate::ToolProvider::list`])
    /// once a script asks for them. The catalog must name them already.
    #[must_use]
    pub fn with_late_namespaces(mut self, source: &Source, paths: &[Vec<String>]) -> Self {
        let catalog = self.catalog();
        for namespace in catalog.namespaces().iter().filter(|n| paths.contains(&n.info.path)) {
            self.late.push(Late {
                source: source.clone(),
                info: namespace.info.clone(),
                id: namespace.id.clone(),
                state: Mutex::new(State::Unlisted),
            });
        }
        self
    }

    /// The tools that are known, and `<namespace>.*` for a namespace whose tools are not.
    pub(crate) fn callable(&self) -> Vec<String> {
        let mut names = self.catalog().ids();
        names.extend(self.late.iter().filter(|l| !l.is_listed()).map(|l| format!("{}.*", l.id)));
        names.sort();
        names
    }

    /// Lists the namespace `function` is in, if that has not been done.
    pub(crate) fn list_for_call(&self, function: &str, ctx: &CallContext<'_>) -> Result<(), HostError> {
        let in_it = |l: &&Late| function.strip_prefix(&l.id).is_some_and(|rest| rest.starts_with('.'));
        self.late.iter().find(in_it).map_or(Ok(()), |late| self.list(late, ctx))
    }

    /// What an argument asks for. A name that is exactly a tool's or a namespace's is that one, as in the
    /// answer; only another is read loosely. All of them can be meant by a search and by a name that nothing
    /// known has.
    fn ask(&self, arg: &Value) -> Ask<'_> {
        let catalog = self.catalog();
        let text = |key: &str| arg.get(key).and_then(Value::as_str).filter(|t| !t.trim().is_empty());
        let (name, is_tool_too) = match arg {
            Value::String(name) => (name.as_str(), true),
            _ => match text("namespace") {
                Some(namespace) => (namespace, false),
                None if text("query").is_some() => return Ask::All,
                None => return Ask::Nothing,
            },
        };
        let exact = literal(name);
        if is_tool_too && catalog.get(exact).is_some() {
            return Ask::Nothing;
        }
        if let Some(late) = self.late.iter().find(|l| is_in(exact, &l.id)) {
            return Ask::These(vec![late]);
        }
        if catalog.namespaces().iter().any(|n| n.id == exact) {
            return Ask::Nothing;
        }
        // Below a namespace that exists, only that one is meant.
        if !catalog.namespaces().iter().any(|n| is_in(exact, &n.id)) {
            let named: Vec<&Late> = self.late.iter().filter(|l| l.is_named_by(name)).collect();
            if !named.is_empty() {
                return Ask::These(named);
            }
        }
        let known = !catalog.find_namespaces(name).is_empty() || !catalog.find_tools(name).is_empty();
        if known || !is_tool_too {
            Ask::Nothing
        } else {
            Ask::All
        }
    }

    /// Lists what the arguments of an `api()` call ask for, once they are known to be valid. Returns a line
    /// for each namespace the answer is missing. If only one is asked for by name and cannot be listed, that is
    /// an error. A search does not ask one again that failed before.
    pub(crate) fn list_for_api(
        &self,
        args: &[Value],
        ctx: &CallContext<'_>,
    ) -> Result<Vec<String>, HostError> {
        if self.late.is_empty() {
            return Ok(Vec::new());
        }
        check_args(args)?;
        let mut missing = Vec::new();
        for arg in args {
            let (asked, by_name) = match self.ask(arg) {
                Ask::Nothing => continue,
                Ask::These(one) if one.len() == 1 => {
                    self.list(one[0], ctx)?;
                    continue;
                }
                Ask::These(several) => (several, true),
                Ask::All => (self.late.iter().collect(), false),
            };
            for late in asked {
                let reason = match late.state() {
                    State::Listed => continue,
                    State::Failed(reason) if !by_name => reason,
                    _ => match self.list(late, ctx) {
                        Ok(()) => continue,
                        Err(e) if lock_refusal(ctx).is_some() => return Err(e),
                        Err(e) => e.message,
                    },
                };
                let reason: String = reason
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(REASON_CHARS)
                    .collect();
                let line = format!("// {} is missing here, its tools could not be listed: {reason}", late.id);
                if !missing.contains(&line) {
                    missing.push(line);
                }
            }
        }
        Ok(missing)
    }

    /// One attempt, audited as a call of `<namespace>.*`. Calls that need the same namespace wait
    /// for each other here; whoever holds this is bounded by the deadline of the script they share.
    fn list(&self, late: &Late, ctx: &CallContext<'_>) -> Result<(), HostError> {
        let mut state = late.state.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(*state, State::Listed) {
            return Ok(());
        }
        let function = format!("{}.*", late.id);
        let Some(provider) = self.providers.get(&late.source) else {
            return Err(HostError::new(format!("no provider is registered for `{function}`")));
        };
        let stop = || ctx.is_cancelled() || Instant::now() >= ctx.deadline;
        let held = RefCell::new(None);
        let result = self.pipeline.run_prepared_until(
            &function,
            || Ok(Prepared { log_args: Value::Null, truncate: &[], refuse_over_limit: None }),
            || {
                let access = self.guard(&late.source, &function, || provider.list_access(&late.info.path))?;
                *held.borrow_mut() = Some(self.hold(access, ctx).map_err(|why| refusal(&function, why))?);
                Ok(())
            },
            |()| Ok(()),
            |()| {
                if let Some(why) = lock_refusal(ctx) {
                    return Err(not_started(&function, why));
                }
                let mut listing =
                    self.guard(&late.source, &function, || provider.list(&late.info.path, ctx))??;
                listing.info.path.clone_from(&late.info.path);
                listing.info.aliases.clone_from(&late.info.aliases);
                let tools = listing.tools.len();
                // Built while it is locked, so that two listings cannot undo each other.
                let mut catalog = self.catalog.write().unwrap_or_else(PoisonError::into_inner);
                let extended = catalog
                    .extended(listing.info, listing.tools)
                    .map_err(|e| HostError::new(format!("the tools of `{}` cannot be used: {e}", late.id)))?;
                *catalog = Arc::new(extended);
                Ok(json!({ "tools": tools }))
            },
            Until { stop: &stop, seq: None },
        );
        *state = match &result {
            Ok(_) => State::Listed,
            Err(e) => State::Failed(e.message.clone()),
        };
        result.map(drop)
    }
}
