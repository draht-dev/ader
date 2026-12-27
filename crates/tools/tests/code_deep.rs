//! A source that nests template literals 120,000 deep used to overflow the stack of the process that read
//! it. Alone in this binary so that a regression aborts one test run, not the others.

use std::fs::{self, File};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use ader_config::Config;
use ader_engine::{CallContext, Engine, Host, Limits, QuickJs, Store};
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
    let provider = CodeProvider::new(dir.path(), &config)
        .unwrap()
        .with_parse_helper(env!("CARGO_BIN_EXE_ader-code-parse").into());
    let host = ToolHost::new(dir.path().to_path_buf(), &config, Redactor::default()).unwrap();
    let catalog = Arc::new(catalog.sanitized(&Redactor::default()).unwrap());
    let host = Arc::new(host.with_catalog(catalog).unwrap().with_provider(Source::Code, Arc::new(provider)));
    let cancel = AtomicBool::new(false);
    let ctx = CallContext::new(Instant::now() + Duration::from_secs(60), &cancel);
    // Nesting that deep is not read: the file is uncertain as a whole, and nothing of it is unreferenced.
    let deep: Value = host.call("code.exports", json!({ "file": "deep.ts" }), &ctx).unwrap();
    assert_eq!(deep["uncertain"][0]["reasons"], json!(["parse_error"]), "{deep}");
    assert!(
        deep["exports"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["status"] == "uncertain" && e["reason"] == "parse_error"),
        "{deep}"
    );
    let lib: Value = host.call("code.exports", json!({ "file": "lib.ts" }), &ctx).unwrap();
    assert_eq!(lib["exports"][0]["status"], "used", "{lib}");
}

/// The probe of the review: sixty thousand braces in a declarator, read through a script as the model does.
#[test]
fn r5_sixty_thousand_braces_are_uncertain_not_an_abort_even_through_a_script() {
    let dir = tempfile::tempdir().unwrap();
    let n = 60_000;
    let text = format!("export const {}x{} = source\nexport const ok = 1\n", "{".repeat(n), "}".repeat(n));
    fs::write(dir.path().join("lib.ts"), text).unwrap();
    let nodes = json!([
        { "id": "lib", "label": "lib.ts", "source_file": "lib.ts", "source_location": "L1" },
        { "id": "lib_ok", "label": "ok", "source_file": "lib.ts", "source_location": "L2" }
    ]);
    let edges = json!([
        { "source": "lib", "target": "lib_ok", "relation": "defines", "source_file": "lib.ts", "source_location": "L2" }
    ]);
    let graph = dir.path().join(DEFAULT_CODE_GRAPH);
    fs::create_dir_all(graph.parent().unwrap()).unwrap();
    fs::write(&graph, serde_json::to_vec(&json!({ "nodes": nodes, "edges": edges })).unwrap()).unwrap();
    File::options()
        .write(true)
        .open(&graph)
        .unwrap()
        .set_modified(SystemTime::now() + Duration::from_secs(60))
        .unwrap();
    let config = Config::default();
    let catalog = catalog_with_code(dir.path(), &config).unwrap();
    let provider = CodeProvider::new(dir.path(), &config)
        .unwrap()
        .with_parse_helper(env!("CARGO_BIN_EXE_ader-code-parse").into());
    let host = ToolHost::new(dir.path().to_path_buf(), &config, Redactor::default()).unwrap();
    let catalog = Arc::new(catalog.sanitized(&Redactor::default()).unwrap());
    let host = Arc::new(host.with_catalog(catalog).unwrap().with_provider(Source::Code, Arc::new(provider)));
    let limits = Limits {
        memory_bytes: 256 << 20,
        time: Duration::from_secs(60),
        output_bytes: 1 << 20,
        spill_dir: dir.path().join(".ader/tmp"),
        spill_dir_fd: None,
        spill_bytes: 0,
        concurrent_calls: 4,
        max_reply_bytes: 32 << 20,
        max_pending_reply_bytes: 64 << 20,
        spill_mask: None,
    };
    let outcome = QuickJs.run(
        "const r = await tools.code.exports({ file: \"lib.ts\" });
         text(JSON.stringify(r.exports.map(e => e.status)) + JSON.stringify(r.uncertain.map(u => u.reasons)));",
        host,
        &limits,
        &mut Store::new(),
        &AtomicBool::new(false),
    );
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.output.trim_end(), "[\"uncertain\"][[\"parse_error\"]]");
}
