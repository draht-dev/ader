//! `[project."<path>"]` in the global file, and what `ader trust` puts there.

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

use ader_config::{ask, Config, ConfigError, GitAccess, SandboxBackend};

struct Machine {
    dir: tempfile::TempDir,
}

impl Machine {
    fn new() -> Self {
        let m = Self { dir: tempfile::tempdir().unwrap() };
        fs::create_dir_all(m.at("app")).unwrap();
        m
    }

    fn at(&self, path: &str) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join(path)
    }

    fn put(&self, path: &str, text: &str) {
        fs::create_dir_all(self.at(path).parent().unwrap()).unwrap();
        fs::write(self.at(path), text).unwrap();
    }

    /// `{app}` in `text` is the path of the project.
    fn global(&self, text: &str) {
        self.put("home/ader.toml", &text.replace("{app}", self.at("app").to_str().unwrap()));
    }

    fn load(&self, project: &str) -> Result<Config, ConfigError> {
        Config::load_layered(Some(&self.at("home/ader.toml")), &self.at(project))
    }

    fn exec(&self, project: &str) -> Vec<String> {
        self.load(project).unwrap().allow.exec
    }

    /// What `git worktree add` makes: a checkout of the repository in `app`.
    fn worktree(&self, path: &str) {
        let own = self.at("app/.git/worktrees").join(path);
        fs::create_dir_all(&own).unwrap();
        fs::create_dir_all(self.at(path)).unwrap();
        fs::write(own.join("commondir"), "../..\n").unwrap();
        fs::write(own.join("gitdir"), format!("{}\n", self.at(path).join(".git").display())).unwrap();
        self.put(&format!("{path}/.git"), &format!("gitdir: {}\n", own.display()));
    }
}

const EXEC: &str = "[allow]\nexec = [\"cargo\", \"git\"]\n";

#[test]
fn a_section_replaces_values_for_its_project_and_the_project_may_only_narrow_them() {
    let m = Machine::new();
    fs::create_dir(m.at("other")).unwrap();
    // It counts wherever it is in the file.
    m.global(
        "[project.\"{app}\"]\nallow.exec = [\"cargo\", \"git\"]\nallow.env_files = true\nbudget.tokens = 500\n\
         hooks.deny = [\"**/b\"]\n[project.\"{app}\".sandbox]\ngit = \"commit\"\n\
         [allow]\nexec = [\"rg\"]\nread = [\"src\"]\n[budget]\ntokens = 100\n[hooks]\ndeny = [\"**/a\"]\n",
    );
    let here = m.load("app").unwrap();
    assert_eq!((here.allow.exec, here.allow.read), (vec!["cargo".into(), "git".into()], vec!["src".into()]));
    assert_eq!((here.budget.tokens, here.allow.env_files, here.sandbox.git), (500, true, GitAccess::Commit));
    let denied: Vec<String> = here.hooks.deny.iter().map(ToString::to_string).collect();
    assert_eq!(denied, ["**/a", "**/b"], "what is denied everywhere stays denied");
    let other = m.load("other").unwrap();
    assert_eq!((other.allow.exec, other.budget.tokens), (vec!["rg".to_owned()], 100));
    assert!(!other.allow.env_files && other.hooks.deny.len() == 1);

    m.put("app/ader.toml", "[allow]\nexec = [\"git\"]\n");
    assert_eq!(m.exec("app"), ["git"]);
    m.put("app/ader.toml", "[allow]\nexec = [\"git\", \"rg\"]\n");
    let e = m.load("app").unwrap_err();
    assert!(e.loosens && e.message.contains("home/ader.toml:2") && e.message.contains("ader trust"), "{e}");
}

#[test]
fn a_project_cannot_start_programs_or_leave_the_sandbox_without_the_user() {
    let m = Machine::new();
    for (text, field) in [
        (EXEC, "allow.exec"),
        ("[sandbox]\nbackend = \"off\"\n", "sandbox.backend"),
        ("[project.x]\n", "project"),
    ] {
        m.put("app/ader.toml", text);
        for error in [m.load("app").unwrap_err(), Config::load(&m.at("app")).unwrap_err()] {
            assert!(error.loosens && error.field.as_deref() == Some(field), "{text}: {error}");
        }
    }
    m.put("app/ader.toml", "[allow]\nexec = []\n[sandbox]\nbackend = \"landlock\"\n");
    m.load("app").unwrap();
}

