import { beforeEach, describe, expect, test } from "bun:test";
import { addToCart, describeCart, subtotal } from "../src/cart";
import { checkout } from "../src/checkout";
import { getStock, resetStock } from "../src/stock";

beforeEach(() => resetStock({ A: 10, B: 3 }));

describe("cart", () => {
  test("subtotal multiplies unit price by quantity", () => {
    expect(subtotal([{ sku: "A", unitCents: 250, quantity: 3 }, { sku: "B", unitCents: 99, quantity: 1 }])).toBe(849);
  });

  test("adding reserves stock", () => {
    const lines = addToCart([], { sku: "A", unitCents: 250, quantity: 2 });
    expect(lines).toHaveLength(1);
    expect(getStock("A")).toEqual({ available: 8, reserved: 2 });
  });

  test("describeCart", () => {
    expect(describeCart([{ sku: "A", unitCents: 1250, quantity: 2 }])).toBe("1 items, 25,00 €");
  });

  test("checkout adds shipping below the free threshold and commits stock", () => {
    const lines = addToCart([], { sku: "B", unitCents: 1000, quantity: 2 });
    const r = checkout(lines, "DE");
    expect(r.totalCents).toBe(2495);
    expect(r.text).toBe("Total: 24,95 €");
    expect(getStock("B")).toEqual({ available: 1, reserved: 0 });
  });
});
