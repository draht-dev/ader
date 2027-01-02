import assert from "node:assert/strict";
import test from "node:test";
import { total } from "../src/cart.mjs";

test("without a discount", () => assert.equal(total([{ cents: 250, count: 2 }]), 500));
test("a discount is rounded", () => assert.equal(total([{ cents: 333, count: 1 }], 10), 300));
test("an empty cart", () => assert.equal(total([]), 0));
