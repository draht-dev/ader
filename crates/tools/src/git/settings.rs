//! The environment of programs that may commit, and what they get of the user's own Git settings: who commits, what is
//! ignored everywhere, which attributes files have, how lines end and which hooks run. Never the whole file, as it can hold tokens
//! (`url.<base>.insteadOf`, `http.extraHeader`).

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::repo::{Repositories, Repository};
use crate::gitconfig::{self, assignments, MAX_CONFIG_BYTES};

/// How deep Git follows files that include files.
const MAX_INCLUDES: usize = 10;
const ATTRIBUTES: &str = "core.attributesFile";
pub(super) const HOOKS: &str = "core.hooksPath";
/// Who commits, and how lines end.
const PLAIN: [&str; 9] = [
    "user.name",
    "user.email",
    "user.useConfigOnly",
    "author.name",
    "author.email",
    "committer.name",
    "committer.email",
    "core.autocrlf",
    "core.eol",
];

/// Stronger than what the repository says. Git would otherwise clean up while a program runs, write each file through
/// to the disk although ader does that when it takes a commit over, start a daemon that ends with the call, keep a part
/// of the index in another file, record how conflicts were solved, or write the branch it follows into `config`, which
/// is read-only.
const PROGRAMS: [(&str, &str); 7] = [
    ("gc.auto", "0"),
    ("maintenance.auto", "false"),
    ("core.fsync", "none"),
    ("core.fsmonitor", "false"),
    ("core.splitIndex", "false"),
    ("rerere.enabled", "false"),
    ("branch.autoSetupMerge", "false"),
];

/// What the user's global configuration says. Read before each program, so that a change is seen by the next one.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct UserSettings {
    /// Key and value, as Git's configuration file for the program gets them.
    pub values: Vec<(String, String)>,
    /// The files outside the project they name: the lists of ignored files and of attributes, and the hooks.
    pub files: Vec<PathBuf>,
    /// The user has commits signed. Programs do not get the keys.
    pub signs: bool,
}

