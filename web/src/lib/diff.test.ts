import { describe, expect, it } from "vitest";
import type { RunView } from "../protocol/generated";
import { codeReaderFromDisk } from "./codeReaderFromDisk";
import {
  type Code,
  type CodeEntry,
  computeIntralineRanges,
  foldRows,
  isFold,
  readCode,
  rowsOfChange,
  rowsOfPlannedCode as rowsOfPlannedCodeBy,
  rowsOfText,
  sideBySide,
} from "./diff";
import { formatRelativeExpiry, groupRuns, shortRunId } from "./format";

const words = (entries: readonly CodeEntry[]) =>
  entries.map((entry) => (isFold(entry) ? entry.says : entry.text));
const reader = codeReaderFromDisk();
const rowsOfPlannedCode = (code: string, from = 1) => rowsOfPlannedCodeBy(code, from, reader);

describe("the lines of a plan's code", () => {
  it("reads a patch, and tells what changed inside a line", () => {
    const rows = rowsOfPlannedCode(
      [
        "@@ -10,3 +10,3 @@ fn main()",
        " let keep = 1;",
        "-let timeout = 30;",
        "+let timeout = 60;",
        " return timeout;",
      ].join("\n"),
    );
    expect(rows.map(({ kind, number, text }) => [kind, number, text])).toEqual([
      ["hunk", 1, "@@ -10,3 +10,3 @@ fn main()"],
      ["context", 2, "let keep = 1;"],
      ["removed", 3, "let timeout = 30;"],
      ["added", 4, "let timeout = 60;"],
      ["context", 5, "return timeout;"],
    ]);
    expect(rows[2]?.emphasis).toEqual({ start: 14, end: 15 });
    expect(rows[3]?.emphasis).toEqual({ start: 14, end: 15 });
  });

  it.each([
    ["YAML", "---\ntasks:\n  - id: auth\n- id: login"],
    ["Markdown", "# Checklist\n- first item\n+ nested item"],
    ["SQL", "-- migration comment\nSELECT 1;"],
    ["CSS", ":root {\n--s-accent: #123456;\n}"],
  ])("takes no %s for a patch", (_, code) => {
    const rows = rowsOfPlannedCode(code);
    expect(rows.every(({ kind }) => kind === "context")).toBe(true);
    expect(rows.map(({ text }) => text)).toEqual(code.split("\n"));
  });

  it("counts on from the number the plan gives the first one", () => {
    const rows = rowsOfPlannedCode("let a = 1;\nlet b = 2;", 13);
    expect(rows.map(({ number }) => number)).toEqual([13, 14]);
  });

  it("knows a patch by the names of its file too", () => {
    const [name] = rowsOfPlannedCode("--- a/src/lib.rs\n+++ b/src/lib.rs\n+pub mod cap;");
    expect(name?.kind).toBe("hunk");
  });
});

describe("the lines of a file", () => {
  it("are numbered as a note names them", () => {
    const lines = (text: string) =>
      rowsOfText(text).map(({ number, text: line }) => [number, line]);
    expect(lines("")).toEqual([]);
    expect(lines("alpha\nbeta\n")).toEqual([
      [1, "alpha"],
      [2, "beta"],
    ]);
    expect(lines("alpha\r\nbeta\r\n")).toEqual([
      [1, "alpha"],
      [2, "beta"],
    ]);
    expect(lines("single")).toEqual([[1, "single"]]);
  });

  it("carry the numbers of both sides of a change", () => {
    const rows = rowsOfChange([
      { kind: "context", old: 4, new: 5, text: "{" },
      { kind: "removed", old: 5, text: "    1_000 * factor" },
      { kind: "added", new: 6, text: "    1_000u64" },
    ]);
    expect(rows.map(({ kind, number, base, old }) => [kind, number, base, old])).toEqual([
      ["context", 5, false, 4],
      ["removed", 5, true, 5],
      ["added", 6, false, null],
    ]);
  });
});

describe("what differs inside a line", () => {
  it("is what its start and its end do not share", () => {
    const { removedRange, addedRange } = computeIntralineRanges(
      "const limit = 100;",
      "const limit = 250;",
    );
    expect(removedRange).toEqual({ start: 14, end: 16 });
    expect(addedRange).toEqual({ start: 14, end: 16 });
  });
});

