import { expect, test } from "bun:test";
import { joinParts as joinParts_m003 } from "../src/gen/m003";
import { reduceFrame2 } from "../src/gen/m017";
import { formatRow } from "../src/gen/m042";
import { hashOf as hashOf_m058 } from "../src/gen/m058";
import { clampValue } from "../src/gen/m077";
import { shiftEntry } from "../src/gen/m099";
import { flatten as flatten_m110 } from "../src/gen/m110";

test("generated modules load and compute", () => {
  expect(typeof joinParts_m003(1)).toBe("number");
  expect(typeof reduceFrame2(1)).toBe("number");
  expect(typeof formatRow(1)).toBe("number");
  expect(typeof hashOf_m058(1)).toBe("number");
  expect(typeof clampValue(1)).toBe("number");
  expect(typeof shiftEntry(1)).toBe("number");
  expect(typeof flatten_m110(1)).toBe("number");
});
