//! Regressions at the boundary between the graph, its report and the working tree.

use super::*;

const REPORT: &str = ".planning/codebase/KG_REPORT.md";

fn stamp(path: &Path, time: SystemTime) {
    File::open(path).unwrap().set_modified(time).unwrap();
}

#[test]
fn a_new_report_cannot_hide_a_changed_source_or_prevent_reading_the_current_config() {
    for name in ["a.ts", "tsconfig.json"] {
        let dir = settled(&[("a.ts", TARGET)], &[("tsconfig.json", "{}")]);
        let root = dir.path();
        let (warm, _) = host(root, WORKER);
        let before = call_in(&warm, 60).unwrap();
        fs::write(root.join(name), if name == "a.ts" { "export const x = 1" } else { "{ }" }).unwrap();
        fs::write(root.join(REPORT), "# regenerated").unwrap();
        stamp(&root.join(REPORT), later(60));
        let (cold, _) = host(root, WORKER);
        for reader in [warm, cold] {
            if name == "a.ts" {
                stale(call_in(&reader, 60), name);
            } else {
                assert_eq!(call_in(&reader, 60).unwrap(), before);
            }
        }
    }
}

#[test]
fn publishing_an_output_after_both_file_times_does_not_age_the_graph() {
    let dir = settled(&[("a.ts", TARGET)], &[]);
    let root = dir.path();
    let graph = root.join(DEFAULT_CODE_GRAPH);
    let output = graph.parent().unwrap();
    let written = graph.metadata().unwrap().modified().unwrap();
    let temporary = output.join(".kg.tmp");
    fs::write(&temporary, "# report").unwrap();
    stamp(&temporary, written);
    fs::rename(temporary, root.join(REPORT)).unwrap();
    let (reader, _) = host(root, WORKER);
    assert_eq!(status_of(&call_in(&reader, 60).unwrap(), "a.ts:value"), "unreferenced");
    // The report itself may be edited again without a directory operation.
    thread::sleep(Duration::from_millis(30));
    fs::write(root.join(REPORT), "# updated report").unwrap();
    call_in(&reader, 60).unwrap();
    // A directory metadata change alone tells us nothing about the inputs.
    stamp(output, written);
    assert_eq!(status_of(&call_in(&reader, 60).unwrap(), "a.ts:value"), "unreferenced");
}

