//! What only the module's own functions can show: the stages of one call, one at a time.

use std::fs::{self, File};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant, SystemTime};

use ader_config::Config;
use ader_engine::CallContext;

use super::{stem_words, CodeProvider, Index, Reach, Script, DEFAULT_GRAPH};

fn project(fixture: &str) -> tempfile::TempDir {
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/r2").join(fixture);
    let dir = tempfile::tempdir().unwrap();
    for entry in fs::read_dir(&from).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() != "graph.json" {
            fs::copy(entry.path(), dir.path().join(entry.file_name())).unwrap();
        }
    }
    let graph = dir.path().join(DEFAULT_GRAPH);
    fs::create_dir_all(graph.parent().unwrap()).unwrap();
    fs::copy(from.join("graph.json"), &graph).unwrap();
    let later = SystemTime::now() + Duration::from_secs(60);
    File::options().write(true).open(&graph).unwrap().set_modified(later).unwrap();
    dir
}

/// The time limit that passes after the index is built, while the name guard works, must end the call with
/// an error: an export it has not finished checking is not `unreferenced`.
#[test]
fn the_name_guard_stops_at_the_deadline() {
    let dir = project("f3");
    let provider = CodeProvider::new(dir.path(), &Config::default()).unwrap().parsing_in_process();
    let cancel = AtomicBool::new(false);
    let live = CallContext { deadline: Instant::now() + Duration::from_secs(60), cancel: &cancel };
    let loaded = provider.load().unwrap();
    let seen = provider.check_fresh(&loaded, &live).unwrap();
    let index = provider.index(&loaded, &live, &seen.aliases).unwrap();
    let ok = provider.exports(&loaded, &index, &live, &seen.coverage, None, None).unwrap();
    assert!(ok["exports"].as_array().unwrap().iter().any(|e| e["status"] == "unreferenced"), "{ok}");
    let expired = CallContext { deadline: Instant::now(), cancel: &cancel };
    let err = provider.exports(&loaded, &index, &expired, &seen.coverage, None, None).unwrap_err();
    assert!(err.message.contains("time limit"), "{err:?}");
    let stopped = AtomicBool::new(true);
    let cancelled = CallContext { deadline: Instant::now() + Duration::from_secs(60), cancel: &stopped };
    let err = provider.exports(&loaded, &index, &cancelled, &seen.coverage, None, None).unwrap_err();
    assert!(err.message.contains("cancelled"), "{err:?}");
}

/// The files the name guard looks among are found from what reaches an export, not by asking every file; the
/// two must name the same files for any file name, spelling and importer, empty stems included.
#[test]
fn the_files_found_as_reaching_are_those_the_predicate_lets_through() {
    let names = [
        "src/---.ts",
        "src/123.ts",
        "a/index.ts",
        "index.ts",
        "_.ts",
        "$.ts",
        "a-b.c.ts",
        "日本.ts",
        "ünï/index.ts",
        "x/---/index.ts",
        "plain.ts",
        "Lib.ts",
        "lib.ts",
        "dir/日本/index.ts",
        "9.ts",
        "--/index.ts",
    ];
    let vocabulary = [
        "lib", "Lib", "index", "a", "b", "c", "x", "123", "9", "日本", "ünï", "dir", "plain", "src", "_", "$",
    ];
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = move |bound: usize| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        ((seed >> 33) as usize) % bound
    };
    for round in 0..200 {
        let mut index = Index::default();
        for name in names {
            let mut text = String::new();
            for _ in 0..next(6) {
                text.push_str(&format!("const w{} = {};\n", next(3), vocabulary[next(vocabulary.len())]));
            }
            if next(8) == 0 {
                text.push_str("const d = '../..';\n");
            }
            if next(8) == 0 {
                index.linkable.insert(name.to_owned());
            }
            index.scripts.push((name.to_owned(), std::sync::Arc::new(Script::parse(name, &text))));
        }
        index.look_up();
        for target in names {
            let mut files = std::collections::BTreeSet::from([target.to_owned()]);
            if next(3) == 0 {
                files.insert(names[next(names.len())].to_owned());
            }
            let importers = names.iter().filter(|_| next(5) == 0).map(|n| (*n).to_owned()).collect();
            let stems: Vec<Vec<String>> = files.iter().flat_map(|f| stem_words(f)).collect();
            let reach = Reach { files, importers, stems };
            let slow: Vec<usize> = index
                .scripts
                .iter()
                .enumerate()
                .filter(|(_, (other, source))| reach.may_be_reached_by(&index, other, source))
                .map(|(at, _)| at)
                .collect();
            assert_eq!(reach.reaching(&index), slow, "round {round}, {target}, stems {:?}", reach.stems);
        }
    }
}