#[test]
fn a_section_holds_for_every_worktree_and_folder_by_folder() {
    let m = Machine::new();
    m.put("app/.git/HEAD", "ref: refs/heads/main\n");
    m.worktree("tree");
    for dir in ["app/sub", "tree/sub"] {
        fs::create_dir(m.at(dir)).unwrap();
    }
    m.global("[project.\"{app}\"]\nallow.exec = [\"git\"]\n");
    assert_eq!((m.exec("app"), m.exec("tree")), (vec!["git".to_owned()], vec!["git".to_owned()]));
    assert!(m.exec("app/sub").is_empty() && m.exec("tree/sub").is_empty());
    m.global("[project.\"{app}/sub\"]\nallow.exec = [\"rg\"]\n");
    assert_eq!((m.exec("app/sub"), m.exec("tree/sub")), (vec!["rg".to_owned()], vec!["rg".to_owned()]));
    assert!(m.exec("tree").is_empty());
    // The user can name any of them, also through a link.
    symlink(m.at("tree"), m.at("link")).unwrap();
    for name in ["tree", "link"] {
        m.global(&format!("[project.{:?}]\nallow.exec = [\"git\"]\n", m.at(name)));
        assert_eq!(m.exec("app"), ["git"], "{name}");
    }
    m.global(&format!("[project.\"{{app}}\"]\n[project.{:?}]\n", m.at("tree")));
    let e = m.load("app").unwrap_err();
    assert!(!e.loosens && e.line == Some(2) && e.message.contains("same project"), "{e}");
}

/// Everything in `evil` came with an archive: it can name the trusted repository, but that one does not name it.
#[test]
fn a_folder_cannot_pass_itself_off_as_a_worktree_of_another_repository() {
    let m = Machine::new();
    m.put("app/.git/HEAD", "ref: refs/heads/main\n");
    m.worktree("tree");
    m.global("[project.\"{app}\"]\nallow.exec = [\"git\"]\n");
    let git = m.at("app/.git");
    let back = format!("{}\n", m.at("evil/.git").display());
    m.put("evil/fake/gitdir", &back);
    m.put("evil/fake/commondir", &format!("{}\n", git.display()));
    m.put("evil/worktrees/fake/gitdir", &back);
    m.put("evil/worktrees/fake/commondir", &format!("{}\n", git.display()));
    for own in
        ["fake".to_owned(), "worktrees/fake".to_owned(), git.join("worktrees/tree").display().to_string()]
    {
        m.put("evil/.git", &format!("gitdir: {own}\n"));
        assert!(m.exec("evil").is_empty(), "{own}");
    }
    fs::remove_file(m.at("evil/.git")).unwrap();
    for to in [git.clone(), m.at("tree/.git")] {
        symlink(&to, m.at("evil/.git")).unwrap();
        assert!(m.exec("evil").is_empty(), "a link to {}", to.display());
        fs::remove_file(m.at("evil/.git")).unwrap();
    }
}

#[test]
fn a_wrong_section_is_an_error_in_every_project() {
    let m = Machine::new();
    for (text, line, part) in [
        ("[project]\nx = 1\n", 2, "absolute path"),
        ("[project.\"app\"]\n", 1, "absolute path"),
        ("project = 1\n", 1, "[project.\"<path>\"]"),
        ("[project.\"/x\"]\nallow = 1\n", 2, "expected a table"),
        ("[project.\"/x\"]\nallow.exce = []\n", 2, "unknown key"),
        ("[project.\"/x\".mcp.docs]\ncommand = [\"a\"]\n", 1, "unknown section"),
        ("[project.\"/x\"]\nbudget.tokens = \"many\"\n", 2, "integer"),
    ] {
        m.global(text);
        let e = m.load("app").expect_err(text);
        assert_eq!((e.line, e.loosens), (Some(line), false), "{text}: {e}");
        assert!(e.path.ends_with("home/ader.toml") && e.message.contains(part), "{text}: {e}");
    }
}

fn answer(m: &Machine, project: &str) -> Result<ader_config::Trust, ConfigError> {
    ask(&m.at("home/ader.toml"), &m.at(project))
}

