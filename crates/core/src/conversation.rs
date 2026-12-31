//! Prompts in one session share message history, the scripts' store and file versions.
//!
//! The history is append-only: a message that was part of an answered request is never changed,
//! removed or reordered. So the provider's cache of it stays valid, and so do its thinking blocks:
//! Claude models since 5.5 refuse one if anything before it has changed. Only the thinking of the
//! last answer may be dropped. A prompt that ends early (a cancel, an error, the budget) is closed so
//! that the next request is one a provider accepts.

use std::path::Path;
use std::sync::Arc;

use ader_engine::Store;
use ader_llm::Message;
use ader_tools::SeenFiles;
use serde_json::{json, Value};

use crate::agent::Exit;
use crate::cache::Left;

/// Tells the model that what it was doing was stopped on purpose, so that it does not go on with it.
const CANCELLED_NOTE: &str = "[The user cancelled this task before it was finished.]";

/// Tells the model that its picture of the project may be old. It comes with the next prompt, at the end, so
/// what the provider has cached of the conversation stays valid.
const AWAY_NOTE: &str =
    "[Since your last answer the user worked on this project with another model. Files may have \
    changed: read them again before you rely on what you remember.]";

/// The conversation of one session, for [`crate::Agent::run_in`]. A new one is empty.
#[derive(Debug, Default)]
pub struct Conversation {
    pub(crate) history: Vec<Message>,
    /// Index of the last message of the previous request, which keeps its cache breakpoint.
    pub(crate) previous_last: Option<usize>,
    /// What the last answered request left in the provider's cache.
    pub(crate) cached: Option<Left>,
    /// The next prompt says that another model was at work.
    away: bool,
    /// What scripts kept with `store()`.
    pub(crate) store: Store,
    /// The versions that scripts have read or written in this conversation.
    pub(crate) seen: Arc<SeenFiles>,
    /// `provider/model-id` of the model that answered last: with a role not always the same one.
    pub(crate) author: Option<String>,
    /// File name of the previous prompt's session log.
    last_session: Option<String>,
    /// Where the running prompt began.
    open: Option<Mark>,
}

#[derive(Debug, Clone, Copy)]
struct Mark {
    len: usize,
    previous_last: Option<usize>,
}

impl Conversation {
    pub fn new() -> Self {
        Self::default()
    }

    /// Messages the next request will repeat.
    pub fn messages(&self) -> usize {
        self.history.len()
    }

    /// Session log line of a prompt that goes on with an earlier conversation; `None` for the first.
    pub(crate) fn continues(&self) -> Option<Value> {
        (!self.history.is_empty()).then(
            || json!({"type": "continues", "messages": self.history.len(), "session": self.last_session}),
        )
    }

    /// Another model has worked in the project since the last prompt of this conversation. The next prompt tells
    /// the model so.
    pub fn was_away(&mut self) {
        self.away = !self.history.is_empty();
    }

    /// Returns the text the model gets.
    pub(crate) fn begin(&mut self, prompt: &str) -> String {
        self.open = Some(Mark { len: self.history.len(), previous_last: self.previous_last });
        let text = if self.away { format!("{AWAY_NOTE}\n\n{prompt}") } else { prompt.to_owned() };
        self.history.push(Message::User { text: text.clone(), cache: false });
        text
    }

    /// Closes the running prompt, whatever ended it:
    /// - every tool call gets a result, because a call without one makes the next request invalid;
    /// - an answer that was cut off, refused or failed is kept as its text only, and one without text
    ///   (reasoning alone, blank text) not at all: providers refuse to be sent those;
    /// - a prompt that failed and left nothing but itself is taken out again. It was never answered,
    ///   and what made the provider refuse it would make it refuse every later request too;
    /// - after a cancel the model is told so.
    pub(crate) fn settle(&mut self, exit: Exit, session: Option<&Path>) {
        self.last_session = session.and_then(Path::file_name).map(|name| name.to_string_lossy().into_owned());
        let Some(mark) = self.open.take() else { return };
        self.answer_open_calls(mark.len, exit);
        self.close_last_answer(exit);
        match exit {
            Exit::Cancelled | Exit::HungUp => {
                self.history.push(Message::User { text: CANCELLED_NOTE.to_owned(), cache: false });
                self.away = false;
            }
            Exit::Error | Exit::BudgetExceeded if self.history.len() == mark.len + 1 => {
                self.history.truncate(mark.len);
                self.previous_last = mark.previous_last;
                // An answered request that had the prompt promises nothing about one without it.
                self.cached.take_if(|left| left.messages > mark.len);
            }
            _ => self.away = false,
        }
    }

    fn answer_open_calls(&mut self, from: usize, exit: Exit) {
        let last_answer = self.history.iter().rposition(|m| matches!(m, Message::Assistant { .. }));
        let Some(at) = last_answer.filter(|at| *at >= from) else { return };
        let Message::Assistant { blocks } = &self.history[at] else { return };
        let answered = |id: &str| {
            self.history[at..]
                .iter()
                .any(|m| matches!(m, Message::ToolResult { tool_use_id, .. } if tool_use_id == id))
        };
        let open: Vec<String> = blocks
            .iter()
            .filter(|b| kind(b) == "tool_use")
            .filter_map(|b| b.get("id").and_then(Value::as_str))
            .filter(|id| !answered(id))
            .map(str::to_owned)
            .collect();
        let why = match exit {
            Exit::Cancelled | Exit::HungUp => "the user cancelled the task",
            Exit::BudgetExceeded => "a budget of the task was used up",
            Exit::Ok | Exit::Error => "the task ended with an error",
        };
        self.history.extend(open.into_iter().map(|tool_use_id| Message::ToolResult {
            tool_use_id,
            content: format!("Not run: {why}."),
            is_error: true,
            cache: false,
        }));
    }

    /// The last message, if it is an answer no request has carried yet.
    fn close_last_answer(&mut self, exit: Exit) {
        let last = self.history.len().saturating_sub(1);
        if self.previous_last.is_some_and(|sent| sent >= last) {
            return;
        }
        let Some(Message::Assistant { blocks }) = self.history.last_mut() else { return };
        // `compaction` stands for the conversation before it, so it stays with any answer.
        blocks.retain(|b| match kind(b) {
            "text" => b.get("text").and_then(Value::as_str).is_some_and(|t| !t.trim().is_empty()),
            "compaction" => true,
            _ => exit == Exit::Ok,
        });
        while blocks.last().is_some_and(|b| !matches!(kind(b), "text" | "compaction")) {
            blocks.pop();
        }
        if blocks.is_empty() {
            self.history.pop();
        }
    }
}

fn kind(block: &Value) -> &str {
    block.get("type").and_then(Value::as_str).unwrap_or_default()
}
