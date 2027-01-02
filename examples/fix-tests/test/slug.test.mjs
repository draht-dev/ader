import assert from "node:assert/strict";
import test from "node:test";
import { slug } from "../src/slug.mjs";

test("plain words", () => assert.equal(slug("Hello World"), "hello-world"));
test("accents", () => assert.equal(slug("Crème Brûlée!"), "creme-brulee"));
test("several signs at the ends", () => assert.equal(slug(" -- News: 2026 -- "), "news-2026"));