#[test]
fn trust_allows_what_the_project_asks_for_and_nothing_else_changes() {
    let m = Machine::new();
    m.put("app/.git/HEAD", "ref: refs/heads/main\n");
    m.worktree("tree");
    let all = "[allow]\nexec = [\"cargo\", \"git\"]\nnet = [\"docs.rs:443\"]\nenv_files = true\nread = [\"src\", \"docs\"]\n\
               write = [\"src\"]\n[sandbox]\nbackend = \"off\"\ngit = \"commit\"\n[budget]\ntokens = 50\n";
    m.put("tree/ader.toml", all);
    let before = "# mine\n[allow]\nread = [\"src\"] # not docs\n\n[budget]\ntokens = 100\n";
    m.global(before);
    let trust = answer(&m, "tree").unwrap();
    assert_eq!(trust.project, m.at("app"));
    let asked: Vec<(&str, String)> =
        trust.asks.iter().map(|ask| (ask.field.as_str(), ask.values.join(" "))).collect();
    for ask in [
        ("allow.read", "docs"),
        ("allow.exec", "cargo git"),
        ("allow.net", "docs.rs:443"),
        ("allow.env_files", "true"),
        ("sandbox.backend", "off"),
        ("sandbox.git", "commit"),
    ] {
        assert!(asked.contains(&(ask.0, ask.1.to_owned())), "{ask:?} in {asked:?}");
    }
    assert_eq!(asked.len(), 6);
    // Nothing is written before.
    let file = m.at("home/ader.toml");
    assert_eq!(fs::read_to_string(&file).unwrap(), before);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
    trust.save().unwrap();
    assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o640);
    let after = fs::read_to_string(&file).unwrap();
    assert_eq!(after, format!("{before}\n{}", trust.section));
    assert_eq!(fs::read_dir(m.at("home")).unwrap().count(), 1, "a temporary file stayed");

    let config = m.load("tree").unwrap();
    assert_eq!((config.allow.exec.len(), config.sandbox.backend), (2, SandboxBackend::Off));
    assert!(answer(&m, "tree").unwrap().asks.is_empty());
}

#[test]
fn trust_adds_to_a_section_and_keeps_what_another_branch_needs() {
    let m = Machine::new();
    m.global("[allow]\nexec = [\"rg\"]\n[project.\"{app}\"] # the app\nallow = { exec = [\"git\"] }\n");
    m.put("app/ader.toml", "[allow]\nexec = [\"cargo\", \"git\"]\n");
    let trust = answer(&m, "app").unwrap();
    assert_eq!(trust.asks[0].values, ["cargo"]);
    trust.save().unwrap();
    let text = fs::read_to_string(m.at("home/ader.toml")).unwrap();
    assert!(text.contains("# the app") && text.matches("project").count() == 1, "{text}");
    for programs in ["\"git\"", "\"cargo\", \"git\""] {
        m.put("app/ader.toml", &format!("[allow]\nexec = [{programs}]\n"));
        m.load("app").unwrap();
    }
    // Without a section the programs of all projects stay, too.
    fs::create_dir(m.at("other")).unwrap();
    m.put("other/ader.toml", "[allow]\nexec = [\"make\"]\n");
    answer(&m, "other").unwrap().save().unwrap();
    m.put("other/ader.toml", "");
    assert_eq!(m.exec("other"), ["rg", "make"]);
}

