//! `sandbox.read` and `sandbox.env` in a home directory of the test's own.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use crate::toolchain::Places;
use crate::{Config, ConfigError, Layer};

struct Home {
    _dir: TempDir,
    root: PathBuf,
}

impl Home {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for sub in ["me/.cargo/registry", "me/.config/ader", "me/.cache", "me/x", "other", "tmp"] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        fs::write(root.join("me/.cargo/config.toml"), "").unwrap();
        Self { _dir: dir, root }
    }

    fn at(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    /// Parses a global file with `@` for the root of this test. `HOME` is `home`, when there is one.
    fn parse_as(&self, home: Option<&str>, text: &str) -> Result<Config, ConfigError> {
        let var = |name: &str| -> Option<OsString> {
            match name {
                "HOME" => home.map(|h| self.at(h).into()),
                "TMPDIR" => Some(self.at("tmp").into()),
                _ => None,
            }
        };
        let file = self.at("me/.config/ader/ader.toml");
        let text = text.replace('@', self.root.to_str().unwrap());
        Layer::parse(&text, &file, Some(&Places::new(&var, Some(&file)))).map(|layer| layer.config)
    }

    fn parse(&self, text: &str) -> Result<Config, ConfigError> {
        self.parse_as(Some("me"), text)
    }

    /// The names and targets of `entries`, relative to the root of this test.
    fn grants(&self, entries: &str) -> Vec<(String, String)> {
        let config = self.parse(&format!("[sandbox]\nread = {entries}\n")).unwrap();
        let short = |p: &Path| p.strip_prefix(&self.root).unwrap().to_str().unwrap().to_owned();
        config.sandbox.read.iter().map(|g| (short(&g.name), short(&g.target))).collect()
    }
}

fn pair(name: &str, target: &str) -> (String, String) {
    (name.to_owned(), target.to_owned())
}

#[test]
fn an_entry_keeps_its_name_and_the_place_it_leads_to() {
    let h = Home::new();
    fs::rename(h.at("me/.cargo"), h.at("other/cargo")).unwrap();
    symlink("../other/cargo", h.at("me/.cargo")).unwrap();
    assert_eq!(
        h.grants("[\"~/.cargo/registry\", \"@/other//cargo/./config.toml\", \"~/x/../.cargo/registry/\"]"),
        [
            pair("me/.cargo/registry", "other/cargo/registry"),
            pair("other/cargo/config.toml", "other/cargo/config.toml"),
            pair("other/cargo/registry", "other/cargo/registry"),
        ]
    );
}

#[test]
fn an_entry_that_does_not_exist_here_is_left_out() {
    let h = Home::new();
    symlink("nowhere", h.at("me/dangling")).unwrap();
    let entries = "[\"~/.rustup\", \"/nonexistent/a/b\", \"~/dangling\", \"~/.cargo/config.toml/x\", \"~/.cargo/registry\"]";
    assert_eq!(h.grants(entries), [pair("me/.cargo/registry", "me/.cargo/registry")]);
}

