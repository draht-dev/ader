//! What the prompt cache was worth, from the cost log of a project (docs/cache.md).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use ader_hooks::parse_rfc3339;
use ader_llm::{cost_usd, openai_cost_usd, CacheTtl, Usage};
use rustix::fs::OFlags;
use serde_json::{json, Value};

use crate::cache::{EXPIRED, PREFIX_CHANGED, UNEXPLAINED};
use crate::cost_log::FILE_NAME;

const FIRST_REQUEST: &str = "first_request";

/// The requests of one model, provider, role or task.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CacheTotals {
    pub requests: u64,
    /// Requests whose provider did not say how much it read from the cache, or, where it tells that apart from other
    /// input, how much it wrote. They are in no other count.
    pub unreported: u64,
    pub read: u64,
    pub write: u64,
    /// Input that was neither read from the cache nor written to it.
    pub uncached: u64,
    /// Read, and all input, of the requests after the first turn of a task.
    later: (u64, u64),
    /// What the priced requests cost, and what they would have cost without a cache.
    pub cost_usd: f64,
    pub uncached_cost_usd: f64,
    /// Requests without a known price.
    pub unpriced: u64,
}

fn share(part: u64, all: u64) -> Option<f64> {
    (all > 0).then(|| part as f64 / all as f64)
}

impl CacheTotals {
    fn add(&mut self, call: &Call) {
        self.requests += 1;
        let Some(read) = call.read else {
            self.unreported += 1;
            return;
        };
        let input = read.saturating_add(call.write).saturating_add(call.uncached);
        self.read += read;
        self.write += call.write;
        self.uncached += call.uncached;
        if call.turn > 1 {
            self.later.0 += read;
            self.later.1 += input;
        }
        match (call.cost_usd, call.price_without_cache(input)) {
            (Some(cost), Some(without)) => {
                self.cost_usd += cost;
                self.uncached_cost_usd += without;
            }
            _ => self.unpriced += 1,
        }
    }

    /// The share of all input that was read from the cache; `None` without input.
    pub fn hit_rate(&self) -> Option<f64> {
        share(self.read, self.read.saturating_add(self.write).saturating_add(self.uncached))
    }

    /// The same without the first turns, which have only the prefix to read.
    pub fn later_hit_rate(&self) -> Option<f64> {
        share(self.later.0, self.later.1)
    }

    /// Dollars the cache saved; below zero if its writes cost more than its reads saved. `None` if no request has a
    /// price.
    pub fn saved_usd(&self) -> Option<f64> {
        (self.requests > self.unreported + self.unpriced).then_some(self.uncached_cost_usd - self.cost_usd)
    }

    fn json(&self) -> Value {
        json!({
            "requests": self.requests,
            "unreported": self.unreported,
            "read": self.read,
            "write": self.write,
            "uncached": self.uncached,
            "hit_rate": self.hit_rate(),
            "later_hit_rate": self.later_hit_rate(),
            "saved_usd": self.saved_usd(),
            "unpriced": self.unpriced,
        })
    }
}

/// Requests that did not find in the cache what they could have.
#[derive(Debug, Clone, PartialEq)]
pub struct Misses {
    pub reason: String,
    /// The first request of a task, compared with the tasks before it; else within a conversation.
    pub between_tasks: bool,
    pub requests: u64,
    /// Tokens the provider processed again.
    pub tokens: u64,
}

#[derive(Debug, Default)]
pub struct CacheReport {
    pub total: CacheTotals,
    pub providers: BTreeMap<String, CacheTotals>,
    /// By `provider/model-id`.
    pub models: BTreeMap<String, CacheTotals>,
    pub roles: BTreeMap<String, CacheTotals>,
    /// By run id, the oldest first.
    pub tasks: Vec<(String, CacheTotals)>,
    /// The most tokens first.
    pub misses: Vec<Misses>,
    /// Lines that are no record of a request that this version can read.
    pub skipped: u64,
}