#[test]
fn trust_starts_a_file_for_a_new_user_and_does_not_write_over_a_change() {
    let m = Machine::new();
    m.put("app/ader.toml", EXEC);
    let (first, second) = (answer(&m, "app").unwrap(), answer(&m, "app").unwrap());
    first.save().unwrap();
    assert_eq!(fs::metadata(m.at("home/ader.toml")).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::metadata(m.at("home")).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(m.exec("app"), ["cargo", "git"]);
    let e = second.save().unwrap_err();
    assert!(e.to_string().contains("changed in the meantime"), "{e}");
    assert_eq!(fs::read_to_string(m.at("home/ader.toml")).unwrap(), first.section);
}

/// Limits and keys of the global file only are for the user to change by hand.
#[test]
fn trust_does_not_solve_other_errors() {
    let m = Machine::new();
    m.global("[budget]\ntokens = 100\n");
    for (text, field) in [
        ("[budget]\ntokens = 200\n[allow]\nexec = [\"git\"]\n", "budget.tokens"),
        ("[sandbox]\nread = [\"/etc\"]\n", "sandbox.read"),
        ("[project.\"/x\"]\n", "project"),
        ("[allow]\nexec = 5\n", "allow.exec"),
    ] {
        m.put("app/ader.toml", text);
        let e = answer(&m, "app").expect_err(text);
        assert_eq!(e.field.as_deref(), Some(field), "{e}");
    }
    assert!(answer(&m, Path::new("home").to_str().unwrap()).is_ok_and(|trust| trust.asks.is_empty()));
}

#[test]
fn trust_keeps_the_form_of_the_file() {
    let m = Machine::new();
    m.put("app/ader.toml", "[allow]\nexec = [\"git\", \"cargo\", \"make\"]\nread = [\"src\", \"docs\"]\n");
    let cases = [
        (
            "# programs\nexec = [\n  # always\n  \"git\", # commits\n] # end\n",
            "# programs\nexec = [\n  # always\n  \"git\", # commits\n  \"cargo\",\n  \"make\",\n] # end\n",
        ),
        (
            "exec = [\n  \"git\" # commits\n]\n",
            "exec = [\n  \"git\", # commits\n  \"cargo\",\n  \"make\"\n]\n",
        ),
        (
            "exec = [\n    # none\n]\n",
            "exec = [\n    # none\n    \"git\",\n    \"cargo\",\n    \"make\"\n]\n",
        ),
        ("exec = [\"git\"] # end\n", "exec = [\"git\", \"cargo\", \"make\"] # end\n"),
        ("exec = []\n", "exec = [\"git\", \"cargo\", \"make\"]\n"),
    ];
    for (before, after) in cases {
        let text =
            |list: &str| format!("[project.\"{{app}}\".allow]\n{list}# next\nread = [\"src\", \"docs\"]\n");
        for windows in [false, true] {
            let ends =
                |text: String| if windows { format!("\u{feff}{}", text.replace('\n', "\r\n")) } else { text };
            m.global(&ends(text(before)));
            answer(&m, "app").unwrap().save().unwrap();
            let app = m.at("app");
            let expected = ends(text(after)).replace("{app}", app.to_str().unwrap());
            assert_eq!(fs::read_to_string(m.at("home/ader.toml")).unwrap(), expected);
            m.load("app").unwrap();
        }
    }
    m.global("[project.\"{app}\"]\n# the sandbox\nsandbox.git = \"read\" # for now\n");
    m.put("app/ader.toml", "[sandbox]\ngit = \"commit\"\n");
    answer(&m, "app").unwrap().save().unwrap();
    let text = fs::read_to_string(m.at("home/ader.toml")).unwrap();
    assert!(text.ends_with("# the sandbox\nsandbox.git = \"commit\" # for now\n"), "{text}");
}

#[test]
fn trust_asks_only_for_what_is_not_covered() {
    let m = Machine::new();
    m.global("[allow]\nread = [\"src\"]\nnet = [\"*.example.com\"]\n");
    m.put(
        "app/ader.toml",
        "[allow]\nread = [\"src/math\", \"docs\"]\nnet = [\"a.example.com\", \"docs.rs\"]\n",
    );
    let trust = answer(&m, "app").unwrap();
    let values: Vec<String> = trust.asks.iter().map(|ask| ask.values.join(" ")).collect();
    assert_eq!(values, ["docs", "docs.rs"]);
    trust.save().unwrap();
    m.load("app").unwrap();
}

#[test]
fn trust_writes_nothing_that_ader_could_not_use() {
    let m = Machine::new();
    m.put("app/ader.toml", EXEC);
    let full = format!("#{}\n", "x".repeat(1024 * 1024 - 10));
    m.global(&full);
    let e = answer(&m, "app").unwrap_err();
    assert!(!e.loosens && e.to_string().contains("larger than 1 MiB"), "{e}");
    // Another name would keep the old text.
    m.global("# mine\n");
    fs::hard_link(m.at("home/ader.toml"), m.at("home/other")).unwrap();
    let e = answer(&m, "app").unwrap().save().unwrap_err();
    assert!(e.to_string().contains("hard link"), "{e}");
    assert_eq!(fs::read_to_string(m.at("home/ader.toml")).unwrap(), "# mine\n");
}

#[test]
fn an_error_after_a_wish_names_the_line_in_the_file_as_it_is() {
    let m = Machine::new();
    m.global("[project.\"{app}\"]\nallow.read = [\"src\"]\n[budget]\ntokens = 100\n");
    m.put("app/ader.toml", "[allow]\nexec = [\"git\"]\n[budget]\ntokens = 200\n");
    let e = answer(&m, "app").unwrap_err();
    assert!(e.field.as_deref() == Some("budget.tokens") && e.message.contains("ader.toml:4)"), "{e}");
}
