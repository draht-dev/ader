import { beforeEach, describe, expect, test } from "bun:test";
import { commit, getStock, reserve, resetStock } from "../src/stock";

beforeEach(() => resetStock({ A: 5 }));

describe("stock", () => {
  test("reserve moves available to reserved", () => {
    reserve("A", 2);
    expect(getStock("A")).toEqual({ available: 3, reserved: 2 });
  });

  test("reserve rejects more than available", () => {
    expect(() => reserve("A", 6)).toThrow("insufficient stock");
  });

  test("commit removes reserved stock", () => {
    reserve("A", 2);
    commit("A", 2);
    expect(getStock("A")).toEqual({ available: 3, reserved: 0 });
  });

  test("unknown sku", () => {
    expect(() => getStock("Z")).toThrow("unknown sku");
  });
});
