import assert from "node:assert/strict";
import test from "node:test";
import { pages } from "../src/pages.mjs";

test("in the middle", () => assert.deepEqual(pages(5, 9, 2), [3, 4, 5, 6, 7]));
test("at the start", () => assert.deepEqual(pages(1, 9, 2), [1, 2, 3]));
test("at the end", () => assert.deepEqual(pages(9, 9, 1), [8, 9]));
