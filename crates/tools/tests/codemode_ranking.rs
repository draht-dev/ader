//! Cases from draht packages/codemode/test/ranking.test.ts (commit in fixtures/codemode/README.md).

use ader_tools::{rank_documents, tokenize, tool_search_text, SearchDocument};
use serde_json::json;

fn doc(name: &str, text: &str, namespace_text: Option<&str>) -> SearchDocument {
    SearchDocument { name: name.into(), text: text.into(), namespace_text: namespace_text.map(Into::into) }
}

fn strings(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_owned()).collect()
}

#[test]
fn tokenize_splits_identifiers_drops_stop_words_and_folds_plurals() {
    assert_eq!(tokenize("listIssues for the GitHub_repo"), strings(&["list", "issue", "git", "hub", "repo"]));
    assert_eq!(tokenize("searches queries HTTPServer"), strings(&["search", "query", "http", "server"]));
    assert_eq!(tokenize("repo.issues/search:queries"), strings(&["repo", "issue", "search", "query"]));
}

#[test]
fn tokenize_segments_unicode_words() {
    for (text, expected) in [
        ("문서 검색", vec!["문서", "검색"]),
        ("Поиск документов", vec!["поиск", "документов"]),
        ("البحث عن الملفات", vec!["البحث", "عن", "الملفات"]),
        ("फ़ाइल खोजें", vec!["फ़ाइल", "खोजें"]),
        ("Éléments cafés", vec!["éléments", "cafés"]),
        ("résumé cafés", vec!["résumé", "cafés"]),
    ] {
        assert_eq!(tokenize(text), strings(&expected), "{text}");
    }
}

#[test]
fn tokenize_normalizes_canonically_equivalent_text_and_ignores_punctuation_and_emoji() {
    assert_eq!(tokenize("CAFÉ cafe\u{301}"), strings(&["café", "café"]));
    assert!(tokenize(" \t，。!? 😀 ").is_empty());
}

fn documents() -> Vec<SearchDocument> {
    vec![
        doc("mcp__github__list_issues", "List issues in a repository. state open or closed", None),
        doc("mcp__github__create_pull_request", "Open a pull request.", None),
        doc("mcp__linear__search_issues", "Search Linear issues by text.", None),
        doc("mcp__docs__search", "Search the documentation.", None),
    ]
}

#[test]
fn ranks_by_term_relevance_and_respects_the_limit() {
    let docs = documents();
    assert_eq!(rank_documents("issue", &docs, 8), ["mcp__linear__search_issues", "mcp__github__list_issues"]);
    assert_eq!(rank_documents("pull requests", &docs, 8)[0], "mcp__github__create_pull_request");
    assert_eq!(rank_documents("search", &docs, 1).len(), 1);
    assert_eq!(rank_documents("closed", &docs, 8), ["mcp__github__list_issues"]);
}

// Dictionary segmentation is not ported (see the README), so these only pin that a query in a
// script without spaces finds the text it was taken from and nothing else.
#[test]
fn matches_unicode_queries() {
    for (text, query) in [
        ("搜索仓库问题", "问题"),
        ("文書を検索", "検索"),
        ("문서 검색", "검색"),
        ("ค้นหาเอกสาร", "เอกสาร"),
        ("Поиск документов", "документов"),
        ("البحث عن الملفات", "الملفات"),
        ("फ़ाइल खोजें", "खोजें"),
        ("Rechercher un café", "cafe\u{301}"),
    ] {
        let mut docs = documents();
        docs.push(doc("localized", text, None));
        assert_eq!(rank_documents(query, &docs, 8), ["localized"], "{query}");
    }
}

#[test]
fn unknown_or_empty_queries_find_nothing() {
    let docs = documents();
    for query in ["kubernetes", "the", "未知", ""] {
        assert!(rank_documents(query, &docs, 8).is_empty(), "{query}");
    }
    assert!(rank_documents("issue", &docs, 0).is_empty());
    assert!(rank_documents("issue", &[], 8).is_empty());
}

#[test]
fn searches_the_namespace_text() {
    let namespaced = [doc("mcp__x__run", "Run it.", Some("mcp__x Kubernetes cluster tools"))];
    assert_eq!(rank_documents("kubernetes", &namespaced, 8), ["mcp__x__run"]);
}

#[test]
fn ranks_a_tool_first_when_the_query_is_its_name() {
    let named = [
        doc("mcp__app__queue_read", "Read a queued message of this thread.", None),
        doc(
            "mcp__dev-app__thread_read",
            "Read durable state and a paginated timeline from any thread. The default view returns user messages, \
             assistant messages and plans. Continue with afterPosition until hasMore is false.",
            None,
        ),
    ];
    for query in [
        "thread_read",
        "dev_app__thread_read",
        "mcp__dev-app__thread_read",
        "Thread_Read",
        "dev-app.thread_read",
    ] {
        assert_eq!(rank_documents(query, &named, 1), ["mcp__dev-app__thread_read"], "{query}");
    }
    // Partial names still rank by BM25.
    assert_eq!(rank_documents("read", &named, 1), ["mcp__app__queue_read"]);
}

