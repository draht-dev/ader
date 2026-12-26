//! A call of a host function that does not exist: QuickJS says only "not a function".

use crate::ScriptError;

/// Adds which functions there are, if the line that failed calls one that is not among `functions`. Added, never put in
/// the place of the message: when something else on that line failed, that still says so.
pub(crate) fn explain(mut error: ScriptError, code: &str, functions: &[String]) -> ScriptError {
    let line = error.line.and_then(|line| code.lines().nth((line as usize).checked_sub(1)?));
    if error.name != "TypeError" || error.message != "not a function" {
        return error;
    }
    if let Some((name, there)) = line.and_then(|line| missing(line, functions)) {
        error.message.push_str(&format!(": `tools.{name}` does not exist; there are {}", there.join(", ")));
    }
    error
}

/// The first call of an unknown `tools.…` in `line`, and the functions next to it.
fn missing(line: &str, functions: &[String]) -> Option<(String, Vec<String>)> {
    let part = |c: char| c.is_alphanumeric() || "_$.".contains(c);
    line.match_indices("tools.").find_map(|(at, start)| {
        let rest = &line[at + start.len()..];
        let (name, after) = rest.split_at(rest.find(|c| !part(c)).unwrap_or(rest.len()));
        let namespace = name.rfind('.').map_or("", |dot| &name[..=dot]);
        // The names of a server's tools are not known here.
        let known = |f: &String| f == name || (f.ends_with(".*") && name.starts_with(&f[..f.len() - 1]));
        if line[..at].ends_with(part) || !after.trim_start().starts_with('(') || functions.iter().any(known) {
            return None;
        }
        let next: Vec<String> =
            functions.iter().filter(|f| f.starts_with(namespace)).map(|f| format!("tools.{f}")).collect();
        (!next.is_empty()).then(|| (name.to_owned(), next))
    })
}
