import assert from "node:assert/strict";
import test from "node:test";
import { seconds } from "../src/duration.mjs";

test("one unit", () => assert.equal(seconds("45m"), 2700));
test("two units", () => assert.equal(seconds("1h 30m"), 5400));
test("anything else throws", () => assert.throws(() => seconds("soon")));
