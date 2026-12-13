import { describe, expect, it } from "vitest";
import type { RunView } from "../protocol/generated";
import {
  buildSplitDiffRows,
  buildUnifiedDiffRows,
  computeIntralineRanges,
  foldProofFileLines,
  looksLikeUnifiedDiff,
  splitNumberedLines,
} from "./diff";
import {
  formatLinesParam,
  formatRelativeExpiry,
  groupRuns,
  parseLinesParam,
  shortRunId,
} from "./format";

describe("diff & proof folding utilities", () => {
  it("computes exact offset-based intraline emphasis ranges", () => {
    const res = computeIntralineRanges("const limit = 100;", "const limit = 250;");
    expect(res.removedRange).toEqual({ start: 14, end: 16 });
    expect(res.addedRange).toEqual({ start: 14, end: 16 });
  });

  it("parses unified diffs into unified and aligned split rows with intraline emphasis", () => {
    const lines: Array<[number, string]> = [
      [1, "@@ -10,3 +10,3 @@ fn main()"],
      [2, " let keep = 1;"],
      [3, "-let timeout = 30;"],
      [4, "+let timeout = 60;"],
      [5, " return timeout;"],
    ];

    const unified = buildUnifiedDiffRows(lines);
    expect(unified).toHaveLength(5);
    expect(unified[0]?.kind).toBe("hunk");
    expect(unified[2]?.kind).toBe("removed");
    expect(unified[3]?.kind).toBe("added");
    expect(unified[2]?.emphasis).toEqual({ start: 14, end: 15 });
    expect(unified[3]?.emphasis).toEqual({ start: 14, end: 15 });

    const split = buildSplitDiffRows(unified);
    expect(split).toHaveLength(4);
    expect(split[2]?.left?.kind).toBe("removed");
    expect(split[2]?.right?.kind).toBe("added");
  });

  it("folds non-test helper functions while preserving 1-based line numbers and auto-unfolds overlapping notes", () => {
    const source = [
      "fn make_fixture() -> usize {",
      "    let a = 1;",
      "    let b = 2;",
      "    a + b",
      "}",
      "",
      "#[test]",
      "fn test_fixture_sum() {",
      "    assert_eq!(make_fixture(), 3);",
      "}",
    ].join("\n");

    const folded = foldProofFileLines(source, [], new Set());
    expect(folded[0]?.kind).toBe("fold");
    if (folded[0]?.kind === "fold") {
      expect(folded[0].startLine).toBe(1);
      expect(folded[0].endLine).toBe(5);
      expect(folded[0].lineCount).toBe(5);
    }
    const testAttrLine = folded.find((e) => e.kind === "line" && e.text.includes("#[test]"));
    expect(testAttrLine?.kind === "line" ? testAttrLine.lineNo : null).toBe(7);

    // Note on line 3 overlaps helper (1..5) -> helper automatically unfolds!
    const unfoldedByNote = foldProofFileLines(source, [{ start: 3, end: 3 }], new Set());
    expect(unfoldedByNote.every((e) => e.kind === "line")).toBe(true);
    expect(unfoldedByNote).toHaveLength(10);
    expect(foldProofFileLines("", [], new Set())).toEqual([]);
  });

  it("does not misclassify YAML, Markdown, SQL, or CSS files as unified diffs", () => {
    const yamlLines: Array<[number, string]> = [
      [1, "---"],
      [2, "tasks:"],
      [3, "  - id: auth"],
      [4, "- id: login"],
    ];
    const mdLines: Array<[number, string]> = [
      [1, "# Checklist"],
      [2, "- first item"],
      [3, "+ nested item"],
    ];
    const sqlLines: Array<[number, string]> = [
      [1, "-- migration comment"],
      [2, "SELECT 1;"],
    ];
    const cssLines: Array<[number, string]> = [
      [1, ":root {"],
      [2, "--s-accent: #123456;"],
      [3, "}"],
    ];

    expect(looksLikeUnifiedDiff(yamlLines)).toBe(false);
    expect(looksLikeUnifiedDiff(mdLines)).toBe(false);
    expect(looksLikeUnifiedDiff(sqlLines)).toBe(false);
    expect(looksLikeUnifiedDiff(cssLines)).toBe(false);

    // Non-diff rows must preserve leading dashes intact.
    const rows = buildUnifiedDiffRows(yamlLines);
    expect(rows[3]?.kind).toBe("context");
    expect(rows[3]?.text).toBe("- id: login");

    // Genuine unified diff headers or hunk markers ARE recognized.
    expect(
      looksLikeUnifiedDiff([
        [1, "--- a/src/lib.rs"],
        [2, "+++ b/src/lib.rs"],
      ]),
    ).toBe(true);
    expect(looksLikeUnifiedDiff([[1, "@@ -1,2 +1,2 @@"]])).toBe(true);
  });

  it("splits numbered lines matching Rust split_lines without phantom trailing blank line", () => {
    expect(splitNumberedLines("")).toEqual([]);
    expect(splitNumberedLines("alpha\nbeta\n")).toEqual([
      [1, "alpha"],
      [2, "beta"],
    ]);
    expect(splitNumberedLines("alpha\r\nbeta\r\n")).toEqual([
      [1, "alpha"],
      [2, "beta"],
    ]);
    expect(splitNumberedLines("single")).toEqual([[1, "single"]]);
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

  it("roundtrips ?lines= anchors cleanly (including numeric single-line values)", () => {
    expect(parseLinesParam("12")).toEqual({ start: 12, end: 12 });
    expect(parseLinesParam(1)).toEqual({ start: 1, end: 1 });
    expect(parseLinesParam("24-12")).toEqual({ start: 12, end: 24 });
    expect(parseLinesParam("bad")).toBeNull();
    expect(formatLinesParam({ start: 12, end: 12 })).toBe("12");
    expect(formatLinesParam({ start: 12, end: 24 })).toBe("12-24");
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
