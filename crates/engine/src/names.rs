//! A call of a host function that does not exist: QuickJS says only "not a function".

use std::collections::BTreeSet;

use crate::ScriptError;

/// Adds which functions there are, if the line that failed calls one that is not among `functions`. Added, never put in
/// the place of the message: when something else on that line failed, that still says so.
pub(crate) fn explain(mut error: ScriptError, code: &str, functions: &[String]) -> ScriptError {
    let line = error.line.and_then(|line| code.lines().nth((line as usize).checked_sub(1)?));
    if error.name != "TypeError" || error.message != "not a function" {
        return error;
    }
    let missing = line.map_or(BTreeSet::new(), |line| missing(line, functions));
    let next_to = |name: &str, f: &String| f.starts_with(name.rfind('.').map_or("", |dot| &name[..=dot]));
    let there = functions.iter().filter(|f| missing.iter().any(|name| next_to(name, f)));
    let list = |names: Vec<String>| names.join(", ");
    let there = list(there.map(|f| format!("tools.{f}")).collect());
    if !there.is_empty() {
        let verb = if missing.len() == 1 { "does" } else { "do" };
        let missing = list(missing.iter().map(|name| format!("`tools.{name}`")).collect());
        error.message.push_str(&format!(": {missing} {verb} not exist; there are {there}"));
    }
    error
}

/// Every unknown `tools.…` that `line` calls. Which of them failed is not known, and one can be in a text.
fn missing<'a>(line: &'a str, functions: &[String]) -> BTreeSet<&'a str> {
    let part = |c: char| c.is_alphanumeric() || "_$.".contains(c);
    let called = line.match_indices("tools.").filter_map(|(at, start)| {
        let rest = &line[at + start.len()..];
        let (name, after) = rest.split_at(rest.find(|c| !part(c)).unwrap_or(rest.len()));
        (!line[..at].ends_with(part) && after.trim_start().starts_with('(')).then_some(name)
    });
    // The names of a server's tools are not known here.
    let is = |f: &String, name: &str| f == name || (f.ends_with(".*") && name.starts_with(&f[..f.len() - 1]));
    called.filter(|name| !functions.iter().any(|f| is(f, name))).collect()
}