#[test]
fn an_entry_that_would_show_too_much_is_an_error_with_its_line() {
    let h = Home::new();
    fs::create_dir_all(h.at("me/.cache/ader/stage")).unwrap();
    symlink("..", h.at("me/x/up")).unwrap();
    symlink(h.at("me/.config"), h.at("other/settings")).unwrap();
    for (entry, says) in [
        ("registry", "absolute path"),
        ("./x", "absolute path"),
        ("", "absolute path"),
        ("~other/x", "absolute path"),
        ("/", "the home directory"),
        ("~", "the home directory"),
        ("~/", "the home directory"),
        ("@", "the home directory"),
        ("@/me", "the home directory"),
        ("~/x/..", "the home directory"),
        ("~/x/up", "the home directory"),
        ("~/x/up/.config/ader", "configuration"),
        ("~/.config", "configuration"),
        ("~/.config/ader/ader.toml", "configuration"),
        ("@/other/settings", "configuration"),
        ("~/.cache", "cache"),
        ("~/.cache/ader", "cache"),
        ("~/.cache/ader/stage", "cache"),
        ("@/tmp", "staged changes"),
        ("/tmp", "contains"),
        ("/proc/self", "/proc"),
        ("/dev", "/dev"),
    ] {
        let text = format!("[sandbox]\nread = [\n  \"~/.cargo/registry\",\n  \"{entry}\",\n]\n");
        let error = h.parse(&text).expect_err(entry);
        assert_eq!((error.field.as_deref(), error.line), (Some("sandbox.read"), Some(4)), "{entry}: {error}");
        assert!(error.message.starts_with("entry 2 ") && error.message.contains(says), "{entry}: {error}");
        assert!(!error.loosens, "{error}");
    }
    // The same places before ader made them.
    fs::remove_dir_all(h.at("me/.cache/ader")).unwrap();
    for entry in ["~/.cache", "~/.cache/ader/stage"] {
        assert!(h.parse(&format!("[sandbox]\nread = [\"{entry}\"]\n")).is_err(), "{entry}");
    }
    for value in ["\"/x\"", "[1]", "{ a = \"/x\" }"] {
        let error = h.parse(&format!("[sandbox]\nread = {value}\n")).expect_err(value);
        assert_eq!((error.field.as_deref(), error.line), (Some("sandbox.read"), Some(2)), "{error}");
    }
}

#[test]
fn a_home_path_without_a_home_directory_is_an_error() {
    let h = Home::new();
    for text in ["[sandbox]\nread = [\"~/x\"]\n", "[sandbox]\nenv = { X = \"~/x\" }\n"] {
        let error = h.parse_as(None, text).unwrap_err();
        assert!(error.message.contains("HOME") && error.line == Some(2), "{error}");
    }
    assert!(h.parse_as(None, "[sandbox]\nread = [\"@/me/x\"]\nenv = { X = \"a~/x\" }\n").is_ok());
}

#[test]
fn values_are_fixed_texts_and_only_a_leading_tilde_means_the_home_directory() {
    let h = Home::new();
    let config = h
        .parse(
            "[sandbox.env]\nCARGO_HOME = \"~/.cargo\"\nTAIL = \"-Dx=~/y $HOME\"\nEMPTY = \"\"\n_x1 = \"~\"\n",
        )
        .unwrap();
    let cargo = h.at("me/.cargo").to_str().unwrap().to_owned();
    let expected = [("CARGO_HOME", cargo.as_str()), ("TAIL", "-Dx=~/y $HOME"), ("EMPTY", ""), ("_x1", "~")];
    assert_eq!(config.sandbox.env, expected.map(|(n, v)| (n.to_owned(), v.to_owned())));
}

#[test]
fn a_variable_that_is_not_the_users_to_set_is_an_error() {
    let h = Home::new();
    for name in [
        "PATH",
        "HOME",
        "TMPDIR",
        "TERM",
        "http_proxy",
        "HTTPS_PROXY",
        "NO_PROXY",
        "ALL_PROXY",
        "ANTHROPIC_BASE_URL",
        "CARGO_REGISTRY_TOKEN",
        "MY_API_KEY",
    ] {
        let text = format!("[sandbox.env]\nCARGO_HOME = \"/x\"\n{name} = \"do-not-repeat\"\n");
        let error = h.parse(&text).expect_err(name);
        assert_eq!(error.field, Some(format!("sandbox.env.{name}")), "{error}");
        assert_eq!(error.line, Some(3), "{error}");
        assert!(!error.to_string().contains("do-not-repeat"), "{error}");
    }
    for (line, field) in [
        ("\"A=B\" = \"x\"", "sandbox.env"),
        ("\"\" = \"x\"", "sandbox.env"),
        ("1A = \"x\"", "sandbox.env"),
        ("A = 1", "sandbox.env.A"),
        ("A = \"x\\u0000y\"", "sandbox.env.A"),
    ] {
        let error = h.parse(&format!("[sandbox.env]\n{line}\n")).expect_err(line);
        assert_eq!((error.field.as_deref(), error.line), (Some(field), Some(2)), "{line}: {error}");
    }
    let error = h.parse("[sandbox]\nenv = \"A=1\"\n").unwrap_err();
    assert_eq!((error.field.as_deref(), error.line), (Some("sandbox.env"), Some(2)), "{error}");
}
