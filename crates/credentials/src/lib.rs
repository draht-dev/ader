//! The provider credentials of this process: which variables hold them, the shortest value ader
//! accepts, and where they come from. One place, so that the provider (which refuses a short key)
//! and the redactor (which masks the key) cannot disagree.
//!
//! A launcher can hand the credentials over on an inherited descriptor instead of the environment
//! ([`FD_VAR`] names it). They are then held here, in memory, and never enter ader's environment,
//! where any process of the same user could read them from `/proc/<pid>/environ`.

use std::ffi::OsString;
use std::io::Read;
use std::sync::OnceLock;

/// The shortest provider credential ader accepts and masks. A shorter value would mask ordinary
/// text, and could equal a word ader itself writes (a field name, a record type), which masking
/// would then rewrite. Every such word is shorter than this.
pub const MIN_CREDENTIAL_BYTES: usize = 16;

/// The variables the providers read their credential from (`ader-llm`'s `provider`).
pub const CREDENTIAL_VARS: [&str; 5] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "OPENAI_COMPAT_API_KEY",
];

/// Holds the number of the descriptor the credentials arrive on; never a credential itself.
pub const FD_VAR: &str = "ADER_CREDENTIALS_FD";

static HELD: OnceLock<Vec<(String, String)>> = OnceLock::new();

/// `NAME=value` entries, each ended by a NUL byte. A last entry without its NUL (a writer that
/// died half way) is an error, as is an entry that is not `NAME=value` or not UTF-8: a partial
/// handover must not be taken for a complete one.
pub fn parse(bytes: &[u8]) -> Result<Vec<(String, String)>, String> {
    if bytes.last().is_some_and(|&b| b != 0) {
        return Err("the credential entries end in the middle of an entry".into());
    }
    let mut out = Vec::new();
    for raw in bytes.split(|&b| b == 0).filter(|e| !e.is_empty()) {
        let entry = std::str::from_utf8(raw).map_err(|_| "a credential entry is not UTF-8".to_owned())?;
        let valid = entry.split_once('=').filter(|(name, _)| {
            name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        let (name, value) = valid.ok_or_else(|| "a credential entry is not NAME=value".to_owned())?;
        out.push((name.to_owned(), value.to_owned()));
    }
    Ok(out)
}

/// Reads the descriptor `fd` to its end and holds what it carried for [`var`] and [`vars`].
/// Reached through `/proc/self/fd`, because closing a descriptor by number needs `unsafe`; the
/// pipe is at its end afterwards and its writer is gone.
pub fn install_from_fd(fd: i32) -> Result<(), String> {
    let mut bytes = Vec::new();
    std::fs::File::open(format!("/proc/self/fd/{fd}"))
        .and_then(|mut f| f.read_to_end(&mut bytes))
        .map_err(|e| format!("cannot read the credential descriptor {fd}: {e}"))?;
    install(parse(&bytes)?)
}

/// Holds `entries`; only the first call can.
pub fn install(entries: Vec<(String, String)>) -> Result<(), String> {
    HELD.set(entries).map_err(|_| "the credentials were already installed".to_owned())
}

/// The value of `name`: a held credential first, then the environment.
pub fn var(name: &str) -> Option<String> {
    HELD.get()
        .and_then(|held| held.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone()))
        .or_else(|| std::env::var(name).ok())
}

/// The environment of this process and the held credentials.
pub fn vars() -> Vec<(OsString, OsString)> {
    let held = HELD.get().into_iter().flatten().map(|(n, v)| (OsString::from(n), OsString::from(v)));
    std::env::vars_os().chain(held).collect()
}

/// Refuses the credential `value` of `name` when it (trimmed) is shorter than
/// [`MIN_CREDENTIAL_BYTES`]. A blank value counts as unset.
pub fn check_key(name: &str, value: &str) -> Result<(), String> {
    let v = value.trim();
    if v.is_empty() || v.len() >= MIN_CREDENTIAL_BYTES {
        return Ok(());
    }
    Err(format!(
        "{name} must be at least {MIN_CREDENTIAL_BYTES} bytes: ader masks the key in everything it writes, \
         and a shorter value would mask ordinary text; for a keyless local server leave {name} unset, \
         and unset the variable of a provider you do not use"
    ))
}

/// Refuses every configured credential variable, of any provider, active or not.
pub fn check_lengths(get: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
    CREDENTIAL_VARS.iter().try_for_each(|name| get(name).map_or(Ok(()), |v| check_key(name, &v)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_are_nul_terminated_name_value_pairs() {
        assert_eq!(
            parse(b"A_B=x y\nz\0C=\0\0").unwrap(),
            [("A_B".to_owned(), "x y\nz".to_owned()), ("C".to_owned(), String::new())]
        );
        assert_eq!(parse(b"").unwrap(), []);
        assert_eq!(parse(b"\0").unwrap(), []);
    }

    #[test]
    fn a_partial_or_malformed_handover_is_an_error() {
        for bad in [&b"A=1"[..], b"A=1\0B=2", b"=1\0", b"1A=x\0", b"A-B=x\0", b"novalue\0", b"A=\xff\0"] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn every_configured_credential_of_every_provider_is_checked() {
        let get = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).to_owned())
        };
        assert!(check_lengths(&get(&[("OPENAI_API_KEY", "abcdefghijklmnop"), ("ANTHROPIC_API_KEY", "  ")]))
            .is_ok());
        for var in CREDENTIAL_VARS {
            let pairs: &'static [(&str, &str)] = Box::leak(Box::new([(var, " abcdefghijklmno\n")]));
            let e = check_lengths(&get(pairs)).unwrap_err();
            assert!(e.contains(var) && e.contains("at least 16 bytes") && !e.contains("abcdefghij"), "{e}");
        }
    }
}
