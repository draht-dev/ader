// JSON answers permit different whitespace and key order, but no duplicate keys or links.
import { deepStrictEqual, equal, ok } from "node:assert/strict";
import { lstatSync, readFileSync, writeFileSync } from "node:fs";
import { repeatedKey } from "./repeated-key.mjs";

export function answer(mode, path, expected) {
  if (mode === "check") {
    ok(lstatSync(path).isFile(), path);
    const raw = readFileSync(path, "utf8");
    const actual = JSON.parse(raw);
    equal(repeatedKey(raw), null, path);
    deepStrictEqual(actual, expected, path);
    console.log(path);
  } else {
    writeFileSync(path, JSON.stringify(expected, null, 2) + "\n");
  }
}
