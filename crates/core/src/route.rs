//! Which model answers: a task's place in the chain of its role (docs/router.md).
//!
//! The place only moves forward. A model that has answered keeps the task, its cache and its history until it fails;
//! the next task starts at the front again, also when it goes on with a conversation another model answered in.

use std::fmt;

use ader_hooks::TokenBudget;
use ader_llm::{check_replay, Billing, Chain, LlmError, Message, NotReplayable, Provider};
use serde_json::{json, Value};

/// The reason of a model that cannot continue the conversation.
const NOT_REPLAYABLE: &str = "not_replayable";

/// Another model took over a turn.
#[derive(Debug, Clone, PartialEq)]
pub struct Fallback {
    /// The turn the new model answers, from 1.
    pub turn: u32,
    /// `provider/model-id`, like every model here.
    pub from: String,
    pub to: String,
    /// Why `from` gave no answer: [`LlmError::code`], or `not_replayable` when it was not asked because it cannot
    /// continue the conversation.
    pub reason: &'static str,
    pub error: String,
    /// Models between the two that could not take over.
    pub skipped: Vec<Skipped>,
}

/// A model of the chain that was passed over without a request.
#[derive(Debug, Clone, PartialEq)]
pub struct Skipped {
    pub model: String,
    /// `not_configured` or `not_replayable`.
    pub reason: &'static str,
    pub error: String,
}

/// How many turns of a task a model answered.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelTurns {
    pub model: String,
    pub turns: u32,
}

impl ModelTurns {
    pub(crate) fn masked(&self, mask: &dyn Fn(String) -> String) -> Self {
        Self { model: mask(self.model.clone()), turns: self.turns }
    }
}

impl Fallback {
    /// The fields as the session log and the event stream write them.
    pub fn fields(&self) -> Value {
        let skipped: Vec<Value> = self
            .skipped
            .iter()
            .map(|s| json!({"model": s.model, "reason": s.reason, "error": s.error}))
            .collect();
        json!({
            "turn": self.turn,
            "from": self.from,
            "to": self.to,
            "reason": self.reason,
            "error": self.error,
            "skipped": skipped,
        })
    }

    /// With `mask` applied to every text.
    pub(crate) fn masked(self, mask: &dyn Fn(String) -> String) -> Self {
        let skipped = self.skipped.into_iter().map(|s| Skipped {
            model: mask(s.model),
            reason: s.reason,
            error: mask(s.error),
        });
        Self {
            skipped: skipped.collect(),
            from: mask(self.from),
            to: mask(self.to),
            error: mask(self.error),
            ..self
        }
    }
}

/// Why a failed call ends the task although its role may name more models.
#[derive(Debug, PartialEq)]
pub(crate) enum NoFallback {
    /// The failure is not one another model can help with, or there is no role.
    NotEligible,
    /// Content of an answer arrived before the failure: it is not another model's turn any more, and its bill was not
    /// final.
    AnswerBegan { role: String },
    /// The failed call billed an amount nobody knows, so what the next model may spend is unknown too.
    UnknownBill { role: String },
    /// The failed calls left nothing of the token budget.
    BudgetUsed { role: String },
    /// No model behind the failed one can take over.
    ChainEnd { role: String, skipped: Vec<Skipped> },
}

impl NoFallback {
    /// What the task's error says beyond the failure itself.
    pub(crate) fn note(&self) -> Option<String> {
        (*self != Self::NotEligible).then(|| self.to_string())
    }
}

impl fmt::Display for NoFallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotEligible => f.write_str("another model would not help"),
            Self::AnswerBegan { role } => {
                write!(f, "the next model of role `{role}` was not asked: part of an answer had arrived")
            }
            Self::UnknownBill { role } => write!(
                f,
                "the next model of role `{role}` was not asked: the provider reported no token counts for the failed \
                 call, so the token budget could not be enforced"
            ),
            Self::BudgetUsed { role } => {
                write!(f, "the next model of role `{role}` was not asked: the token budget is used up")
            }
            Self::ChainEnd { role, skipped } => {
                write!(f, "no model of role `{role}` is left to take over")?;
                for (i, s) in skipped.iter().enumerate() {
                    write!(f, "{}{}: {}", if i == 0 { ": " } else { "; " }, s.model, s.error)?;
                }
                Ok(())
            }
        }
    }
}

