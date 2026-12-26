//! Namespaces whose tools are listed on first use: what the prompt says, when the provider is asked,
//! and that a namespace that cannot be listed costs nothing but the call that asked for it.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ader_config::Config;
use ader_engine::{CallContext, Engine, Host, HostError, Limits, Outcome, QuickJs, Store};
use ader_hooks::Redactor;
use ader_tools::{
    CatalogBuilder, Listing, NamespaceInfo, ProjectAccess, SanitizedCatalog, Source, ToolEntry, ToolHost,
    ToolProvider, TruncateField,
};
use serde_json::{json, Value};

const SECRET: &str = "sk-live-0123456789abcdef";

/// Serves the namespaces of `tools`; one without an entry cannot be listed.
#[derive(Default)]
struct Servers {
    tools: BTreeMap<&'static str, Vec<&'static str>>,
    listed: Mutex<Vec<String>>,
}

impl ToolProvider for Servers {
    fn project_access(&self, _: &ToolEntry) -> ProjectAccess {
        ProjectAccess::None
    }
    fn policy(&self, _: &ToolEntry, _: &Value) -> Result<(), HostError> {
        Ok(())
    }
    fn budget(&self, _: &ToolEntry, _: &Value) -> Result<(), HostError> {
        Ok(())
    }
    fn truncate(&self, _: &ToolEntry) -> &'static [TruncateField<'static>] {
        &[]
    }
    fn call(&self, tool: &ToolEntry, args: &Value, _: &CallContext<'_>) -> Result<Value, HostError> {
        Ok(json!({"tool": tool.key(), "args": args}))
    }
    fn list(&self, namespace: &[String], _: &CallContext<'_>) -> Result<Listing, HostError> {
        self.listed.lock().unwrap().push(namespace.join("."));
        let Some(tools) = self.tools.get(namespace[0].as_str()) else {
            return Err(HostError::new(format!("connection refused with {SECRET}")));
        };
        Ok(Listing {
            info: NamespaceInfo::default().instructions("How to use it."),
            tools: tools
                .iter()
                .map(|t| {
                    ToolEntry::new(&[&namespace[0]], t, Source::Mcp)
                        .description(&format!("Finds {t} pages."))
                        .input_schema(json!({"properties": {"q": {"type": "string"}}}))
                })
                .collect(),
        })
    }
    fn list_access(&self, _: &[String]) -> ProjectAccess {
        ProjectAccess::None
    }
}

struct Setup {
    dir: tempfile::TempDir,
    host: Arc<ToolHost>,
    servers: Arc<Servers>,
}

fn catalog(redactor: &Redactor) -> Arc<SanitizedCatalog> {
    let mut builder = CatalogBuilder::with_builtins();
    for name in ["dev-docs", "broken", "github"] {
        builder.add_namespace(NamespaceInfo::new(&[name]));
    }
    Arc::new(builder.build_with(redactor).unwrap())
}

fn setup(tools: &[(&'static str, &[&'static str])]) -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let redactor = Redactor::new([SECRET.to_owned()]);
    let servers = Arc::new(Servers {
        tools: tools.iter().map(|(n, t)| (*n, t.to_vec())).collect(),
        ..Servers::default()
    });
    let paths = ["dev-docs", "broken", "github"].map(|n| vec![n.to_owned()]);
    let host = ToolHost::new(dir.path().to_path_buf(), &Config::default(), redactor.clone())
        .unwrap()
        .with_catalog(catalog(&redactor))
        .unwrap()
        .with_provider(Source::Mcp, servers.clone())
        .with_late_namespaces(&Source::Mcp, &paths);
    Setup { dir, host: Arc::new(host), servers }
}

const TOOLS: &[(&str, &[&str])] = &[("dev-docs", &["search", "read-page"]), ("github", &["search"])];

impl Setup {
    fn run(&self, code: &str) -> Outcome {
        let limits = Limits {
            memory_bytes: 64 << 20,
            time: Duration::from_secs(20),
            output_bytes: 1 << 20,
            spill_dir: self.dir.path().join(".ader"),
            spill_dir_fd: None,
            spill_bytes: 0,
            spill_mask: None,
            concurrent_calls: 4,
            max_reply_bytes: 1 << 20,
            max_pending_reply_bytes: 1 << 20,
        };
        let cancel = AtomicBool::new(false);
        let host: Arc<dyn Host> = self.host.clone();
        QuickJs.run(code, host, &limits, &mut Store::new(), &cancel)
    }

    /// What the script returned, as text.
    fn text(&self, code: &str) -> String {
        let outcome = self.run(code);
        assert!(outcome.error.is_none(), "{code}: {:?}", outcome.error);
        outcome.output
    }

    fn value(&self, code: &str) -> Value {
        serde_json::from_str(&self.text(code)).unwrap()
    }

    fn listed(&self) -> Vec<String> {
        self.servers.listed.lock().unwrap().clone()
    }
}

