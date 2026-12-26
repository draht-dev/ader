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