impl UserSettings {
    /// `repository` is the folder of the repository: a configuration can hold only for those in one place.
    /// An error if a hook of the user would not run, or a commit had the wrong author, and nobody would notice.
    pub fn read(repository: &Path, env: &dyn Fn(&str) -> Option<OsString>) -> Result<Self, String> {
        let home = env("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
        let raw = Raw::of(home.as_deref(), repository, &gitconfig::global_configs(env));
        if let Some(why) = raw.unclear {
            return Err(why);
        }
        let last = |key: &str| raw.last(key);
        let mut out = Self { signs: last("commit.gpgsign").is_some_and(is_true), ..Self::default() };
        for key in PLAIN {
            out.values
                .extend(last(&key.to_ascii_lowercase()).map(|value| (key.to_owned(), value.to_owned())));
        }
        out.values.extend(raw.hooks().cloned());
        let expand = |name: &str, value: &str| {
            let unknown = || format!("{name} is `{value}` in the user's global Git configuration");
            expand(value, home.as_deref()).ok_or_else(unknown)
        };

        let default = |name: &str| {
            let set = env("XDG_CONFIG_HOME").filter(|dir| !dir.is_empty()).map(PathBuf::from);
            Some(set.or_else(|| Some(home.as_ref()?.join(".config")))?.join(name))
        };
        for (name, usual) in [("core.excludesFile", "git/ignore"), (ATTRIBUTES, "git/attributes")] {
            let file = match last(&name.to_ascii_lowercase()) {
                Some(value) => Some(expand(name, value)?),
                None => default(usual),
            };
            // One in the project, where Git starts to look.
            if let Some(file) = file.as_ref().filter(|file| file.is_relative()) {
                out.values.push((name.to_owned(), text(file)?));
            } else if let Some(file) =
                file.and_then(|file| file.canonicalize().ok()).filter(|file| file.is_file())
            {
                out.values.push((name.to_owned(), text(&file)?));
                out.files.push(file);
            }
        }

        // Without a value Git runs none, also not those of the repository.
        if let Some(value) = last("core.hookspath") {
            let dir = expand(HOOKS, value)?;
            match dir.canonicalize() {
                Ok(real) if dir.is_absolute() => {
                    // A hook is often a link to a file somewhere else.
                    let hooks = fs::read_dir(&real).into_iter().flatten().flatten().map(|entry| entry.path());
                    let links = hooks.filter(|path| path.is_symlink());
                    out.files
                        .extend(links.filter_map(|link| link.canonicalize().ok()).filter(|to| to.is_file()));
                    out.values.push((HOOKS.to_owned(), text(&real)?));
                    out.files.push(real);
                }
                // One in the project, or none.
                _ => out.values.push((HOOKS.to_owned(), value.to_owned())),
            }
        }
        Ok(out)
    }

    /// What programs get as `key`.
    pub fn value(&self, key: &str) -> Option<&str> {
        self.values.iter().find(|(name, _)| name == key).map(|(_, value)| value.as_str())
    }

    /// As a configuration file.
    fn file(&self) -> String {
        self.lines(&[""])
    }

    /// For ader's own processes, as a configuration file: who the user is, which files have a filter and how lines end.
    /// What the repository says about that counts more, as always.
    pub fn identity(&self) -> String {
        self.lines(&["user.", "committer.", ATTRIBUTES, "core.autocrlf", "core.eol"])
    }

    fn lines(&self, wanted: &[&str]) -> String {
        let mut file = String::new();
        let wanted = |key: &str| wanted.iter().any(|start| key.starts_with(start));
        for (key, value) in self.values.iter().filter(|(key, _)| wanted(key)) {
            // `core`, or `hook "name"`.
            let (section, name) = key.rsplit_once('.').unwrap_or((key, ""));
            let value =
                value.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\t', "\\t");
            file += &format!("[{section}]\n\t{name} = \"{value}\"\n");
        }
        file
    }
}

/// What programs that may commit get in their environment. `config`: the file of [`write`]. `given` is what the
/// user sets under `[sandbox.env]`: it can list settings of its own in the same way, and those win.
pub fn environment(config: &Path, given: &[(String, String)]) -> Vec<(OsString, OsString)> {
    let theirs = |name: &str| given.iter().rev().find(|(n, _)| n == name).map(|(_, value)| value.as_str());
    let listed: usize = theirs("GIT_CONFIG_COUNT").and_then(|n| n.parse().ok()).unwrap_or(0);
    let has = |key: &str| {
        (0..listed)
            .any(|i| theirs(&format!("GIT_CONFIG_KEY_{i}")).is_some_and(|k| k.eq_ignore_ascii_case(key)))
    };
    let mut vars: Vec<(OsString, OsString)> =
        vec![("GIT_CONFIG_GLOBAL".into(), config.into()), ("GIT_OPTIONAL_LOCKS".into(), "0".into())];
    vars.retain(|(name, _)| name.to_str().is_some_and(|name| theirs(name).is_none()));
    let ours: Vec<_> = PROGRAMS.iter().filter(|(key, _)| !has(key)).collect();
    vars.extend(numbered(listed, ours.into_iter().copied()));
    vars
}

/// `settings` as Git reads them from the environment, after the `first` ones that are there already.
pub fn numbered<'a>(
    first: usize,
    settings: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<(OsString, OsString)> {
    let mut vars = Vec::new();
    let mut count = first;
    for (key, value) in settings {
        vars.push((format!("GIT_CONFIG_KEY_{count}").into(), key.into()));
        vars.push((format!("GIT_CONFIG_VALUE_{count}").into(), value.into()));
        count += 1;
    }
    vars.push(("GIT_CONFIG_COUNT".into(), count.to_string().into()));
    vars
}

/// What configuration files say, with the ones they include.
pub(super) struct Raw<'a> {
    home: Option<&'a Path>,
    repository: &'a Path,
    /// `section.key` or `section "name".key` and value, in the order Git reads them: the last one counts.
    found: Vec<(String, String)>,
    /// Each file that is included, as it is written there, and the folder where that starts.
    pub included: Vec<(String, PathBuf)>,
    /// Why they can say something else to Git.
    pub unclear: Option<String>,
}