/// The prefix names the namespaces and nothing of what a server says, so it is the same before and
/// after the servers were asked.
#[test]
fn the_declarations_name_the_namespaces_without_asking_the_servers() {
    let s = setup(TOOLS);
    let before = catalog(&Redactor::default()).declarations(1200);
    let line = before.lines().find(|l| l.contains("dev_docs")).unwrap();
    assert!(line.contains("broken") && line.contains("github"), "{line}");
    assert!(!before.contains("read_page") && !before.contains("How to use"), "{before}");
    assert!(s.listed().is_empty());
    assert_eq!(s.host.catalog().declarations(1200), before);
}

#[test]
fn a_script_can_call_a_tool_without_looking_it_up_and_the_server_is_asked_once() {
    let s = setup(TOOLS);
    let code =
        "const [a, b] = await Promise.all([tools.dev_docs.search({q: 'x'}), tools.dev_docs.read_page({})]); \
                return [a, b, api().filter((n) => n.startsWith('dev'))];";
    let first =
        json!([{"tool": "dev-docs.search", "args": {"q": "x"}}, {"tool": "dev-docs.read-page", "args": {}}]);
    let got = s.value(code);
    assert_eq!((&got[0], &got[1]), (&first[0], &first[1]));
    assert_eq!(got[2], json!(["dev_docs.*"]), "the names are those of the start of the script");
    let got = s.value(code);
    assert_eq!((&got[0], &got[1]), (&first[0], &first[1]));
    assert_eq!(got[2], json!(["dev_docs.read_page", "dev_docs.search"]));
    assert_eq!(s.listed(), ["dev-docs"]);
}

/// A namespace that is only known by name is no promise and no JSON value of its own.
#[test]
fn an_unlisted_namespace_can_be_awaited_and_printed() {
    let s = setup(TOOLS);
    assert_eq!(s.value("const ns = await tools.github; return {ns};"), json!({"ns": {}}));
    assert!(s.listed().is_empty());
}

#[test]
fn api_lists_what_is_asked_for_and_only_that() {
    let s = setup(TOOLS);
    for spelling in ["dev-docs", "tools.dev_docs", "mcp__dev-docs__search"] {
        let text = s.text(&format!("return await api('{spelling}');"));
        assert!(text.contains("tools.dev_docs.search("), "{spelling}: {text}");
    }
    assert!(s.text("return await api({namespace: 'dev_docs'});").contains("How to use it."));
    s.text("return await api('fs.read');");
    assert_eq!(s.listed(), ["dev-docs"]);
}

/// A search covers every namespace. One that cannot be listed is named in the answer, not left out
/// silently, and is not asked again by the next search; by name it is.
#[test]
fn a_search_goes_on_without_a_namespace_that_cannot_be_listed_and_says_so() {
    let s = setup(TOOLS);
    for _ in 0..2 {
        let text = s.text("return await api({query: 'find pages'});");
        assert!(text.contains("github.search(") && text.contains("dev_docs.search("), "{text}");
        assert!(text.contains("// broken is missing here") && text.contains("connection refused"), "{text}");
        assert!(!text.contains(SECRET), "{text}");
    }
    assert_eq!(s.listed(), ["broken", "dev-docs", "github"]);
    for code in ["await api('broken');", "await tools.broken.anything({});"] {
        let error = s.run(code).error.unwrap().message;
        assert!(error.contains("connection refused") && !error.contains(SECRET), "{error}");
    }
    assert_eq!(s.listed().len(), 5);
    // A bare tool name nothing known has could be a tool of any of them.
    let s = setup(TOOLS);
    let text = s.text("return await api('read_page');");
    assert!(text.contains("tools.dev_docs.read_page("), "{text}");
}

/// A listing that cannot be made into a catalog fails its own namespace; the others stay.
#[test]
fn a_bad_listing_only_costs_its_own_namespace() {
    for bad in [&["same", "same"][..], &["", "x"], &[SECRET]] {
        let s = setup(&[("broken", bad), ("github", &["search"])]);
        s.text("await tools.github.search({});");
        let error = s.run("await api('broken');").error.unwrap().message;
        assert!(error.contains("`broken` cannot be used") && !error.contains(SECRET), "{error}");
        s.text("await tools.github.search({}); await tools.fs.list({path: '.'});");
    }
}

#[test]
fn an_unknown_tool_of_a_listed_namespace_is_an_error_and_listings_are_audited() {
    let s = setup(TOOLS);
    let error = s.run("await tools.github.nope({});").error.unwrap().message;
    assert!(
        error.contains("unknown host function `github.nope`") && error.contains("github.search"),
        "{error}"
    );
    let _ = s.run("await tools.broken.x({});");
    let log = std::fs::read_to_string(s.dir.path().join(".ader/audit.jsonl")).unwrap();
    let seen: Vec<(String, String)> = log
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .map(|l| (l["function"].as_str().unwrap().to_owned(), l["outcome"].as_str().unwrap().to_owned()))
        .collect();
    assert_eq!(seen, [("github.*".into(), "ok".into()), ("broken.*".into(), "error".into())], "{log}");
}

/// The wait for the project lock before a listing ends with the script's deadline.
#[test]
fn a_listing_respects_the_deadline() {
    let s = setup(TOOLS);
    let cancel = AtomicBool::new(false);
    let ctx = CallContext::new(Instant::now(), &cancel);
    assert!(s.host.call("github.search", json!({}), &ctx).is_err());
    assert!(s.listed().is_empty());
}
