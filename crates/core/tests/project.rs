//! `AGENTS.md` and project skills in the prompt prefix.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use ader_config::Config;
use ader_core::{Prefix, ProjectContext, MAX_INSTRUCTIONS_BYTES};
use ader_tools::SanitizedCatalog;
use tempfile::TempDir;

fn write(root: &Path, file: &str, text: impl AsRef<[u8]>) {
    let path = root.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn skill(root: &Path, dir: &str, name: &str, description: &str) {
    write(
        root,
        &format!("{dir}/SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\nBODY of {name}\n"),
    );
}

fn load(root: &Path) -> (ProjectContext, Vec<String>) {
    ProjectContext::load(root, &Config::default()).unwrap()
}

fn prefix(root: &Path) -> Prefix {
    let config = Config::default();
    Prefix::with_project(&config, &SanitizedCatalog::builtin(), &load(root).0.prompt_section())
}

fn names(project: &ProjectContext) -> Vec<&str> {
    project.skills().iter().map(|s| s.name.as_str()).collect()
}

#[test]
fn without_agents_md_and_skills_the_prefix_is_what_it_was() {
    let dir = TempDir::new().unwrap();
    assert_eq!(prefix(dir.path()), Prefix::new(&Config::default()));
    // Neither does an empty file or an empty directory add anything.
    write(dir.path(), "AGENTS.md", "\n");
    fs::create_dir_all(dir.path().join(".agents/skills/empty")).unwrap();
    assert_eq!(prefix(dir.path()), Prefix::new(&Config::default()));
}

#[test]
fn agents_md_is_in_the_config_part_whole() {
    let dir = TempDir::new().unwrap();
    // The largest file that is allowed, with characters of several bytes and its own line ends.
    let mut text = "Regeln für ader:\r\n\t– keine Tabs\n".to_owned();
    text.push_str(&"x".repeat(MAX_INSTRUCTIONS_BYTES - text.len()));
    write(dir.path(), "AGENTS.md", &text);
    let (with, without) = (prefix(dir.path()), Prefix::new(&Config::default()));
    assert_eq!((&with.tool, &with.system[0]), (&without.tool, &without.system[0]));
    assert!(with.system[1].text.starts_with(&without.system[1].text));
    assert!(with.system[1].text.contains(&text));
    assert_ne!(with.hash, without.hash);
    assert_eq!(prefix(dir.path()).hash, with.hash);
}

#[test]
fn an_agents_md_that_cannot_be_used_whole_is_an_error() {
    let refused = |root: &Path| ProjectContext::load(root, &Config::default()).unwrap_err();
    let dir = TempDir::new().unwrap();
    write(dir.path(), "AGENTS.md", "x".repeat(MAX_INSTRUCTIONS_BYTES + 1));
    assert!(refused(dir.path()).starts_with("AGENTS.md: is larger than 64 KiB"));
    write(dir.path(), "AGENTS.md", b"caf\xe9");
    refused(dir.path());

    let outside = TempDir::new().unwrap();
    write(outside.path(), "secret", "PRIVATE");
    for target in
        [outside.path().join("secret"), outside.path().join("nothing"), "/dev/zero".into(), ".".into()]
    {
        let dir = TempDir::new().unwrap();
        symlink(&target, dir.path().join("AGENTS.md")).unwrap();
        assert!(!refused(dir.path()).contains("PRIVATE"), "{target:?}");
    }
}

#[test]
fn agents_md_may_be_a_link_inside_the_project() {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "docs/agents.md", "Linked rules");
    symlink("docs/agents.md", dir.path().join("AGENTS.md")).unwrap();
    assert!(prefix(dir.path()).system[1].text.contains("Linked rules"));
}

#[test]
fn skills_are_listed_by_name_with_their_file_and_without_their_body() {
    let dir = TempDir::new().unwrap();
    skill(dir.path(), ".agents/skills/zeta", "zeta", "Last. Use at the end");
    skill(dir.path(), ".draht/skills/group/mid", "mid", "In the middle");
    skill(dir.path(), ".agents/skills/alpha", "alpha", "First");
    let (project, notices) = load(dir.path());
    assert_eq!(notices, [] as [&str; 0]);
    assert_eq!(names(&project), ["alpha", "mid", "zeta"]);
    let text = &prefix(dir.path()).system[1].text;
    assert!(text.contains("- mid: In the middle (file: .draht/skills/group/mid/SKILL.md)\n"), "{text}");
    assert!(!text.contains("BODY"), "{text}");
}

