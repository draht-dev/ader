//! Projects whose files belong to another group than the user's main one (draht-dev/ader#79). Under bubblewrap no program
//! can change those. Skipped where the user is in one group only, because nobody else can give a file away.

mod common;

use std::fs;
use std::os::unix::fs::{lchown, MetadataExt};
use std::path::Path;

use ader_config::SandboxBackend;
use ader_tools::ToolHost;
use common::{bwrap_problem, call, code, host, landlock_problem, sh, task, Fixture};
use serde_json::{json, Value};

/// The user's main group, and another one the user is in, each with its name. Asked of the system's own tools.
struct Groups {
    main: String,
    other: String,
    other_id: u32,
}

fn groups() -> Option<Groups> {
    let id = |flag: &str| {
        let out = std::process::Command::new("id").arg(flag).output().unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let main = id("-g");
    let Some(other) = id("-G").split(' ').find(|gid| **gid != main).map(str::to_owned) else {
        eprintln!("SKIPPED: the user is in one group only");
        return None;
    };
    // As ader shows them: a number where the system knows no name.
    let named = |gid: &str| {
        let file = fs::read_to_string("/etc/group").unwrap_or_default();
        let line = file.lines().find(|line| line.split(':').nth(2) == Some(gid)).map(str::to_owned);
        line.map_or(gid.to_owned(), |line| line.split(':').next().unwrap().to_owned())
    };
    Some(Groups { main: named(&main), other_id: other.parse().unwrap(), other: named(&other) })
}

/// Gives `path` and everything below it to the group.
fn give(path: &Path, group: u32) {
    lchown(path, None, Some(group)).unwrap();
    if path.is_dir() && !path.is_symlink() {
        for entry in fs::read_dir(path).unwrap() {
            give(&entry.unwrap().path(), group);
        }
    }
}

fn hint(result: &Value) -> &str {
    result["sandbox_hint"].as_str().unwrap_or_default()
}

fn auto(f: &Fixture) -> ToolHost {
    host(f.root(), SandboxBackend::Auto, |_| {})
}

#[test]
fn programs_change_a_project_of_another_group_and_the_user_learns_once_why_and_what_to_do() {
    let Some(g) = groups() else { return };
    if let Some(why) = landlock_problem() {
        eprintln!("SKIPPED landlock backend: {why}");
        return;
    }
    let f = Fixture::new();
    give(f.root(), g.other_id);
    let config = "[allow]\nexec = [\"sh\"]\n";
    fs::write(f.outside().join("ader.toml"), config).unwrap();
    let script = "const r = await tools.exec({ cmd: 'sh', args: ['-c', 'echo more >> src/a.txt'] }); \
                  if (r.code !== 0) throw new Error(r.stderr)";
    let out = task::run(f.root(), f.outside(), &[script, script], |_| {});
    assert!(out.status.success(), "{out:?}");
    assert_eq!(f.read("src/a.txt"), "source\nmore\nmore\n", "{out:?}");
    let told = task::events(&out, "warning");
    let told: Vec<&str> = told.iter().filter_map(|w| w["message"].as_str()).collect();
    let told: Vec<&&str> = told.iter().filter(|w| w.contains("Landlock")).collect();
    assert_eq!(told.len(), 1, "{told:?}");
    let mut ways = vec![format!("`chgrp -hR {} .`", g.main)];
    // `sg` takes no number.
    if g.other.parse::<u32>().is_err() {
        ways.push(format!("`sg {} -c ader`", g.other));
    }
    for part in ways.iter().chain([&g.main, &g.other]) {
        assert!(told[0].contains(part), "no {part} in {}", told[0]);
    }

    // `bwrap` refuses, for the same reason. It does not have to work here for that.
    let refused = host(f.root(), SandboxBackend::Bwrap, |_| {});
    let e = call(&refused, json!({"cmd": "sh", "args": ["-c", "echo ran > src/ran"]})).unwrap_err();
    assert_eq!((e.name.as_str(), &e.fields["rule"]), ("Violation", &json!("sandbox")), "{e:?}");
    let hint = e.fields["hint"].as_str().unwrap();
    assert!(e.message.contains(&g.main) && e.message.contains(&g.other), "{e:?}");
    assert!(ways.iter().all(|way| hint.contains(way)), "{e:?}");
    assert!(hint.contains("backend = \"auto\"") && !hint.contains("off"), "{e:?}");
    assert!(!f.root().join("src/ran").exists());

    // The folder is named if it is not the project.
    let narrow = host(f.root(), SandboxBackend::Bwrap, |c| c.allow.write = vec!["src".into()]);
    let e = call(&narrow, json!({"cmd": "sh", "args": ["-c", "true"]})).unwrap_err();
    assert!(e.message.contains("`src`"), "{e:?}");
    assert!(e.fields["hint"].as_str().unwrap().contains(&format!("`chgrp -hR {} src`", g.main)), "{e:?}");
}

#[test]
fn a_project_keeps_bubblewrap_if_most_of_it_can_be_changed_there() {
    if let Some(why) = bwrap_problem() {
        eprintln!("SKIPPED bwrap backend: {why}");
        return;
    }
    // Landlock cannot create a file in the root.
    let keeps = |f: &Fixture, what: &str| {
        let h = auto(f);
        let r = sh(&h, "echo x > new.txt && echo more >> notes.txt");
        assert_eq!(code(&r), 0, "{what}: {r}");
        assert_eq!(f.read("notes.txt"), "project file\nmore\n", "{what}");
        assert_eq!(h.sandbox_fallback(), None, "{what}");
    };
    keeps(&Fixture::new(), "a normal project");
    let Some(g) = groups() else { return };
    let folder = Fixture::new();
    lchown(folder.root(), None, Some(g.other_id)).unwrap();
    keeps(&folder, "only the root of another group");
    let nested = Fixture::new();
    give(&nested.root().join("target"), g.other_id);
    keeps(&nested, "one folder of another group");
    assert_eq!(
        fs::metadata(nested.root().join("target")).unwrap().gid(),
        g.other_id,
        "ader changes no group"
    );
    // No program can write in `.git`, whatever `allow.write` says.
    let listed = Fixture::new();
    give(&listed.root().join(".git"), g.other_id);
    let h = host(listed.root(), SandboxBackend::Bwrap, |c| c.allow.write = vec!["src".into(), ".git".into()]);
    let r = sh(&h, "echo more >> src/a.txt");
    assert_eq!((code(&r), listed.read("src/a.txt").as_str()), (0, "source\nmore\n"), "{r}");
}

#[test]
fn a_program_that_fails_at_a_single_file_of_another_group_gets_the_reason() {
    let Some(g) = groups() else { return };
    if let Some(why) = bwrap_problem() {
        eprintln!("SKIPPED bwrap backend: {why}");
        return;
    }
    let f = Fixture::new();
    give(&f.root().join("src/a.txt"), g.other_id);
    let h = auto(&f);
    let ways = [format!("`find . ! -group {}`", g.main), format!("`chgrp -h {} <file>`", g.main)];
    let r = sh(&h, "echo more >> src/a.txt");
    assert_ne!(code(&r), 0, "{r}");
    assert!(ways.iter().all(|way| hint(&r).contains(way)), "{r}");
    // What programs that bring their own words say: Node, and anything with musl.
    for text in [
        "Error: EOVERFLOW: value too large for defined data type, open 'a'",
        "sh: a: Value too large for data type",
    ] {
        let r = sh(&h, &format!("echo \"{text}\"; exit 1"));
        assert!(ways.iter().all(|way| hint(&r).contains(way)), "{text}: {r}");
    }
    assert_eq!(hint(&sh(&h, "echo EOVERFLOW")), "");
}
