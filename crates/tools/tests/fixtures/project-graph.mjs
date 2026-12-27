// Keeps of a `draht-tools kg build` graph.json only what the `code.*` adapter reads, minified:
//   node project-graph.mjs <graph.json> > <projected.json>
// nodes: id, label, type, source_file, source_location; edges: source, target, relation, source_file,
// source_location. Everything else (terms, tokens, communities, norm_label, confidence, ...) is dropped.
import { readFileSync } from "node:fs";
const g = JSON.parse(readFileSync(process.argv[2], "utf8"));
const pick = (o, keys) => Object.fromEntries(keys.filter((k) => o[k] !== undefined).map((k) => [k, o[k]]));
const out = {
  nodes: g.nodes.map((n) => pick(n, ["id", "label", "type", "source_file", "source_location"])),
  edges: g.edges.map((e) => pick(e, ["source", "target", "relation", "source_file", "source_location"])),
};
process.stdout.write(JSON.stringify(out));
