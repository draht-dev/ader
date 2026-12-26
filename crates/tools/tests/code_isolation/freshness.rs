//! Regressions at the boundary between the graph, its report and the working tree.

use super::*;

const REPORT: &str = ".planning/codebase/KG_REPORT.md";

fn stamp(path: &Path, time: SystemTime) {
    File::open(path).unwrap().set_modified(time).unwrap();
}

#[test]
fn a_new_report_does_not_make_an_edited_source_or_config_fresh() {
    for name in ["a.ts", "tsconfig.json"] {
        let dir = settled(&[("a.ts", TARGET)], &[("tsconfig.json", "{}")]);
        let root = dir.path();
        let (warm, _) = host(root, WORKER);
        call_in(&warm, 60).unwrap();
        fs::write(root.join(name), if name == "a.ts" { "export const x = 1" } else { "{ }" }).unwrap();
        fs::write(root.join(REPORT), "# regenerated").unwrap();
        stamp(&root.join(REPORT), later(60));
        stale(call_in(&warm, 60), name);
        let (cold, _) = host(root, WORKER);
        stale(call_in(&cold, 60), name);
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
        stale(call_in(&reader, 60), "the base named by extends is gone");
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
fn a_force_added_importer_is_missing_even_when_the_ignore_rule_still_matches() {
    for separate in [false, true] {
        let dir = project(&owned(&[("a.ts", TARGET)]));
        let root = dir.path();
        let git_dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git").args(args).current_dir(root).status();
            assert!(status.unwrap().success());
        };
        if separate {
            git(&["init", "-q", "--separate-git-dir", git_dir.path().to_str().unwrap()]);
        } else {
            git(&["init", "-q"]);
        }
        fs::write(root.join(".gitignore"), "use.ts\n").unwrap();
        fs::write(root.join("use.ts"), importing("./a")).unwrap();
        git(&["add", "a.ts"]);
        settle_graph(root);
        let (warm, _) = host(root, WORKER);
        assert_eq!(status_of(&call_in(&warm, 60).unwrap(), "a.ts:value"), "unreferenced");
        git(&["add", "-f", "use.ts"]);
        let (cold, _) = host(root, WORKER);
        for reader in [warm, cold] {
            stale(call_in(&reader, 60), "newly tracked source");
            stale(call_fn(&reader, "code.importers", json!({"file":"a.ts"})), "new importer");
        }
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
