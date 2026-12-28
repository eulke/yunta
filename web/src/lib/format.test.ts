// The amounts a screen writes by itself, beside the ones every other surface writes.
//
// Reached by: `crates/testkit/data/usage_words.json`, `crates/domain/src/spend.rs`.

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import { formatCount, formatDollars, formatLimit, formatTokens, microsOf } from "./format";

interface UsageWords {
  readonly dollars: readonly { readonly amount: string; readonly reads: string }[];
  readonly tokens: readonly {
    readonly count: number;
    readonly reads: string;
    readonly whole: string;
  }[];
}

const DATA = join(dirname(fileURLToPath(import.meta.url)), "../../../crates/testkit/data");
const words: UsageWords = JSON.parse(readFileSync(join(DATA, "usage_words.json"), "utf8"));

describe("what was used", () => {
  it.each(words.dollars)("$amount dollars reads $reads", ({ amount, reads }) => {
    expect(formatDollars(microsOf(amount))).toBe(reads);
  });

  it.each(words.tokens)("$count tokens reads $reads", ({ count, reads, whole }) => {
    expect(formatTokens(count)).toBe(reads);
    expect(formatCount(count)).toBe(whole);
  });

  it("adds up without losing a millionth", () => {
    const parts = ["0.1", "0.2", "26.445347", "0.000001"].map(microsOf);
    expect(parts.reduce((sum, part) => sum + part, 0)).toBe(26_745_348);
  });
});

it("says no limit for one that is there with no amount", () => {
  expect(formatLimit({ cost: null })).toBeNull();
});