impl<'a> Raw<'a> {
    pub fn of(home: Option<&'a Path>, repository: &'a Path, files: &[PathBuf]) -> Self {
        let mut raw = Self { home, repository, found: Vec::new(), included: Vec::new(), unclear: None };
        for file in files {
            raw.read(file, 0);
        }
        raw
    }

    pub fn last(&self, key: &str) -> Option<&str> {
        self.found.iter().rev().find(|(name, _)| name == key).map(|(_, value)| value.as_str())
    }

    /// The hooks that the settings define themselves, as Git can since version 2.54. One can have several events.
    fn hooks(&self) -> impl Iterator<Item = &(String, String)> {
        self.found.iter().filter(|(key, _)| hook_name(key).is_some())
    }

    /// Their names.
    pub fn hook_names(&self) -> BTreeSet<String> {
        self.found.iter().filter_map(|(key, _)| hook_name(key)).collect()
    }

    /// A file that is missing or cannot be read says nothing, as for Git.
    fn read(&mut self, file: &Path, depth: usize) {
        let Some(meta) = fs::metadata(file).ok().filter(fs::Metadata::is_file) else { return };
        if meta.len() > MAX_CONFIG_BYTES {
            self.unclear = Some(format!("{} is larger than 16 MiB", file.display()));
            return;
        }
        let Ok(text) = fs::read(file) else { return };
        for (section, key, value) in assignments(&joined(&String::from_utf8_lossy(&text))) {
            let value = unquoted(value);
            let base = file.parent().unwrap_or(Path::new("/"));
            let included = match section.split_once('"') {
                None => section == "include",
                Some((name, condition)) if name.trim_end() == "includeif" => {
                    let condition = condition.trim_end_matches('"');
                    self.holds(condition, base).unwrap_or_else(|| {
                        let what = format!("the condition `{condition}`, which ader cannot compare");
                        self.unclear = Some(format!("{} has {what}", file.display()));
                        false
                    })
                }
                Some(_) => false,
            };
            if included && key == "path" && depth < MAX_INCLUDES {
                if let Some(path) = expand(&value, self.home) {
                    self.read(&base.join(path), depth + 1);
                }
                self.included.push((value, base.to_owned()));
            } else {
                self.found.push((format!("{section}.{key}"), value));
            }
        }
    }

    /// Whether the condition of an `includeIf` holds. Only the place of the repository is known here. `None` if it has
    /// a pattern with more than `*` and `?`.
    fn holds(&self, condition: &str, base: &Path) -> Option<bool> {
        let (pattern, any_case) = match condition.split_once(':') {
            Some(("gitdir", pattern)) => (pattern, false),
            Some(("gitdir/i", pattern)) => (pattern, true),
            _ => return Some(false),
        };
        if pattern.contains(['[', '\\']) {
            return None;
        }
        let from =
            |dir: &Path, rest: &str| dir.canonicalize().ok().map(|dir| format!("{}/{rest}", dir.display()));
        let pattern = if let Some(rest) = pattern.strip_prefix("~/") {
            self.home.and_then(|home| from(home, rest))
        } else if let Some(rest) = pattern.strip_prefix("./") {
            from(base, rest)
        } else if pattern.starts_with('/') {
            Some(pattern.to_owned())
        } else {
            Some(format!("**/{pattern}"))
        };
        let Some(mut pattern) = pattern else { return Some(false) };
        if pattern.ends_with('/') {
            pattern += "**";
        }
        let mut path = self.repository.to_string_lossy().into_owned();
        if any_case {
            (pattern, path) = (pattern.to_lowercase(), path.to_lowercase());
        }
        let parts = |text: &str| {
            text.split('/').filter(|part| !part.is_empty()).map(str::to_owned).collect::<Vec<_>>()
        };
        Some(path_matches(&parts(&pattern), &parts(&path)))
    }
}

