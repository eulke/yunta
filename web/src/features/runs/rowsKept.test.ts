// The cases of `rows_kept.json`, which the function of the other screens answers to as well.
//
// Reached by: `crates/testkit/data/rows_kept.json`.

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import type {
  ChecksState,
  PlanStanding,
  RunThread,
  ThreadEntry,
  ThreadEntryBody,
} from "../../protocol/generated";
import { heldOpen, rowsKept } from "./rowsKept";

/** A visit to the checks, whatever its name says, or a round of a plan. */
interface Row {
  readonly id: string;
  readonly state?: ChecksState;
  readonly sign?: number;
  readonly inside?: readonly Row[];
  readonly over?: boolean;
  /** How the plan of a round stands. */
  readonly plan?: PlanStanding;
}

interface Case {
  readonly case: string;
  readonly before: readonly Row[];
  /** The rows of `before` that are over and stood open. */
  readonly held?: readonly string[];
  /** `now` is the run read again, which did nothing since. */
  readonly again?: boolean;
  readonly now: readonly Row[];
  readonly keeps: readonly string[];
  readonly rows: readonly Row[];
  /** The ones of `rows` that are over and stay open. */
  readonly open?: readonly string[];
}

const CASES: readonly Case[] = JSON.parse(
  readFileSync(
    join(dirname(fileURLToPath(import.meta.url)), "../../../../crates/testkit/data/rows_kept.json"),
    "utf8",
  ),
);

function entries(rows: readonly Row[]): ThreadEntry[] {
  return rows.map((row) => ({ id: row.id, at: 0, body: bodyOf(row) }));
}

function bodyOf({ state = "failed", sign, inside = [], over = false, plan }: Row): ThreadEntryBody {
  if (plan) {
    const card = { title: "", standing: plan, blocks: [] };
    return { kind: "plan", node: "plan", document: "", round: 1, card };
  }
  return {
    kind: "checks",
    commit: "",
    label: "",
    state,
    passed: 0,
    failed: 0,
    visit: 1,
    failures: [],
    sign: sign === undefined ? null : { total: sign, title: "", parts: [] },
    inside: entries(inside),
    over,
  };
}

const thread = (revision: number, rows: readonly Row[]): RunThread => ({
  run: "",
  revision,
  outlook: { text: "" },
  moment: "",
  entries: entries(rows),
  visits: [],
  addressees: [],
});

describe("the rows that somebody keeps in front of them", () => {
  it.each(CASES)("$case", ({ before, held = [], again, now, keeps, rows, open = [] }) => {
    const was = thread(1, before);
    const isKept = ({ id }: ThreadEntry) => keeps.includes(id);
    const kept = rowsKept(was, thread(again ? 1 : 2, now), isKept);
    expect(kept.entries).toEqual(entries(rows));
    expect([...heldOpen(was, new Set(held), kept, isKept)].sort()).toEqual(open);
  });
});