#[test]
fn an_unusable_skill_is_left_out_with_a_notice_and_the_others_stay() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    skill(root, ".agents/skills/good", "good", "Works");
    skill(root, ".agents/skills/Upper", "Upper", "Bad name");
    skill(root, ".agents/skills/long", "long", &"x".repeat(1025));
    skill(root, ".agents/skills/yaml", "yaml", "Use when: always");
    write(root, ".agents/skills/none/SKILL.md", "---\nname: none\n---\n");
    write(root, ".agents/skills/plain/SKILL.md", "# No frontmatter\n");
    write(root, ".agents/skills/bytes/SKILL.md", b"---\ndescription: caf\xe9\n---\n");
    let (project, notices) = load(root);
    assert_eq!(names(&project), ["good"]);
    for dir in ["Upper", "long", "yaml", "none", "plain", "bytes"] {
        let about = notices.iter().filter(|n| n.contains(&format!("/{dir}/SKILL.md"))).count();
        assert_eq!(about, 1, "{dir}: {notices:?}");
    }
    assert_eq!(notices.len(), 6);
}

#[test]
fn links_out_of_the_project_are_not_followed_and_links_inside_are() {
    let outside = TempDir::new().unwrap();
    skill(outside.path(), "evil", "evil", "From elsewhere");
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    skill(root, "tools/inside", "inside", "In the project");
    fs::create_dir_all(root.join(".agents/skills/file")).unwrap();
    symlink(outside.path().join("evil"), root.join(".agents/skills/evil")).unwrap();
    symlink(outside.path().join("evil/SKILL.md"), root.join(".agents/skills/file/SKILL.md")).unwrap();
    symlink("../../tools/inside", root.join(".agents/skills/inside")).unwrap();
    // A circle ends, and what was already found is not reported twice.
    symlink("../skills", root.join(".agents/skills/loop")).unwrap();
    fs::create_dir_all(root.join(".draht")).unwrap();
    symlink(outside.path(), root.join(".draht/skills")).unwrap();
    let (project, notices) = load(root);
    assert_eq!(names(&project), ["inside"]);
    assert_eq!(notices.len(), 3, "{notices:?}");
    assert!(notices.iter().all(|n| n.contains("leads out of the project")), "{notices:?}");
}

#[test]
fn of_two_skills_with_one_name_the_first_location_wins() {
    let dir = TempDir::new().unwrap();
    skill(dir.path(), ".agents/skills/same", "same", "Second");
    skill(dir.path(), ".draht/skills/same", "same", "First");
    let (project, notices) = load(dir.path());
    assert_eq!(project.skills()[0].description, "First");
    assert_eq!((project.skills().len(), notices.len()), (1, 1));
}

#[test]
fn a_skill_scripts_may_not_read_and_a_hidden_one_are_not_offered() {
    let dir = TempDir::new().unwrap();
    skill(dir.path(), ".agents/skills/a", "a", "Text");
    write(
        dir.path(),
        ".agents/skills/b/SKILL.md",
        "---\nname: b\ndescription: x\ndisable-model-invocation: true\n---\n",
    );
    let mut config = Config::default();
    config.allow.read = vec!["src".into()];
    let (project, notices) = ProjectContext::load(dir.path(), &config).unwrap();
    assert_eq!((project.skills().len(), notices.len()), (0, 1));
    assert!(notices[0].contains("allow.read"), "{notices:?}");
    config.allow.read = vec![".agents".into()];
    assert_eq!(names(&ProjectContext::load(dir.path(), &config).unwrap().0), ["a"]);
}

#[test]
fn a_list_that_is_too_long_says_what_is_missing() {
    let dir = TempDir::new().unwrap();
    for i in 0..60 {
        let name = format!("skill-{i:02}");
        skill(dir.path(), &format!(".agents/skills/{name}"), &name, &"d".repeat(1000));
    }
    let (project, notices) = load(dir.path());
    let listed = project.skills().len();
    assert!((20..40).contains(&listed), "{listed}");
    assert_eq!(names(&project)[listed - 1], format!("skill-{:02}", listed - 1));
    let text = project.prompt_section();
    assert!(text.contains(&format!("{} more skills", 60 - listed)), "{text}");
    // One line for each, up to a limit, and a line that says there are more.
    assert!(notices.last().unwrap().contains("more notices"), "{notices:?}");
}
