// What the control of a limit reads, over the cases the terminal and the desktop pass too. What it
// does is in the New run script.
//
// Reached by: `crates/testkit/data/usage_words.json`, `web/src/lib/format.ts`.

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { expect, it } from "vitest";
import type { SpendLimit } from "../../protocol/generated";
import { limitLabel } from "./limit";

const data = join(dirname(fileURLToPath(import.meta.url)), "../../../../crates/testkit/data");
const { limits }: { limits: { limit: SpendLimit; control: string }[] } = JSON.parse(
  readFileSync(join(data, "usage_words.json"), "utf8"),
);

it.each(limits)("reads $control", ({ limit, control }) => {
  expect(limitLabel(limit)).toBe(control);
});