/// The models of one task and which of them answers now.
pub(crate) struct Route<'a> {
    role: Option<&'a str>,
    /// Never empty: name and client.
    first: (&'a str, Result<&'a dyn Provider, &'a LlmError>),
    rest: Vec<(&'a str, Result<&'a dyn Provider, &'a LlmError>)>,
    /// 0 is `first`.
    at: usize,
    /// The model that answered last, in this task or before it in the conversation.
    author: Option<String>,
    answered: Vec<ModelTurns>,
    fallbacks: Vec<Fallback>,
}

impl<'a> Route<'a> {
    /// A task with one model and no role.
    pub(crate) fn single(name: &'a str, client: &'a dyn Provider) -> Self {
        Self {
            role: None,
            first: (name, Ok(client)),
            rest: Vec::new(),
            at: 0,
            author: None,
            answered: Vec::new(),
            fallbacks: Vec::new(),
        }
    }

    /// `name` stands in for the first model of a chain without one, which [`Chain::new`] does not make. `author`: the
    /// model that answered last in the conversation this task goes on with.
    pub(crate) fn of_chain(chain: &'a Chain, name: &'a str, author: Option<String>) -> Self {
        let mut models =
            chain.models().iter().map(|m| (m.name.as_str(), m.client.as_ref().map(|client| &**client)));
        let first = models.next().unwrap_or((name, Err(&LlmError::MissingCredentials)));
        Self {
            role: Some(chain.role()),
            first,
            rest: models.collect(),
            at: 0,
            author,
            answered: Vec::new(),
            fallbacks: Vec::new(),
        }
    }

    fn current(&self) -> &(&'a str, Result<&'a dyn Provider, &'a LlmError>) {
        self.at.checked_sub(1).and_then(|i| self.rest.get(i)).unwrap_or(&self.first)
    }

    /// The client of the current model, or why it cannot be called.
    pub(crate) fn client(&self) -> Result<&'a dyn Provider, &'a LlmError> {
        self.current().1
    }

    /// The most tokens the current model writes in one answer, if that is less than `wanted`.
    pub(crate) fn lower_limit(&self, wanted: u32) -> Option<u32> {
        let limit = self.client().ok()?.answer_limit(self.model_id(), wanted);
        (limit < wanted).then_some(limit)
    }

    /// `provider/model-id` of the current model.
    pub(crate) fn name(&self) -> &'a str {
        self.current().0
    }

    pub(crate) fn provider(&self) -> &'a str {
        provider_of(self.name())
    }

    /// The bare model id, as requests carry it.
    pub(crate) fn model_id(&self) -> &'a str {
        self.name().split_once('/').map_or(self.name(), |(_, model)| model)
    }

    pub(crate) fn role(&self) -> Option<&'a str> {
        self.role
    }

    /// Every model in the order it is tried.
    pub(crate) fn names(&self) -> Vec<&'a str> {
        std::iter::once(&self.first).chain(&self.rest).map(|m| m.0).collect()
    }

    pub(crate) fn author(&self) -> Option<&str> {
        self.author.as_deref()
    }

    pub(crate) fn answered(&self) -> &[ModelTurns] {
        &self.answered
    }

    pub(crate) fn fallbacks(&self) -> &[Fallback] {
        &self.fallbacks
    }

    /// The current model answered a turn.
    pub(crate) fn note_turn(&mut self) {
        let name = self.name();
        self.author = Some(name.to_owned());
        match self.answered.last_mut().filter(|last| last.model == name) {
            Some(last) => last.turns += 1,
            None => self.answered.push(ModelTurns { model: name.to_owned(), turns: 1 }),
        }
    }

    /// One call's cost: the current provider's price table and the cost the provider reported, the larger when
    /// there are both (a field of a response never lowers the bill below the table price); `None` when
    /// there is neither. A count the provider did not report (a cache read, say) is not
    /// a free zero: a table price needs every count the table is computed from.
    pub(crate) fn call_cost(&self, b: &Billing) -> Option<f64> {
        let priced = self
            .client()
            .ok()
            .filter(|client| b.known.covers(client.price_inputs()))
            .and_then(|client| client.price_billing(self.model_id(), b));
        match (priced, b.reported_cost_usd) {
            (Some(table), Some(reported)) => Some(table.max(reported)),
            (table, reported) => table.or(reported),
        }
    }

    /// Whether the model `name` can continue `history`. Whoever answered last, not whoever failed last, decides what it
    /// holds, and can always take it back.
    fn can_continue(&self, name: &str, history: &[Message]) -> Result<(), NotReplayable> {
        match &self.author {
            Some(author) if author != name => check_replay(provider_of(author), provider_of(name), history),
            _ => Ok(()),
        }
    }

    /// The first model behind the current one that can be called and can continue `history`, and those before it.
    fn next(&self, history: &[Message]) -> (Option<(usize, &'a str)>, Vec<Skipped>) {
        let mut skipped = Vec::new();
        for (i, (name, client)) in self.rest.iter().enumerate().skip(self.at) {
            let (reason, error) = match client {
                Err(e) => (e.code(), e.to_string()),
                Ok(_) => match self.can_continue(name, history) {
                    Err(e) => (NOT_REPLAYABLE, e.to_string()),
                    Ok(()) => return (Some((i + 1, *name)), skipped),
                },
            };
            skipped.push(Skipped { model: (*name).to_owned(), reason, error });
        }
        (None, skipped)
    }

    /// Passes over the current model without a request when it cannot continue `history`: the first model of the chain
    /// need not be the one that answered in the conversation before. The error says why no other can either.
    pub(crate) fn pass_over(&mut self, turn: u32, history: &[Message]) -> Result<Option<Fallback>, String> {
        // One that cannot be called has its own reason, see `client`.
        let Some(role) = self.role.filter(|_| self.client().is_ok()) else { return Ok(None) };
        let Err(why) = self.can_continue(self.name(), history) else { return Ok(None) };
        let (next, skipped) = self.next(history);
        let Some((at, to)) = next else {
            let end = NoFallback::ChainEnd { role: role.to_owned(), skipped };
            return Err(format!("{why} ({}: {end})", self.name()));
        };
        let (from, to, error) = (self.name().to_owned(), to.to_owned(), why.to_string());
        Ok(Some(self.hand_over(at, Fallback { turn, from, to, reason: NOT_REPLAYABLE, error, skipped })))
    }

    fn hand_over(&mut self, at: usize, fallback: Fallback) -> Fallback {
        self.at = at;
        self.fallbacks.push(fallback.clone());
        fallback
    }

    /// Moves to the next model that can answer `turn` after `error`, or says why the task ends. `answer_began`: content
    /// of an answer arrived in the failed call. `history` is what the failed call sent, masked, and `budget` holds what
    /// it billed.
    pub(crate) fn fall_back(
        &mut self,
        turn: u32,
        error: &LlmError,
        answer_began: bool,
        history: &[Message],
        budget: &TokenBudget,
    ) -> Result<Fallback, NoFallback> {
        let Some(role) = self.role.filter(|_| error.lets_next_model_answer()) else {
            return Err(NoFallback::NotEligible);
        };
        let role = role.to_owned();
        let (next, skipped) = self.next(history);
        let Some((at, to)) = next else { return Err(NoFallback::ChainEnd { role, skipped }) };
        if answer_began {
            return Err(NoFallback::AnswerBegan { role });
        }
        if error.billings().iter().any(|b| b.budget_tokens().is_none()) {
            return Err(NoFallback::UnknownBill { role });
        }
        if budget.used() >= budget.limit() {
            return Err(NoFallback::BudgetUsed { role });
        }
        let fallback = Fallback {
            turn,
            from: self.name().to_owned(),
            to: to.to_owned(),
            reason: error.code(),
            error: error.to_string(),
            skipped,
        };
        Ok(self.hand_over(at, fallback))
    }
}

fn provider_of(name: &str) -> &str {
    name.split_once('/').map_or("", |(provider, _)| provider)
}