#[test]
fn ranks_a_name_match_above_mentions_in_descriptions() {
    let ci = [
        doc("mcp__ci__status", "Deploy status: last deploy, deploy log, deploy errors.", None),
        doc(
            "mcp__ci__deploy_release",
            "Start a release of the current branch to an environment, run the migrations, switch traffic over, \
             and wait until the new version is live and healthy.",
            None,
        ),
    ];
    assert_eq!(rank_documents("deploy", &ci, 1), ["mcp__ci__deploy_release"]);
}

#[test]
fn ranks_a_tool_first_when_the_query_contains_its_whole_name() {
    let peekaboo = Some("mcp__peekaboo Peekaboo controls macOS apps by app name.");
    let named = [
        doc("mcp__peekaboo__see", "Capture the app window of the peekaboo app and describe the app.", peekaboo),
        doc("mcp__peekaboo__menu", "Click a menu item of an app.", peekaboo),
        doc(
            "mcp__peekaboo__app",
            "Launch, quit, relaunch, focus, hide, or switch applications. Targets an application by name, bundle \
             identifier, or process ID, and can wait until it is ready.",
            peekaboo,
        ),
        doc("mcp__app__queue_read", "Read a queued message of this thread.", None),
        doc(
            "mcp__dev-app__thread_read",
            "Read durable state and a paginated timeline from any thread. The default view returns user messages, \
             assistant messages and plans.",
            None,
        ),
    ];
    assert_eq!(rank_documents("peekaboo app", &named, 1), ["mcp__peekaboo__app"]);
    assert_eq!(rank_documents("open the peekaboo app tool", &named, 1), ["mcp__peekaboo__app"]);
    assert_eq!(rank_documents("read thread_read state", &named, 1), ["mcp__dev-app__thread_read"]);
    // Without the whole name, mentions in descriptions decide.
    assert_eq!(rank_documents("describe window", &named, 1), ["mcp__peekaboo__see"]);
}

#[test]
fn ranks_a_tool_matching_more_query_terms_first_whatever_the_scores() {
    let peekaboo = [
        doc(
            "mcp__peekaboo__app",
            "Launch, quit, focus, or switch applications by name or bundle identifier.",
            None,
        ),
        doc("mcp__peekaboo__see", "Capture the app window and describe the UI elements of the app.", None),
        doc("mcp__peekaboo__window", "Move, resize, or close a window of an app.", None),
        doc("mcp__peekaboo__image", "Take a screenshot of the screen, an app, or a window.", None),
    ];
    // `window` and `app` are whole names, but each covers one of the two terms.
    assert_eq!(rank_documents("screenshot window", &peekaboo, 1), ["mcp__peekaboo__image"]);
    assert_eq!(rank_documents("describe app", &peekaboo, 1), ["mcp__peekaboo__see"]);
    // An exact name still ranks first.
    assert_eq!(rank_documents("window", &peekaboo, 1), ["mcp__peekaboo__window"]);
}

// Properties are read by name, not in the order the schema lists them, so the text of a tool
// does not depend on key order; the draht test lists them in insertion order.
fn search_text(input_schema: serde_json::Value) -> String {
    tool_search_text("Inspect records", &input_schema)
}

#[test]
fn schema_references_are_read_in_the_search_text() {
    assert_eq!(
        search_text(json!({
            "type": "object",
            "properties": { "options": { "$ref": "#/$defs/options" } },
            "$defs": { "options": { "type": "object", "properties": { "mode": { "type": "string", "description": "reconciliation" } } } }
        })),
        "Inspect records options mode reconciliation"
    );
    // Escaped pointer segments.
    assert_eq!(
        search_text(json!({
            "type": "object",
            "properties": { "range": { "$ref": "#/$defs/date~1range" } },
            "$defs": { "date/range": { "description": "fiscal period" } }
        })),
        "Inspect records range fiscal period"
    );
    // Recursive and shared definitions are read once.
    assert_eq!(
        search_text(json!({
            "type": "object",
            "properties": { "root": { "$ref": "#/$defs/node" }, "other": { "$ref": "#/$defs/node" }, "self": { "$ref": "#" } },
            "$defs": { "node": { "description": "tree node", "properties": { "children": { "type": "array", "items": { "$ref": "#/$defs/node" } } } } }
        })),
        "Inspect records other tree node children root self"
    );
    // Unreferenced definitions and remote, missing or malformed references stay out.
    assert_eq!(
        search_text(json!({
            "type": "object",
            "properties": {
                "remote": { "$ref": "https://example.com/schema.json#/$defs/x" },
                "missing": { "$ref": "#/$defs/missing" },
                "malformed": { "$ref": "#/$defs/%E0%A4%A" }
            },
            "$defs": { "unused": { "description": "reconciliation" } }
        })),
        "Inspect records malformed missing remote"
    );
}
