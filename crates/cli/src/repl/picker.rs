//! A local picker that uses the same line editing, signal handling and redaction as the prompt.
use std::path::Path;

use ader_config::{role_names, ModelChoice};
use ader_llm::configured_providers;

use super::{say, text, Entered, Input, Line};

// Examples only. No account lookup or request to a configured endpoint.
const EXAMPLES: &[&str] = &[
    "anthropic/claude-haiku-5-5",
    "anthropic/claude-sonnet-5-6",
    "anthropic/claude-opus-5-6",
    "anthropic/claude-fable-5-2",
    "openai/gpt-5",
    "openai/gpt-4.1",
    "openrouter/deepseek/deepseek-v3.2",
];
const PAGE: usize = 12;

pub(super) fn choice(id: &str) -> Entered {
    if id.contains(char::is_whitespace) || ModelChoice::parse(id).is_none() {
        Entered::Refused("expected a model as provider/id or a role name".into())
    } else {
        Entered::Model(id.to_owned())
    }
}

impl Input<'_> {
    /// `kept`: the choices that have a conversation to go back to.
    pub(super) fn pick(&mut self, root: &Path, active: &str, kept: &[&str], startup: bool) -> Entered {
        let providers = configured_providers();
        let roles = role_names(root).unwrap_or_else(|e| {
            say(format_args!("Cannot list roles · {e}"));
            Vec::new()
        });
        let mut items = vec![active];
        let choices = EXAMPLES.iter().copied().chain(roles.iter().map(String::as_str));
        for id in kept.iter().copied().chain(choices) {
            if !items.contains(&id) {
                items.push(id);
            }
        }
        let status = |id: &str| match id.split_once('/') {
            _ if kept.contains(&id) => "conversation kept",
            None => "project role",
            Some((p, _)) if providers.contains(&p) => "configured",
            Some(_) => "needs setup",
        };
        items[1..].sort_by_key(|id| status(id) == "needs setup");
        let mut filter = String::new();
        loop {
            let matches: Vec<_> =
                items.iter().copied().filter(|id| id.to_lowercase().contains(&filter)).collect();
            let label = if startup { "default" } else { "current" };
            say(format_args!("╭─ Choose a model  ·  {label}  {active}"));
            for (i, id) in matches.iter().take(PAGE).enumerate() {
                let mark = if *id == active { "●" } else { " " };
                say(format_args!("│ {mark} {:>2}  {id:<38}  {}", i + 1, status(id)));
            }
            if matches.is_empty() {
                say("│   No matches. Type ? to clear the filter.");
            } else if matches.len() > PAGE {
                say(format_args!("│   + {} more · narrow with ?text", matches.len() - PAGE));
            }
            if providers.contains(&"openai-compat") {
                say("│   Custom endpoint configured · enter openai-compat/<model>");
            }
            if !startup {
                say("│   Each model has a conversation of its own; switching back goes on with it.");
            }
            say("╰─ Number or provider/id or role  ·  ?text filters  ·  Enter cancels");
            let line = match self.line("model › ") {
                Line::End => return Entered::End,
                Line::Discarded => return Entered::Nothing,
                Line::Text(bytes) => match text(bytes) {
                    Ok(line) => line,
                    Err(error) => return Entered::Refused(error),
                },
            };
            let value = line.trim();
            if value.is_empty() {
                if !startup {
                    say(format_args!("Still using {active}"));
                }
                return Entered::Nothing;
            }
            if let Some(query) = value.strip_prefix('?') {
                filter = query.trim().to_lowercase();
                continue;
            }
            if value.bytes().all(|b| b.is_ascii_digit()) {
                if let Some(id) = value
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    .filter(|&i| i < PAGE)
                    .and_then(|i| matches.get(i))
                {
                    return choice(id);
                }
                say("Choose a visible number or press Enter to cancel.");
                continue;
            }
            return choice(value);
        }
    }
}