#[test]
fn replacing_the_report_cannot_cover_a_missing_base_it_was_published_beside() {
    let base = ".planning/codebase/base.json";
    let dir = ios_project(&[
        ("tsconfig.json", r#"{"extends":"./.planning/codebase/base.json"}"#),
        (base, &suffixes(r#"[".ios", ""]"#)),
    ]);
    let root = dir.path();
    let (warm, _) = host(root, WORKER);
    call_in(&warm, 60).unwrap();
    fs::remove_file(root.join(base)).unwrap();
    fs::write(root.join(REPORT), "# regenerated").unwrap();
    let (cold, _) = host(root, WORKER);
    for reader in [warm, cold] {
        assert_eq!(status_of(&call_in(&reader, 60).unwrap(), "button.ts:value"), "used");
    }
}

#[test]
fn the_walk_still_checks_sources_beside_the_graph() {
    let dir = project(&owned(&[("a.ts", TARGET), (".planning/codebase/old.ts", TARGET)]));
    let root = dir.path();
    let git = std::process::Command::new("git").args(["init", "-q"]).current_dir(root).status();
    assert!(git.unwrap().success());
    settle_graph(root);
    let (reader, _) = host(root, WORKER);
    fs::write(root.join(".planning/codebase/log.txt"), "finished").unwrap();
    call_in(&reader, 60).unwrap();
    fs::write(root.join(".planning/codebase/new.ts"), importing("../../a")).unwrap();
    stale(call_in(&reader, 60), "new source beside graph");
    fs::remove_file(root.join(".planning/codebase/new.ts")).unwrap();
    fs::remove_file(root.join(".planning/codebase/old.ts")).unwrap();
    stale(call_in(&reader, 60), "missing source beside graph");
}

#[test]
fn a_force_added_importer_hidden_by_gitignore_needs_a_new_graph() {
    for separate in [false, true] {
        let dir = project(&owned(&[("a.ts", TARGET)]));
        let root = dir.path();
        let git_dir = tempfile::tempdir().unwrap();
        if separate {
            git(root, &["init", "-q", "--separate-git-dir", git_dir.path().to_str().unwrap()]);
        } else {
            git(root, &["init", "-q"]);
        }
        fs::write(root.join(".gitignore"), "use.ts\n").unwrap();
        fs::write(root.join("use.ts"), importing("./a")).unwrap();
        git(root, &["add", "a.ts"]);
        settle_graph(root);
        let (warm, _) = host(root, WORKER);
        assert_eq!(status_of(&call_in(&warm, 60).unwrap(), "a.ts:value"), "unreferenced");
        git(root, &["add", "-f", "use.ts"]);
        let (cold, _) = host(root, WORKER);
        for reader in [&warm, &cold] {
            // The walk does not read the Git index. A force-add is invisible until kg indexes it.
            assert_eq!(status_of(&call_in(reader, 60).unwrap(), "a.ts:value"), "unreferenced");
            let result = call_fn(reader, "code.importers", json!({"file":"a.ts"})).unwrap();
            assert_eq!(result["importers"], json!([]));
        }
        let rebuilt = project(&owned(&[("a.ts", TARGET), ("use.ts", &importing("./a"))]));
        fs::copy(rebuilt.path().join(DEFAULT_CODE_GRAPH), root.join(DEFAULT_CODE_GRAPH)).unwrap();
        assert_eq!(status_of(&call_in(&warm, 60).unwrap(), "a.ts:value"), "used");
    }
}

#[test]
fn discovery_lists_the_config_limit_code_and_the_default_prefix_keeps_the_verification_tools() {
    let dir = project(&owned(&[("a.ts", TARGET)]));
    let config = Config::default();
    let catalog = catalog_with_code(dir.path(), &config).unwrap();
    let api = catalog.api(&[json!("code")]).unwrap();
    assert!(api.contains("config_chain_too_large"), "{api}");
    let declarations = catalog.declarations(config.budget.declaration_tokens);
    let exports = declarations.split_once("exports(args").unwrap().0.rsplit_once("/**").unwrap().1;
    assert!(exports.contains("fs.read") && exports.contains("exec"), "{exports}");
}

#[test]
fn the_default_prompt_declares_every_function_with_a_code_graph_and_with_listed_hosts() {
    let dir = project(&owned(&[("a.ts", TARGET)]));
    let mut config = Config::default();
    config.allow.net = vec![ader_config::NetRule::parse("docs.rs").unwrap()];
    let catalog = catalog_with_code(dir.path(), &config).unwrap().for_config(&config).unwrap();
    let declarations = catalog.declarations(config.budget.declaration_tokens);
    for entry in catalog.entries() {
        assert!(
            declarations.contains(&format!(" {}(args", entry.member())),
            "{} is not declared",
            entry.id()
        );
    }
}

fn git(root: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "-c", "commit.gpgSign=false"])
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

fn build(root: &Path) {
    let output = std::process::Command::new("draht-tools")
        .env("DRAHT_GRAPH_ENGINE", "js")
        .args(["kg", "build", "--quiet"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

fn answers(reader: &ToolHost, file: &str) -> [Value; 3] {
    [
        call_fn(reader, "code.exports", json!({"file": file})).unwrap(),
        call_fn(reader, "code.references", json!({"symbol": format!("{file}:value")})).unwrap(),
        call_fn(reader, "code.importers", json!({"file": file})).unwrap(),
    ]
}

fn working_day(make_graph: fn(&Path)) {
    let dir = project(&owned(&[("src/a.ts", TARGET), ("src/use.ts", &importing("./a"))]));
    let root = dir.path();
    let source = root.join("src/a.ts");
    git(root, &["init", "-q", "-b", "start"]);
    fs::write(root.join("notes.md"), "notes").unwrap();
    git(root, &["add", "src", "notes.md"]);
    git(root, &["commit", "-qm", "start"]);
    make_graph(root);
    // The CLI makes .ader at startup, after kg has finished.
    assert!(!root.join(".ader").exists());
    fs::create_dir(root.join(".ader")).unwrap();
    let (warm, _) = host(root, WORKER);
    let expected = answers(&warm, "src/a.ts");
    assert_eq!(status_of(&expected[0], "src/a.ts:value"), "used");
    assert_eq!(expected[2]["importers"][0]["file"], "src/use.ts");
    let check = |step: &str| {
        assert_eq!(answers(&warm, "src/a.ts"), expected, "warm {step}");
        assert_eq!(answers(&host(root, WORKER).0, "src/a.ts"), expected, "cold {step}");
    };
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "graph"]);
    check("commit");
    git(root, &["checkout", "-qb", "other"]);
    fs::write(&source, "export const value = 2\n").unwrap();
    git(root, &["commit", "-qam", "other"]);
    git(root, &["checkout", "-q", "start"]);
    check("back on start");
    fs::write(root.join("notes.md"), "more").unwrap();
    git(root, &["add", "notes.md"]);
    check("git add");
    let temporary = root.join("src/.a.tmp");
    fs::write(&temporary, TARGET).unwrap();
    check("temporary file");
    fs::rename(temporary, &source).unwrap();
    check("editor save");
    fs::create_dir(root.join("dist")).unwrap();
    fs::write(root.join("src/build.log"), "done").unwrap();
    check("unrelated directory and log");
    stamp(&source, SystemTime::now());
    check("touch");
    git(root, &["checkout", "-q", "other"]);
    git(root, &["checkout", "-q", "-"]);
    check("round trip to another branch");
    fs::write(&source, "export const value = 2\n").unwrap();
    stale(call_in(&warm, 60), "changed source");
    stale(call_in(&host(root, WORKER).0, 60), "changed source, cold");
    git(root, &["stash", "push", "-q", "--", "src/a.ts"]);
    check("restored by stash");
    git(root, &["stash", "pop", "-q"]);
    stale(call_in(&warm, 60), "restored edit");
}

fn stamp_graph(root: &Path) {
    stamp(&root.join(DEFAULT_CODE_GRAPH), SystemTime::now());
}

#[test]
fn everyday_git_and_editor_operations_keep_answering_without_a_rebuild() {
    working_day(stamp_graph);
}

fn check_config_changes(make_graph: fn(&Path)) {
    use std::os::unix::fs::symlink;
    let ios = suffixes(r#"[".ios", ""]"#);
    let web = suffixes(r#"[".web", ""]"#);
    for change in ["edit", "delete", "replace", "retarget", "base", "manifest"] {
        let manifest = change == "manifest";
        let target = if manifest { "dist.ts" } else { "button.ios.ts" };
        let spec = if manifest { "./dist" } else { "./button" };
        let caller = format!("import '{spec}'\n");
        let dir = project(&owned(&[(target, TARGET), ("button.ts", TARGET), ("caller.ts", &caller)]));
        let root = dir.path();
        let config = root.join("tsconfig.json");
        fs::write(root.join("ios.json"), &ios).unwrap();
        fs::write(root.join("web.json"), &web).unwrap();
        match change {
            "retarget" => symlink("ios.json", &config).unwrap(),
            "base" => fs::write(&config, r#"{"extends":"./ios"}"#).unwrap(),
            "manifest" => fs::create_dir(root.join("dist")).unwrap(),
            _ => fs::write(&config, &ios).unwrap(),
        }
        make_graph(root);
        let (warm, _) = host(root, WORKER);
        let before = answers(&warm, target);
        match change {
            "edit" => rewrite_in_place(&config, &web),
            "delete" => fs::remove_file(config).unwrap(),
            "replace" | "retarget" => {
                fs::remove_file(&config).unwrap();
                symlink("web.json", config).unwrap();
            }
            "base" => fs::remove_file(root.join("ios.json")).unwrap(),
            "manifest" => fs::write(root.join("dist/package.json"), "{}").unwrap(),
            _ => unreachable!(),
        }
        let current = answers(&warm, target);
        let symbol = format!("{target}:value");
        let (old, new) = if manifest { ("unreferenced", "uncertain") } else { ("uncertain", "unreferenced") };
        assert_eq!(status_of(&before[0], &symbol), old, "{change}: {before:?}");
        assert_eq!(status_of(&current[0], &symbol), new, "{change}: {current:?}");
        assert_eq!(current, answers(&host(root, WORKER).0, target), "{change}, cold");
        make_graph(root);
        assert_eq!(current, answers(&host(root, WORKER).0, target), "{change}, rebuilt");
    }
}

#[test]
fn configuration_changes_match_a_cold_index_and_a_rebuild() {
    check_config_changes(stamp_graph);
}

#[test]
#[ignore = "needs draht-tools on PATH"]
fn working_day_and_configuration_changes_with_real_graphs() {
    working_day(build);
    check_config_changes(build);
}

#[test]
fn replacing_a_linked_source_with_different_bytes_is_stale() {
    use std::os::unix::fs::symlink;
    let dir = project(&owned(&[("a.ts", TARGET), ("use.ts", &importing("./a"))]));
    let root = dir.path();
    fs::rename(root.join("use.ts"), root.join("first")).unwrap();
    fs::write(root.join("other"), importing("./b")).unwrap();
    let old = SystemTime::now() - Duration::from_secs(60);
    stamp(&root.join("first"), old);
    stamp(&root.join("other"), old);
    symlink("first", root.join("use.ts")).unwrap();
    settle_graph(root);
    let (warm, _) = host(root, WORKER);
    assert_eq!(status_of(&call_in(&warm, 60).unwrap(), "a.ts:value"), "used");
    fs::remove_file(root.join("use.ts")).unwrap();
    symlink("other", root.join("use.ts")).unwrap();
    stale(call_in(&warm, 60), "swapped link");
    stale(call_in(&host(root, WORKER).0, 60), "swapped link, cold");
}

#[test]
fn an_intermediate_source_link_can_change_before_the_first_visit() {
    use std::os::unix::fs::symlink;
    let dir = project(&owned(&[("a.ts", TARGET), ("use.ts", &importing("./a"))]));
    let root = dir.path();
    fs::rename(root.join("use.ts"), root.join("first")).unwrap();
    fs::write(root.join("other"), importing("./b")).unwrap();
    symlink("first", root.join("pick")).unwrap();
    symlink("pick", root.join("use.ts")).unwrap();
    settle_graph(root);
    symlink("other", root.join("next")).unwrap();
    fs::rename(root.join("next"), root.join("pick")).unwrap();
    stale(call_in(&host(root, WORKER).0, 60), "changed intermediate link, no previous seal");
}
