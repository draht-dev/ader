//! The agent for the model or role that was chosen, and how the models of a run are shown.

use std::io::ErrorKind;
use std::path::Path;
use std::process::ExitCode;

use ader_config::{load_role, Config, ModelChoice, ROUTER_FILE};
use ader_core::{Agent, Fallback, ModelTurns, Report};
use ader_engine::QuickJs;
use ader_llm::{configured_providers, provider_from_env, Chain, LlmError};
use serde_json::{json, Value};

use crate::args::Mode;
use crate::sanitize::one_line;
use crate::{die, fail};

/// Longest provider error on a stderr line.
const MAX_ERROR_CHARS: usize = 300;

/// The agent for `model.use`: one model, or the chain of a role of `.draht/router.json`. For a role `model.use`
/// becomes the first model of the chain. An error has been reported when it is returned.
pub fn agent(mode: Mode, config: &mut Config, root: &Path) -> Result<Agent, ExitCode> {
    let engine = Box::new(QuickJs);
    let Some(ModelChoice::Role(role)) = ModelChoice::parse(&config.model.use_) else {
        let client = provider_from_env(&config.model.use_)
            .map_err(|e| fail(mode, setup_error(&config.model.use_, &e)))?;
        return Ok(Agent::new(client, engine));
    };
    if root.join(ROUTER_FILE).symlink_metadata().is_err_and(|e| e.kind() == ErrorKind::NotFound) {
        return Err(fail(
            mode,
            format!(
                "the model `{role}` has no provider: a model is written provider/id, for example \
                 anthropic/claude-haiku-5-5 (a name without `/` is a role of {ROUTER_FILE}, and there is no such file)"
            ),
        ));
    }
    let chain = load_role(root, role).map_err(|e| die(mode, 1, &e, &e))?;
    let clients = Chain::from_env(&chain.role, &chain.models).map_err(|e| fail(mode, e))?;
    if let Some(first) = chain.models.into_iter().next() {
        config.model.use_ = first;
    }
    Ok(Agent::with_chain(clients.with_warnings(chain.warnings), engine))
}

/// Why `model` cannot be used, and what to do when its provider has no key here.
fn setup_error(model: &str, e: &LlmError) -> String {
    if e.code() != "not_configured" {
        return e.to_string();
    }
    let default = if model == Config::default().model.use_ { ", the default model" } else { "" };
    let mut text = format!("{model}{default}: {e}. Or choose another model with --model provider/id");
    let ready: Vec<String> = configured_providers().iter().map(|p| format!("{p}/<id>")).collect();
    if !ready.is_empty() {
        text.push_str(&format!("; this environment is set up for {}", ready.join(", ")));
    }
    text
}

pub fn models_json(models: &[ModelTurns]) -> Value {
    models.iter().map(|m| json!({"model": m.model, "turns": m.turns})).collect()
}

pub fn fallback_line(fallback: &Fallback) -> String {
    let mut line = format!(
        "ader: {} gave no answer for turn {} ({})",
        fallback.from,
        fallback.turn,
        one_line(&fallback.error, MAX_ERROR_CHARS)
    );
    for s in &fallback.skipped {
        line.push_str(&format!(", {} was passed over ({})", s.model, one_line(&s.error, MAX_ERROR_CHARS)));
    }
    line + &format!("; {} takes over", fallback.to)
}

/// The part of the summary line that says which model answered how many turns and which gave no answer, and why.
pub fn summary(report: &Report) -> String {
    let answered = report.models.iter().map(|m| format!("{} ({})", m.model, m.turns));
    let failed = report.fallbacks.iter().flat_map(|f| {
        let skipped = f.skipped.iter().map(|s| format!("{} ({})", s.model, s.reason));
        std::iter::once(format!("{} ({})", f.from, f.reason)).chain(skipped)
    });
    let lists: [(&str, Vec<String>); 3] = [
        ("role", report.role.iter().cloned().collect()),
        ("turns answered by", answered.collect()),
        ("no answer from", failed.collect()),
    ];
    lists.iter().filter(|(_, l)| !l.is_empty()).map(|(what, l)| format!(", {what} {}", l.join(" "))).collect()
}
