# Conformance fixtures from draht codemode

Source: `/srv/work/draht/draht-mono/packages/codemode` (read-only reference), draht commit
`b3289b403234178fc3e6944e335e260172f3a7ae`.

The upstream `test/fixtures/` directory holds only `raw-worker.ts` and `worker-process-exit.ts`
(worker-thread plumbing, not applicable). The data the upstream tests build inline is what is
copied here, in ader's dialect: a tool is a nested member (`tools.mcp.github.get_release`) instead
of the flat `mcp__github__get_release`.

| File | Upstream source | Used by |
| --- | --- | --- |
| `discovery-catalog.json` | the `catalog` of `describe("discover")` in `test/discovery.test.ts` | `../../codemode_discovery.rs` |

The cases themselves are ported to Rust:

| Upstream test file | Rust tests |
| --- | --- |
| `test/declarations.test.ts` | `../../declarations.rs` (schema to type), `../../catalog.rs` (identifiers, nested members) |
| `test/discovery.test.ts` | `../../codemode_discovery.rs` (`api()`), `../../catalog.rs` (prefix budget and index) |
| `test/ranking.test.ts` | `../../codemode_ranking.rs` |
| `test/deterministic.test.ts` | not ported as such, see below; ader's determinism criterion is the prefix: `../../catalog.rs` and `crates/core/tests/agent.rs` |

## Not ported

| Case | Reason |
| --- | --- |
| `deterministic.test.ts`: `start()`/`deliver()` replay, seeds, fingerprints, virtual clock, remote transport | Durable replay of a sandbox run on QuickJS-wasm (Node worker, Cloudflare Durable Objects). ader runs rquickjs in process and has no replay. What ader needs from "deterministic" is a byte-identical prompt prefix, which is tested directly. |
| `portable.test.ts`, `sandbox.test.ts`, `source.test.ts`, `worker-lifetime.test.ts`, `src/cloudflare*.ts`, `src/wasm.ts` | Cloudflare, wasm and worker specifics. |
| `declarations.test.ts`: `renderDeclarations` globals and `signature`, `describeToolOutput` | draht's host globals and its "tools you are offered" line; ader has one tool (`codemode`) and no globals other than `api`. |
| `discovery.test.ts`: `searchTools()`, `describeTool()`, `describeNamespace()` | Legacy discovery globals; ader has only `api()`. |
| `discovery.test.ts`: `codemodeSection` inline set, namespace description shrinking, pending/connecting namespaces, `namedNamespaces` | ader lists omitted tools by identifier in the prefix (`ToolCatalog::declarations`) and does not list namespace descriptions there. Pending namespaces belong to the MCP slice (#9), which registers its tools before the task starts. |
| `discovery.test.ts`: titled types declared once per answer (`TypeWriter`), outlines of outputs, field notes as `/* */` | draht's `api()` renders with a second renderer. ader renders `api()` answers with the same renderer as the prefix (`declarations.ts`'s `schemaToType`), so a signature looks the same in both. |
| `ranking.test.ts`: dictionary segmentation of Chinese, Japanese and Thai in `tokenize` | draht uses `Intl.Segmenter` (ICU dictionaries). ader uses UAX #29 (`unicode-segmentation`), which splits those scripts into single characters. Queries are split the same way, so `matches_unicode_queries` still holds; the word lists for CJK and Thai in the `tokenize` cases are left out. |
| `ranking.test.ts`: property order in `toolSearchText` | draht reads properties in insertion order; ader reads them by name so the text does not depend on key order. The expected strings in `codemode_ranking.rs` are the draht ones with properties sorted. |
