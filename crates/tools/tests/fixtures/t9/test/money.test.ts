import { describe, expect, test } from "bun:test";
import { addCents, formatCents, percentOf, subtractCents } from "../src/money";

describe("money", () => {
  test("adds and subtracts cents", () => {
    expect(addCents(199, 1)).toBe(200);
    expect(addCents(500, -250)).toBe(250);
    expect(subtractCents(1000, 1)).toBe(999);
  });

  test("rejects fractional cents", () => {
    expect(() => addCents(1.5, 1)).toThrow(TypeError);
  });

  test("percentOf rounds half up", () => {
    expect(percentOf(1000, 15)).toBe(150);
    expect(percentOf(999, 15)).toBe(150);
    expect(percentOf(333, 50)).toBe(167);
  });

  test("formatCents uses German format", () => {
    expect(formatCents(0)).toBe("0,00 €");
    expect(formatCents(5)).toBe("0,05 €");
    expect(formatCents(123456)).toBe("1.234,56 €");
    expect(formatCents(-1999)).toBe("-19,99 €");
  });
});