impl CacheReport {
    /// Reads `.ader/costs.jsonl`; `None` without one.
    pub fn load(project_root: &Path) -> io::Result<Option<Self>> {
        let path = project_root.join(".ader").join(FILE_NAME);
        // A project can come with links and devices of its own: only a regular file is read.
        let flags = (OFlags::NONBLOCK | OFlags::NOFOLLOW).bits() as i32;
        let file = match OpenOptions::new().read(true).custom_flags(flags).open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("it is not a regular file"));
        }
        Self::read(BufReader::new(file)).map(Some)
    }

    fn read(mut lines: impl BufRead) -> io::Result<Self> {
        let mut report = Self::default();
        let mut tasks: HashMap<String, usize> = HashMap::new();
        let mut warm = Warm::default();
        let mut misses: BTreeMap<(String, bool), (u64, u64)> = BTreeMap::new();
        let mut line = Vec::new();
        while lines.read_until(b'\n', &mut line)? > 0 {
            let record: Option<Value> = serde_json::from_slice(&line).ok();
            line.clear();
            let kind = record.as_ref().and_then(|r| r["type"].as_str());
            if kind == Some("log_full") {
                continue;
            }
            let Some(call) = record.as_ref().filter(|_| kind == Some("call")).and_then(Call::parse) else {
                report.skipped += 1;
                continue;
            };
            // Nothing was processed, so nothing could be read: a refused or lost request.
            if call.read == Some(0) && call.write == 0 && call.uncached == 0 {
                continue;
            }
            report.total.add(&call);
            report.providers.entry(call.provider.clone()).or_default().add(&call);
            report.models.entry(call.name()).or_default().add(&call);
            if let Some(role) = &call.role {
                report.roles.entry(role.clone()).or_default().add(&call);
            }
            let at = *tasks.entry(call.run.clone()).or_insert_with(|| {
                report.tasks.push((call.run.clone(), CacheTotals::default()));
                report.tasks.len() - 1
            });
            report.tasks[at].1.add(&call);
            let across = warm.see(&call).map(|(reason, tokens)| ((reason.to_owned(), true), tokens));
            let within = call.miss.clone().map(|(reason, tokens)| ((reason, false), tokens));
            // A task that goes on with a conversation knows better than the comparison with other tasks.
            if let Some((key, tokens)) = within.or(across) {
                let entry = misses.entry(key).or_default();
                entry.0 += 1;
                entry.1 += tokens;
            }
        }
        report.misses = misses
            .into_iter()
            .map(|((reason, between_tasks), (requests, tokens))| Misses {
                reason,
                between_tasks,
                requests,
                tokens,
            })
            .collect();
        report.misses.sort_by_key(|m| std::cmp::Reverse(m.tokens));
        Ok(report)
    }

    pub fn json(&self) -> Value {
        let groups = |name: &str, groups: &mut dyn Iterator<Item = (&String, &CacheTotals)>| -> Value {
            groups
                .map(|(key, totals)| {
                    let mut value = totals.json();
                    value[name] = json!(key);
                    value
                })
                .collect()
        };
        json!({
            "v": 1,
            "type": "cache_report",
            "total": self.total.json(),
            "providers": groups("provider", &mut self.providers.iter()),
            "models": groups("model", &mut self.models.iter()),
            "roles": groups("role", &mut self.roles.iter()),
            "tasks": groups("run", &mut self.tasks.iter().map(|(run, totals)| (run, totals))),
            "misses": self.misses.iter().map(|m| json!({
                "reason": m.reason,
                "between_tasks": m.between_tasks,
                "requests": m.requests,
                "tokens": m.tokens,
            })).collect::<Vec<_>>(),
            "skipped_lines": self.skipped,
        })
    }
}

/// A line of the cost log.
struct Call {
    provider: String,
    model: String,
    role: Option<String>,
    run: String,
    turn: u64,
    /// Seconds since 1970 at the end of the request.
    time: u64,
    prefix_hash: String,
    ttl: CacheTtl,
    /// `None`: not reported.
    read: Option<u64>,
    write: u64,
    uncached: u64,
    output: u64,
    cost_usd: Option<f64>,
    /// Reason, and tokens that were not read.
    miss: Option<(String, u64)>,
}

impl Call {
    fn parse(line: &Value) -> Option<Self> {
        let text = |key: &str| line[key].as_str().map(str::to_owned);
        let count = |key: &str| line["usage"][key].as_u64();
        let miss = &line["cache_miss"];
        let provider = text("provider")?;
        // Anthropic does not count writes as uncached input, so without them the sum is unknown. The others have none.
        let whole = provider != "anthropic" || count("cache_write").is_some();
        Some(Self {
            provider,
            model: text("model")?,
            role: text("role"),
            run: text("run")?,
            turn: line["turn"].as_u64()?,
            time: line["time"].as_str().and_then(parse_rfc3339)?,
            prefix_hash: text("prefix_hash")?,
            // Versions that did not write it had five minutes.
            ttl: line["cache_ttl"].as_str().and_then(CacheTtl::parse).unwrap_or_default(),
            // Without the uncached input there is no rate either.
            read: count("input").and(count("cache_read")).filter(|_| whole),
            write: count("cache_write").unwrap_or(0),
            uncached: count("input").unwrap_or(0),
            output: count("output").unwrap_or(0),
            cost_usd: line["cost_usd"].as_f64(),
            miss: miss["reason"].as_str().map(|reason| {
                let tokens = |key: &str| miss[key].as_u64().unwrap_or(0);
                (reason.to_owned(), tokens("expected").saturating_sub(tokens("read")))
            }),
        })
    }

    fn name(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }

