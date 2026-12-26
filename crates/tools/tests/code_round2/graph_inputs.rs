use super::*;
use std::os::unix::fs::PermissionsExt;

#[test]
fn an_edge_or_symbol_alone_names_a_required_source_on_the_first_call() {
    for (fixture, file) in [("one-id", "bench.worker.ts"), ("f8b", "foo_bar.ts")] {
        let dir = project(fixture);
        fs::remove_file(dir.path().join(file)).unwrap();
        let h = host(dir.path(), |_| {});
        let err = call(&h, "code.exports", json!({})).unwrap_err();
        assert_eq!(code_of(&err), "graph_stale");
        assert!(err.message.contains(file), "{err:?}");
    }
}

#[test]
fn removing_a_left_out_script_by_exec_invalidates_the_next_answer() {
    let dir = project("one-id");
    let h = host(dir.path(), |c| {
        c.sandbox.backend = ader_config::SandboxBackend::Off;
        c.allow.exec = vec!["rm".into()];
    });
    let args = json!({"file":"lib.ts"});
    assert_complete(&call(&h, "code.importers", args.clone()).unwrap());
    let removed = call(&h, "exec", json!({"cmd":"rm","args":["bench.worker.ts"]})).unwrap();
    assert_eq!(removed["code"], 0, "{removed}");
    let err = call(&h, "code.importers", args).unwrap_err();
    assert_eq!(code_of(&err), "graph_stale");
}

#[test]
fn an_ignored_file_named_by_an_edge_is_still_read_and_checked() {
    let dir = project("one-id");
    git(dir.path(), &["init", "-q"]);
    fs::write(dir.path().join(".gitignore"), "bench.worker.ts\n").unwrap();
    let h = host(dir.path(), |_| {});
    let result = exports(&h, "bench.worker.ts");
    assert_complete(&result);
    assert_eq!(result["exports"], json!([]));
    fs::write(dir.path().join("bench.worker.ts"), "export {}\n").unwrap();
    let err = call(&h, "code.exports", json!({})).unwrap_err();
    assert_eq!(code_of(&err), "graph_stale");
}

#[test]
fn losing_a_walk_only_script_between_calls_is_stale() {
    let dir = project("shared/names");
    let h = host(dir.path(), |_| {});
    assert_complete(&exports(&h, "client.ts"));
    fs::remove_file(dir.path().join("src/foo_bar.ts")).unwrap();
    let err = call(&h, "code.exports", json!({})).unwrap_err();
    assert_eq!(code_of(&err), "graph_stale");
}

#[test]
fn a_directory_the_walk_cannot_read_counts_without_its_name() {
    let dir = project("one-id");
    let hidden = dir.path().join("closed");
    fs::create_dir(&hidden).unwrap();
    fs::write(hidden.join("new.ts"), "import { idle } from '../lib'\nidle()\n").unwrap();
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&hidden).is_ok() {
        // A privileged process can read it.
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    let h = host(dir.path(), |_| {});
    let result = call(&h, "code.exports", json!({"file":"lib.ts"}));
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o700)).unwrap();
    let result = result.unwrap();
    assert_eq!(
        result["coverage"],
        json!({"complete":false,"reasons":[{"reason":"unreadable_directories","files":1}]})
    );
    assert_eq!(status_of(&result, "lib.ts:idle"), "uncertain");
    assert!(!result.to_string().contains("closed"), "{result}");
}

#[test]
fn the_limit_counts_paths_including_denied_and_colliding_files() {
    let dir = project("shared/names"); // three paths but only two file nodes
    let others = dir.path().join("others");
    fs::create_dir(&others).unwrap();
    for n in 0..19_996 {
        File::create(others.join(format!("{n}.rs"))).unwrap();
    }
    fs::write(dir.path().join("z.ts"), "export const z = 0\n").unwrap();
    let h = host(dir.path(), |c| {
        c.allow.read = vec![".planning".into(), "src".into(), "client.ts".into(), "z.ts".into()]
    });
    let err = call(&h, "code.exports", json!({})).unwrap_err();
    assert_eq!(code_of(&err), "graph_stale");
    File::create(others.join("last.rs")).unwrap();
    let result = exports(&h, "client.ts");
    assert_eq!(
        result["coverage"],
        json!({"complete":false,"reasons":[{"reason":"unindexed_files","files":1}]})
    );
}

#[test]
fn a_large_script_is_measured_in_utf16_units() {
    for extra in [0, 1] {
        let dir = project("shared/names");
        let file = dir.path().join("src/foo_bar.ts");
        let mut text = fs::read_to_string(&file).unwrap();
        text.push_str("//");
        text.push_str(&"😀".repeat(900_000));
        text.push_str(&" ".repeat(2_000_000 + extra - text.encode_utf16().count()));
        fs::write(file, text).unwrap();
        let h = host(dir.path(), |_| {});
        let answer = exports(&h, "client.ts");
        if extra == 0 {
            assert_complete(&answer);
            assert_eq!(symbols(&exports(&h, "src/foo_bar.ts")), ["src/foo_bar.ts:foo"]);
        } else {
            assert_eq!(coverage_reasons(&answer), ["unindexed_files"]);
        }
    }
}

#[test]
fn a_new_host_checks_a_walk_only_file_read_with_this_graph() {
    let dir = project("shared/names");
    settle(&dir); // The CLI creates its state directory before the first call.
    assert_complete(&exports(&host(dir.path(), |_| {}), "client.ts"));
    fs::remove_file(dir.path().join("src/foo_bar.ts")).unwrap();
    let err = call(&host(dir.path(), |_| {}), "code.exports", json!({})).unwrap_err();
    assert_eq!(code_of(&err), "graph_stale");
}
