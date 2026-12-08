cat > test/release.test.ts <<'TS'
import { beforeEach, expect, test } from "bun:test";
import { getStock, release, reserve, resetStock } from "../src/stock";
beforeEach(() => resetStock({ A: 5 }));
test("release moves reserved back to available", () => {
  reserve("A", 3);
  release("A", 2);
  expect(getStock("A")).toEqual({ available: 4, reserved: 1 });
});
test("release of unknown sku throws", () => {
  expect(() => release("Z", 1)).toThrow("unknown sku");
});
test("release rejects invalid quantity", () => {
  reserve("A", 2);
  expect(() => release("A", 0)).toThrow(RangeError);
  expect(() => release("A", -1)).toThrow(RangeError);
  expect(() => release("A", 1.5)).toThrow(RangeError);
});
TS
