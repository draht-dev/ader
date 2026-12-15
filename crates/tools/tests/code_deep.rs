//! A source that nests template literals 120,000 deep used to overflow the stack of the process that read
//! it. Alone in this binary so that a regression aborts one test run, not the others.

use std::fs::{self, File};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use ader_config::Config;
use ader_engine::{CallContext, Host};
use ader_hooks::Redactor;
use ader_tools::{catalog_with_code, CodeProvider, Source, ToolHost, DEFAULT_CODE_GRAPH};
use serde_json::{json, Value};

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/r2/f2");

#[test]
fn r02_deeply_nested_templates_do_not_overflow_the_stack() {
    let dir = tempfile::tempdir().unwrap();
    let n = 120_000;
    let deep = format!(
        "const t = {}1{}\nimport {{ foo }} from \"./lib\"\nexport const x = foo\n",
        "`${".repeat(n),
        "}`".repeat(n)
    );
    fs::write(dir.path().join("deep.ts"), deep).unwrap();
    fs::copy(Path::new(FIXTURE).join("lib.ts"), dir.path().join("lib.ts")).unwrap();
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    fs::create_dir_all(graph.parent().unwrap()).unwrap();
    fs::copy(Path::new(FIXTURE).join("graph.json"), &graph).unwrap();
    File::options()
        .write(true)
        .open(&graph)
        .unwrap()
        .set_modified(SystemTime::now() + Duration::from_secs(60))
        .unwrap();
    let config = Config::default();
    let catalog = catalog_with_code(dir.path(), &config).unwrap();
    let provider = CodeProvider::new(dir.path(), &config).unwrap();
    let host = ToolHost::new(dir.path().to_path_buf(), &config, Redactor::default()).unwrap();
    let catalog = Arc::new(catalog.sanitized(&Redactor::default()).unwrap());
    let host = Arc::new(host.with_catalog(catalog).unwrap().with_provider(Source::Code, Arc::new(provider)));
    let cancel = AtomicBool::new(false);
    let ctx = CallContext { deadline: Instant::now() + Duration::from_secs(60), cancel: &cancel };
    // Nesting that deep is not read: the file is uncertain as a whole, and nothing of it is unreferenced.
    let deep: Value = host.call("code.exports", json!({ "file": "deep.ts" }), &ctx).unwrap();
    assert_eq!(deep["uncertain"][0]["reasons"], json!(["parse_error"]), "{deep}");
    assert!(
        deep["exports"].as_array().unwrap().iter().all(|e| e["status"] == "uncertain" && e["reason"] == "parse_error"),
        "{deep}"
    );
    let lib: Value = host.call("code.exports", json!({ "file": "lib.ts" }), &ctx).unwrap();
    assert_eq!(lib["exports"][0]["status"], "used", "{lib}");
}
