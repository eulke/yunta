import { expect, it } from "vitest";
import { amountError, amountOf, writeAmount } from "./amounts";

it("reads and writes dollars and tokens as the configuration does", () => {
  const same = [
    ["money", ["$25", "25", "$ 25", "25.00"], 25_000_000, "$25"],
    ["money", ["0.5", "$0.50"], 500_000, "$0.50"],
    ["money", ["$1,500", "1500"], 1_500_000_000, "$1,500"],
    ["money", ["0.0375"], 37_500, "$0.0375"],
    ["tokens", ["40M", "40m", "40,000,000", "40000000"], 40_000_000, "40M"],
    ["tokens", ["600K", "600,000", "0.6M"], 600_000, "600K"],
    ["tokens", ["1.5M"], 1_500_000, "1.5M"],
    ["tokens", ["8,679,906"], 8_679_906, "8,679,906"],
  ] as const;
  for (const [kind, texts, amount, written] of same)
    for (const text of texts) {
      expect(amountOf(text, kind), text).toBe(amount);
      expect(amountError(text, kind), text).toBeUndefined();
      expect(writeAmount(text, kind), text).toBe(written);
    }
});

it("refuses an amount it cannot read, and a limit of nothing", () => {
  for (const text of ["", "$", "5M", "1,50", "1.", "0.0000001", "-1"])
    expect(amountError(text, "money"), text).toContain("Write dollars");
  for (const text of ["", "$5", "1.5", "1.2345K", "40 million"])
    expect(amountError(text, "tokens"), text).toContain("Write tokens");
  expect(amountError("0", "tokens")).toContain("more than zero");
  expect(amountError("0", "money", true)).toBeUndefined();
  expect(writeAmount("lots", "tokens")).toBe("lots");
});