/// The name of the hook that `key` says something about: `hook "name".event`, or `hook.name.event` as it was written long
/// ago. Whatever else is in such a section, Git does not know it.
fn hook_name(key: &str) -> Option<String> {
    let (section, key) = key.rsplit_once('.')?;
    let name = match section.split_once('"') {
        Some((first, quoted)) if first.trim_end() == "hook" => quoted.strip_suffix('"')?,
        Some(_) => return None,
        None => section.strip_prefix("hook.")?,
    };
    let mut chars = name.chars();
    let plain = std::iter::from_fn(|| match chars.next() {
        Some('\\') => chars.next(),
        other => other,
    });
    ["command", "enabled", "event"].contains(&key).then(|| plain.collect())
}

/// `**` stands for any number of folders.
fn path_matches(pattern: &[String], path: &[String]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        // At the end it stands for something: a folder does not match what is in it.
        Some((first, [])) if first == "**" => !path.is_empty(),
        Some((first, rest)) if first == "**" => (0..=path.len()).any(|n| path_matches(rest, &path[n..])),
        Some((first, rest)) => path.split_first().is_some_and(|(part, others)| {
            name_matches(first.as_bytes(), part.as_bytes()) && path_matches(rest, others)
        }),
    }
}

/// `*` and `?` in a name.
fn name_matches(pattern: &[u8], name: &[u8]) -> bool {
    match (pattern.split_first(), name.split_first()) {
        (None, None) => true,
        (Some((b'*', rest)), _) => (0..=name.len()).any(|n| name_matches(rest, &name[n..])),
        (Some((b'?', rest)), Some((_, others))) => name_matches(rest, others),
        (Some((a, rest)), Some((b, others))) => a == b && name_matches(rest, others),
        _ => false,
    }
}

/// Every value in one line: a `\` at the end of a line, but not of a comment, goes on in the next one.
pub(super) fn joined(text: &str) -> String {
    let (mut out, mut quoted) = (String::with_capacity(text.len()), false);
    for line in text.lines() {
        let mut chars = line.chars();
        let goes_on = loop {
            match chars.next() {
                None => break false,
                Some('#' | ';') if !quoted => break false,
                Some('\\') if chars.as_str().is_empty() => break true,
                Some('\\') => drop(chars.next()),
                Some('"') => quoted = !quoted,
                Some(_) => {}
            }
        };
        if goes_on {
            out.push_str(&line[..line.len() - 1]);
        } else {
            out.extend([line, "\n"]);
            quoted = false;
        }
    }
    out
}

/// A value as Git reads it: quotes can be anywhere in it, and a comment ends it.
pub(super) fn unquoted(raw: &str) -> String {
    let (mut out, mut quoted, mut end) = (String::new(), false, 0);
    let mut chars = raw.trim().chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => quoted = !quoted,
            '#' | ';' if !quoted => break,
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('b') => out.push('\u{8}'),
                Some(other) => out.push(other),
                None => {}
            },
            c => out.push(c),
        }
        // Spaces before a comment are none of the value.
        if quoted || !c.is_whitespace() {
            end = out.len();
        }
    }
    out.truncate(end);
    out
}

pub(super) fn is_true(value: &str) -> bool {
    matches!(value.to_ascii_lowercase().as_str(), "true" | "yes" | "on")
        || value.parse::<i32>().is_ok_and(|number| number != 0)
}

/// A path as Git reads it. `None` for one in the home directory of somebody by name.
pub(super) fn expand(value: &str, home: Option<&Path>) -> Option<PathBuf> {
    match value.strip_prefix("~/") {
        Some(rest) => Some(home?.join(rest)),
        None if value.starts_with('~') || value.starts_with("%(prefix)") => None,
        None => Some(PathBuf::from(value)),
    }
}