    /// The same request with all of its `input` at the plain price, for the providers ader has a price table of.
    fn price_without_cache(&self, input: u64) -> Option<f64> {
        let usage = Usage { input, output: self.output, ..Usage::default() };
        match self.provider.as_str() {
            "anthropic" => cost_usd(&self.model, &usage),
            "openai" => openai_cost_usd(&self.model, &usage),
            _ => None,
        }
    }
}

/// Which prefixes a model still had in its cache when a task began.
#[derive(Default)]
struct Warm {
    /// By model: each prefix hash and until when it lives.
    models: HashMap<String, HashMap<String, u64>>,
    /// Model and run of the tasks that began. A second request of the first turn, after a failed one, finds what
    /// its own task left.
    began: HashSet<(String, String)>,
}

impl Warm {
    /// Why the first request of a task did not find its prefix, and how many tokens were written for that. Only a
    /// provider that reports what it writes can be asked.
    fn see(&mut self, call: &Call) -> Option<(&'static str, u64)> {
        let read = call.read?;
        if read == 0 && call.write == 0 {
            return None;
        }
        let unseen = !self.models.contains_key(&call.name());
        let prefixes = self.models.entry(call.name()).or_default();
        let lives = |until: &u64| *until > call.time;
        let same = prefixes.get(&call.prefix_hash).is_some_and(lives);
        let other = prefixes.values().any(lives);
        prefixes.insert(call.prefix_hash.clone(), call.time + call.ttl.duration().as_secs());
        let first = call.turn == 1 && self.began.insert((call.name(), call.run.clone()));
        if !first || call.write == 0 {
            return None;
        }
        let reason = match (same, other) {
            (true, _) if read == 0 => UNEXPLAINED,
            (false, true) => PREFIX_CHANGED,
            // Another project or machine of the account may have kept it warm.
            (false, false) if read == 0 && unseen => FIRST_REQUEST,
            (false, false) if read == 0 => EXPIRED,
            _ => return None,
        };
        Some((reason, call.write))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A request to `anthropic/claude-haiku-5-5` at `minute` of a day.
    fn call(run: &str, turn: u64, minute: u64, hash: &str, read: u64, write: u64) -> Value {
        let usage = json!({"input": 0, "output": 0, "cache_read": read, "cache_write": write});
        let cost = (read as f64 * 0.01 + write as f64 * 0.125) / 1e6;
        json!({"v": 1, "type": "call", "time": format!("2026-12-26T{:02}:{:02}:00.000Z", minute / 60, minute % 60),
            "run": run, "role": null, "provider": "anthropic", "model": "claude-haiku-5-5", "turn": turn,
            "attempt": 1, "outcome": "ok", "usage": usage, "cost_usd": cost, "prefix_hash": hash,
            "cache_ttl": "5m", "cache_miss": null})
    }

    fn report(lines: &[Value]) -> CacheReport {
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        CacheReport::read(text.as_bytes()).unwrap()
    }

    fn misses(report: &CacheReport) -> Vec<(&str, bool, u64, u64)> {
        report.misses.iter().map(|m| (m.reason.as_str(), m.between_tasks, m.requests, m.tokens)).collect()
    }

    #[test]
    fn rates_and_savings_add_up_by_model_and_task() {
        let mut other = call("r2", 1, 1, "h", 0, 0);
        other["provider"] = json!("openrouter");
        other["model"] = json!("v/m");
        other["role"] = json!("review");
        other["usage"] = json!({"input": 300, "output": 5, "cache_read": 100, "cache_write": null});
        let report = report(&[call("r1", 1, 0, "h", 0, 1000), call("r1", 2, 0, "h", 1000, 500), other]);
        let haiku = &report.models["anthropic/claude-haiku-5-5"];
        assert_eq!((haiku.requests, haiku.read, haiku.write), (2, 1000, 1500));
        assert_eq!(haiku.hit_rate(), Some(0.4));
        assert_eq!(haiku.later_hit_rate(), Some(1000.0 / 1500.0));
        // 2500 tokens at $0.10 a million, less 1000 at $0.01 and 1500 at $0.125.
        let saved = haiku.saved_usd().unwrap() * 1e6;
        assert!((saved - (250.0 - 10.0 - 187.5)).abs() < 1e-6, "{saved}");
        let router = &report.models["openrouter/v/m"];
        assert_eq!((router.hit_rate(), router.saved_usd(), router.unpriced), (Some(0.25), None, 1));
        assert_eq!(report.roles.keys().collect::<Vec<_>>(), ["review"]);
        assert_eq!(
            report.tasks.iter().map(|(run, t)| (run.as_str(), t.requests)).collect::<Vec<_>>(),
            [("r1", 2), ("r2", 1)]
        );
        assert_eq!(report.total.requests, 3);
        let shown = report.json();
        assert_eq!((&shown["models"][0]["hit_rate"], &shown["tasks"][1]["run"]), (&json!(0.4), &json!("r2")));
    }

    #[test]
    fn a_cache_that_is_only_written_costs_more_than_none() {
        let report = report(&[call("r1", 1, 0, "h", 0, 1000)]);
        assert!(report.total.saved_usd().unwrap() < 0.0);
        assert_eq!(report.total.later_hit_rate(), None);
    }

    #[test]
    fn a_task_that_starts_cold_is_compared_with_the_tasks_before_it() {
        let report = report(&[
            call("r1", 1, 0, "h", 0, 1000),
            call("r2", 1, 1, "h", 1000, 7),        // warm
            call("r3", 1, 2, "changed", 400, 600), // the static part is still read
            call("r4", 1, 3, "h", 1000, 7),        // alternating between two prefixes is no change
            call("r5", 1, 60, "h", 0, 900),
            call("r6", 1, 61, "h", 0, 800),
        ]);
        assert_eq!(
            misses(&report),
            [
                ("first_request", true, 1, 1000),
                ("expired", true, 1, 900),
                ("unexplained", true, 1, 800),
                ("prefix_changed", true, 1, 600)
            ]
        );
    }

    #[test]
    fn a_retry_is_not_compared_with_the_attempt_before_it() {
        let mut failed = call("r2", 1, 1, "h", 1000, 7);
        failed["outcome"] = json!("stream_error");
        let mut retry = call("r2", 1, 1, "h", 0, 1007);
        retry["attempt"] = json!(2);
        let report = report(&[call("r1", 1, 0, "h", 0, 1000), failed, retry]);
        assert_eq!(misses(&report), [("first_request", true, 1, 1000)]);
        assert_eq!(report.total.requests, 3);
    }

    #[test]
    fn an_unknown_write_makes_the_rate_of_an_anthropic_request_unknown() {
        let mut unknown = call("r1", 2, 0, "h", 100, 0);
        unknown["usage"] = json!({"input": 100, "output": 1, "cache_read": 100, "cache_write": null});
        let mut openai = unknown.clone();
        openai["provider"] = json!("openai");
        let report = report(&[unknown, openai]);
        let anthropic = &report.providers["anthropic"];
        assert_eq!((anthropic.unreported, anthropic.hit_rate(), anthropic.later_hit_rate()), (1, None, None));
        assert_eq!(report.providers["openai"].hit_rate(), Some(0.5));
    }

    #[test]
    fn an_hour_of_lifetime_is_taken_into_account() {
        let mut first = call("r1", 1, 0, "h", 0, 1000);
        first["cache_ttl"] = json!("1h");
        let report = report(&[first, call("r2", 1, 30, "changed", 0, 500)]);
        assert_eq!(misses(&report)[1], ("prefix_changed", true, 1, 500));
    }

    #[test]
    fn a_miss_in_a_conversation_is_counted_once_and_as_what_the_task_saw() {
        let mut later = call("r2", 1, 30, "h", 0, 1200);
        later["cache_miss"] = json!({"reason": "expired", "expected": 1000, "read": 0});
        let report = report(&[call("r1", 1, 0, "h", 0, 1000), later]);
        assert_eq!(misses(&report), [("expired", false, 1, 1000), ("first_request", true, 1, 1000)]);
    }

    #[test]
    fn unknown_counts_failed_requests_and_other_lines_do_not_spoil_a_rate() {
        let mut unknown = call("r1", 2, 0, "h", 0, 0);
        unknown["usage"] = json!({"input": null, "output": null, "cache_read": null, "cache_write": null});
        unknown["cost_usd"] = Value::Null;
        let mut old = call("r1", 1, 0, "h", 900, 100);
        old.as_object_mut().unwrap().retain(|key, _| !key.starts_with("cache_"));
        let report = report(&[
            old,
            unknown,
            call("r1", 3, 0, "h", 0, 0),
            json!({"v": 1, "type": "log_full"}),
            json!({"type": "news"}),
            json!("text"),
        ]);
        assert_eq!((report.total.requests, report.total.unreported, report.skipped), (2, 1, 2));
        assert_eq!(report.total.hit_rate(), Some(0.9));
    }

    #[test]
    fn only_a_regular_file_is_read() {
        let dir = tempfile::tempdir().unwrap();
        assert!(CacheReport::load(dir.path()).unwrap().is_none());
        let log = dir.path().join(".ader").join(FILE_NAME);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(dir.path().join("elsewhere"), "").unwrap();
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), &log).unwrap();
        assert!(CacheReport::load(dir.path()).is_err());
        std::fs::remove_file(&log).unwrap();
        std::fs::create_dir(&log).unwrap();
        assert!(CacheReport::load(dir.path()).is_err());
    }
}
