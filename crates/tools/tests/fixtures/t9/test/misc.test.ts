import { describe, expect, test } from "bun:test";
import { discounted, vatIncluded } from "../src/pricing";
import { shippingCents } from "../src/shipping";
import { balanceAfterRefund, refundCents } from "../src/returns";
import { auditDifference } from "../src/audit";
import { VERSION } from "../src/version";

describe("misc", () => {
  test("discount", () => {
    expect(discounted(1999, 10)).toBe(1799);
  });
  test("vat", () => {
    expect(vatIncluded(11900)).toBe(1900);
  });
  test("shipping", () => {
    expect(shippingCents(4999, "DE")).toBe(495);
    expect(shippingCents(4999, "AT")).toBe(1290);
    expect(shippingCents(5000, "AT")).toBe(0);
  });
  test("refunds reduce the balance", () => {
    expect(balanceAfterRefund(5000, refundCents(1200, 2))).toBe(2600);
  });
  test("audit", () => {
    expect(auditDifference([{ sku: "A", counted: 4 }, { sku: "B", counted: 3 }], 6)).toBe(1);
  });
  test("version is semver", () => {
    expect(VERSION).toMatch(/^\d+\.\d+\.\d+$/);
  });
});
