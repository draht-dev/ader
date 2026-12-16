//! What only the module's own functions can show: the stages of one call, one at a time.

use std::fs::{self, File};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant, SystemTime};

use ader_config::Config;
use ader_engine::CallContext;

use super::{CodeProvider, DEFAULT_GRAPH};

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
