import { describe, expect, it } from "vitest";
import { computeLineDiff } from "./yamlDiff";

describe("computeLineDiff", () => {
  it("detects added, removed, and unchanged lines cleanly", () => {
    const before = "project_base: main\nmetrics_enabled: true\n";
    const after = "project_base: main\nmetrics_enabled: false\nadoption_level: 2\n";
    const diff = computeLineDiff(before, after);

    expect(diff.some((l) => l.kind === "context" && l.text === "project_base: main")).toBe(true);
    expect(diff.some((l) => l.kind === "removed" && l.text === "metrics_enabled: true")).toBe(true);
    expect(diff.some((l) => l.kind === "added" && l.text === "metrics_enabled: false")).toBe(true);
    expect(diff.some((l) => l.kind === "added" && l.text === "adoption_level: 2")).toBe(true);
  });

  it("produces only context lines when before and after are identical", () => {
    const text = "a: 1\nb: 2";
    const diff = computeLineDiff(text, text);
    expect(diff.every((l) => l.kind === "context")).toBe(true);
  });
});