describe("a change side by side", () => {
  const change = (lines: string[]) => rowsOfPlannedCode(["@@ -1,9 +1,9 @@", ...lines].join("\n"));
  const pairs = (lines: string[]) =>
    sideBySide(change(lines)).map(({ left, right }) => [left?.text, right?.text]);

  it("puts what took the place of a line beside it", () => {
    expect(pairs([" keep", "-one", "-two", "+uno", " last"]).slice(1)).toEqual([
      ["keep", "keep"],
      ["one", "uno"],
      ["two", undefined],
      ["last", "last"],
    ]);
  });

  it("leaves nothing beside a line that came or went alone", () => {
    expect(pairs(["+first", " keep", "-gone"]).slice(1)).toEqual([
      [undefined, "first"],
      ["keep", "keep"],
      ["gone", undefined],
    ]);
  });
});

describe("what rests folded", () => {
  const lines = (count: number, from = 1) =>
    Array.from({ length: count }, (_, at) => ` line ${from + at}`);
  const change: Code = {
    kind: "planned",
    from: 1,
    text: ["@@ -1,24 +1,25 @@", ...lines(12), "+added", ...lines(12, 13)].join("\n"),
  };
  const proof: Code = {
    kind: "proof",
    text: [
      "fn make_fixture() -> usize {",
      "    let a = 1;",
      "    let b = 2;",
      "    a + b",
      "}",
      "",
      "#[test]",
      "fn adds_the_fixture() {",
      "    assert_eq!(make_fixture(), 3);",
      "}",
    ].join("\n"),
  };
  const shown = (code: Code, inSight: readonly number[] = []) => {
    const { rows, folds } = readCode("tests/fixture.rs", code, reader);
    return foldRows(rows, folds(inSight));
  };

  it("stands in the place of the lines it hides", () => {
    expect(words(shown(change))).toEqual([
      "@@ -1,24 +1,25 @@",
      "line 1",
      "line 2",
      "line 3",
      "6 unchanged lines",
      "line 10",
      "line 11",
      "line 12",
      "added",
      "line 13",
      "line 14",
      "line 15",
      "9 unchanged lines",
    ]);
  });

  it("leaves every line with its number, and gives the ones it hides", () => {
    const [helper, ...rest] = shown(proof);
    expect(helper && isFold(helper) ? [helper.id, helper.says, helper.rows.length] : null).toEqual([
      "1-5",
      "fn make_fixture() -> usize · 5 lines",
      5,
    ]);
    expect(rest.map((entry) => (isFold(entry) ? null : entry.number))).toEqual([6, 7, 8, 9, 10]);
  });

  it("hides no line that has to stay in sight", () => {
    expect(shown(proof, [3]).some(isFold)).toBe(false);
    expect(words(shown(change, [5]))).not.toContain("6 unchanged lines");
  });
});

describe("format & grouping utilities", () => {
  it("formats future expiry timestamps accurately", () => {
    const now = 1_700_000_000_000;
    expect(formatRelativeExpiry(now + 2 * 60 * 60 * 1000, now)).toBe("Expires in 2h");
    expect(formatRelativeExpiry(now - 90_000, now)).toBe("Expired 1m ago");
  });
  it("extracts trailing 6-char short run IDs", () => {
    expect(shortRunId("01J9ABCDEFGHJKLMNPQRSTVWXY")).toBe("STVWXY");
    expect(shortRunId("R-001")).toBe("R-001");
  });

  it("groups runs into 4 canonical groups without conflating stopped into closed", () => {
    const mk = (id: string, status: RunView["status"]): RunView => ({
      id,
      revision: 1,
      workflow: "fragua",
      status,
      base_sha: "abc",
      head_commit: "def",
      route: { nodes: [] },
      tasks: [],
      decisions: [],
      findings: [],
      sessions: [],
      usage: {
        cache_hit_rate: 0,
        cap: 100_000,
        tokens: {
          uncached_input: 0,
          output: 0,
          cache_read: 0,
          cache_write: 0,
          weighted_tokens: 0,
        },
        weighted_tokens: 0,
      },
      trees: [],
      delivery: [],
    });

    const grouped = groupRuns([
      mk("r1", "waiting"),
      mk("r2", "running"),
      mk("r3", "stopped"),
      mk("r4", "finished"),
      mk("r5", "closed"),
    ]);
    expect(grouped.needs_you.map((r) => r.id)).toEqual(["r1"]);
    expect(grouped.running.map((r) => r.id)).toEqual(["r2"]);
    expect(grouped.stopped.map((r) => r.id)).toEqual(["r3"]);
    expect(grouped.finished_closed.map((r) => r.id)).toEqual(["r4", "r5"]);
  });
});