/// The configuration file is text.
fn text(path: &Path) -> Result<String, String> {
    let odd = || format!("the user's global Git configuration names {}, which is not text", path.display());
    path.to_str().map(str::to_owned).ok_or_else(odd)
}

/// Writes the file that [`environment`] names. Where neither the user nor one of `repos` has an address, Git is not to make
/// one up from the names of the account and the computer.
pub fn write(config: &Path, settings: &UserSettings, repos: &Repositories) -> io::Result<()> {
    let own = |repo: &Repository| Raw::of(None, &repo.own, &repo.settings()).last("user.email").is_some();
    let known = settings.value("user.email").is_some() || repos.all.iter().all(own);
    let first = if known { "" } else { "[user]\n\tuseConfigOnly = true\n" };
    fs::write(config, first.to_owned() + &settings.file())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Home(tempfile::TempDir);

    impl Home {
        fn new(files: &[(&str, &str)]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            for (name, text) in files {
                let path = dir.path().join(name);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, text).unwrap();
            }
            Self(dir)
        }

        fn path(&self) -> PathBuf {
            self.0.path().canonicalize().unwrap()
        }

        fn read(&self, repository: &str) -> Result<UserSettings, String> {
            let home = self.path();
            UserSettings::read(&home.join(repository), &|name| (name == "HOME").then(|| home.clone().into()))
        }

        fn value(&self, repository: &str, key: &str) -> Option<String> {
            self.read(repository).unwrap().value(key).map(str::to_owned)
        }
    }

    #[test]
    fn only_harmless_settings_reach_a_program() {
        let home = Home::new(&[(
            ".gitconfig",
            "[user]\n name = Ada \"Countess\" Lovelace # me\n email = ada@example.org\n signingKey = K1\n\
             [url \"https://token@host/\"]\n insteadOf = https://host/\n\
             [http]\n extraHeader = \"Authorization: secret\"\n[core]\n autocrlf = input\n editor = vim\n\
             [commit]\n gpgSign = true\n",
        )]);
        let read = home.read("p/.git").unwrap();
        assert!(read.signs);
        assert_eq!(
            read.file(),
            "[user]\n\tname = \"Ada Countess Lovelace\"\n[user]\n\temail = \"ada@example.org\"\n\
             [core]\n\tautocrlf = \"input\"\n"
        );
        // ader's own Git compares files with what is staged of them.
        assert_eq!(read.identity(), read.file());
    }

    #[test]
    fn a_number_is_true_or_false_as_for_git() {
        for (value, expected) in [
            ("yes", true),
            ("On", true),
            ("1", true),
            ("2", true),
            ("-1", true),
            ("0", false),
            ("no", false),
            ("", false),
        ] {
            assert_eq!(is_true(value), expected, "{value:?}");
        }
    }

    #[test]
    fn a_key_without_a_value_is_true() {
        let config =
            "[commit]\n\tgpgSign ; always\n[core]\n\tautocrlf # as with autocrlf = true\n\n# x = y\n";
        let read = Home::new(&[(".gitconfig", config)]).read("p/.git").unwrap();
        assert!(read.signs);
        assert_eq!(read.values, [("core.autocrlf".to_owned(), "true".to_owned())]);
    }

    /// Without what it says a commit can have the wrong author, and a hook would not run.
    #[test]
    fn a_configuration_that_ader_cannot_read_as_git_does_is_an_error() {
        let home = Home::new(&[
            (".gitconfig", "[include]\n path = more\n"),
            ("more", "[includeIf \"gitdir:~/[Ww]ork/\"]\n path = work\n"),
        ]);
        let why = home.read("p/.git").unwrap_err();
        assert!(why.contains("/more") && why.contains("`gitdir:~/[Ww]ork/`"), "{why}");
        fs::File::create(home.path().join("more")).unwrap().set_len(20 << 20).unwrap();
        let why = home.read("p/.git").unwrap_err();
        assert!(why.contains("/more") && why.contains("16 MiB"), "{why}");
    }

    /// Git looks for it from the top of the working tree, whatever folder ader runs in.
    #[test]
    fn a_file_in_the_project_is_named_as_the_user_names_it() {
        let home =
            Home::new(&[(".gitconfig", "[core]\n excludesFile = ignored\n attributesFile = .attributes\n")]);
        let read = home.read("p/.git").unwrap();
        let expected = [("core.excludesFile", "ignored"), ("core.attributesFile", ".attributes")];
        assert_eq!(read.values, expected.map(|(key, file)| (key.to_owned(), file.to_owned())));
        assert!(read.files.is_empty());
    }

    #[test]
    fn a_value_survives_the_way_into_the_file_for_the_program() {
        let odd = "a \"b\" \\c;#d\te";
        let settings = UserSettings {
            values: vec![("user.email".to_owned(), odd.to_owned())],
            ..UserSettings::default()
        };
        let file = settings.file();
        let (_, key, raw) = assignments(&file).next().unwrap();
        assert_eq!((key.as_str(), unquoted(raw).as_str()), ("email", odd));
    }

    #[test]
    fn an_identity_for_one_folder_counts_only_there() {
        let home = Home::new(&[
            (
                ".gitconfig",
                "[user]\n email = me@home\n[includeIf \"gitdir:~/Work/\"]\n path = work.inc\n\
                 [includeIf \"gitdir:clients/*/.git\"]\n path = ~/client.inc\n[includeIf \"onbranch:main\"]\n path = no.inc\n",
            ),
            ("work.inc", "[user]\n email = me@work\n"),
            ("client.inc", "[user]\n email = me@client\n"),
            ("no.inc", "[user]\n email = nobody\n"),
        ]);
        for (repository, email) in [
            ("p/.git", "me@home"),
            ("Work/p/.git", "me@work"),
            ("Work/deep/p/.git/worktrees/x", "me@work"),
            ("Worker/p/.git", "me@home"),
            ("work/p/.git", "me@home"),
            ("clients/one/.git", "me@client"),
            ("clients/one/two/.git", "me@home"),
        ] {
            assert_eq!(home.value(repository, "user.email").as_deref(), Some(email), "{repository}");
        }
    }

    #[test]
    fn the_ignore_file_and_the_hooks_of_the_user_are_shown_where_they_are() {
        let home = Home::new(&[
            (".gitconfig", "[core]\n hooksPath = ~/hooks\n"),
            (".config/git/ignore", "*.log\n"),
            ("hooks/pre-commit", ""),
            ("elsewhere/commit-msg", ""),
        ]);
        std::os::unix::fs::symlink("../elsewhere/commit-msg", home.path().join("hooks/commit-msg")).unwrap();
        let mut files = home.read("p/.git").unwrap().files;
        files.sort();
        let expected = [".config/git/ignore", "elsewhere/commit-msg", "hooks"];
        assert_eq!(files, expected.map(|name| home.path().join(name)));
        assert_eq!(
            home.value("p/.git", "core.hooksPath"),
            Some(home.path().join("hooks").display().to_string())
        );

        let relative =
            Home::new(&[(".gitconfig", "[core]\n hooksPath = .husky\n excludesFile = ~/missing\n")]);
        assert_eq!(relative.read("p/.git").unwrap().files, Vec::<PathBuf>::new());
        assert_eq!(relative.value("p/.git", "core.hooksPath").as_deref(), Some(".husky"));

        // The user has those of the repository switched off.
        let none = Home::new(&[(".gitconfig", "[core]\n hooksPath =\n")]);
        assert_eq!(none.read("p/.git").unwrap().file(), "[core]\n\thooksPath = \"\"\n");

        // Nobody would notice that these do not run, or that all files are added.
        for key in ["hooksPath", "excludesFile"] {
            let other = Home::new(&[(".gitconfig", &format!("[core]\n {key} = ~somebody/x\n"))]);
            let why = other.read("p/.git").unwrap_err();
            assert!(why.contains(&format!("core.{key} is `~somebody/x`")), "{why}");
        }
    }

    /// Git can have them in its settings since version 2.54. A name can hold anything.
    #[test]
    fn hooks_that_the_settings_define_reach_a_program_in_their_order() {
        let config = "[hook \"a.b\"]\n event = pre-commit\n event = commit-msg\n command = check \\\n  \"--all\" # x\n\
                      [Hook \"say \\\"hi\\\"\"] enabled = false\n[hook.old]\n event = pre-push\n[hooks] x = y\n\
                      [hook] event = e\n[hook-helper] command = c\n[alias \"x\"] command = c\n\
                      [hook \"a.b\"] token = secret\n";
        let home = Home::new(&[(".gitconfig", config)]);
        assert_eq!(
            home.read("p/.git").unwrap().file(),
            "[hook \"a.b\"]\n\tevent = \"pre-commit\"\n[hook \"a.b\"]\n\tevent = \"commit-msg\"\n\
             [hook \"a.b\"]\n\tcommand = \"check   --all\"\n[hook \"say \\\"hi\\\"\"]\n\tenabled = \"false\"\n\
             [hook.old]\n\tevent = \"pre-push\"\n"
        );
        let file = home.path().join(".gitconfig");
        let names = Raw::of(None, Path::new("/p"), &[file]).hook_names();
        assert_eq!(names.into_iter().collect::<Vec<_>>(), ["a.b", "old", "say \"hi\""]);
    }

    #[test]
    fn a_value_goes_on_in_the_next_line_unless_a_comment_ends_it() {
        for (text, expected) in [
            ("a = b \\\n c\nd = e\n", "a = b  c\nd = e\n"),
            ("a = \"b;\\\n#c\"\nd = e\n", "a = \"b;#c\"\nd = e\n"),
            ("a = b # c \\\nd = e\n", "a = b # c \\\nd = e\n"),
            ("; c \\\nd = e\n", "; c \\\nd = e\n"),
            ("a = b\\\\\nd = e\n", "a = b\\\\\nd = e\n"),
            ("a = b\\", "a = b"),
        ] {
            assert_eq!(joined(text), expected);
        }
    }

    #[test]
    fn what_the_user_sets_for_programs_wins() {
        let given = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect()
        };
        let find = |vars: &[(OsString, OsString)], name: &str| {
            vars.iter().find(|(n, _)| n == name).map(|(_, value)| value.to_str().unwrap().to_owned())
        };
        let vars = environment(Path::new("/c"), &[]);
        assert_eq!(find(&vars, "GIT_CONFIG_COUNT").unwrap(), PROGRAMS.len().to_string());
        assert_eq!(find(&vars, "GIT_CONFIG_GLOBAL").as_deref(), Some("/c"));

        let theirs = given(&[
            ("GIT_CONFIG_COUNT", "2"),
            ("GIT_CONFIG_KEY_0", "GC.auto"),
            ("GIT_CONFIG_VALUE_0", "100"),
            ("GIT_CONFIG_KEY_1", "user.name"),
            ("GIT_CONFIG_VALUE_1", "Bot"),
            ("GIT_CONFIG_GLOBAL", "/mine"),
        ]);
        let vars = environment(Path::new("/c"), &theirs);
        assert_eq!(find(&vars, "GIT_CONFIG_COUNT").unwrap(), (2 + PROGRAMS.len() - 1).to_string());
        assert_eq!(find(&vars, "GIT_CONFIG_GLOBAL"), None);
        assert_eq!(find(&vars, "GIT_CONFIG_KEY_0"), None);
        assert_eq!(find(&vars, "GIT_CONFIG_KEY_2").as_deref(), Some("maintenance.auto"));
    }
}
