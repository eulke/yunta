// @vitest-environment jsdom
// Reading code and pointing at it: by pointer, by finger and by keys, unified and side by side.

import { act, cleanup, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useState } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { codeReaderFromDisk } from "../lib/codeReaderFromDisk";
import { type ReadCode, readCode } from "../lib/diff";
import type { FileChange } from "../protocol/generated";
import { type ChosenLines, CodeDiffViewer, wordsOf } from "./CodeDiffViewer";

vi.mock("../lib/highlighter", () => ({
  highlightCodeLines: async (lines: readonly string[]) =>
    lines.map((content) => [{ content, color: "red" }]),
}));

const reader = codeReaderFromDisk();
const CHANGE: FileChange["lines"] = [
  { kind: "context", old: 1, new: 1, text: "fn check() {" },
  { kind: "removed", old: 2, text: "    let a = 1;" },
  { kind: "added", new: 2, text: "    let a = 2;" },
  { kind: "context", old: 3, new: 3, text: "}" },
];

beforeEach(() => vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true));
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

function Reads({ rows, folds, path }: ReadCode & { path: string }) {
  const [chosen, setChosen] = useState<ChosenLines | null>(null);
  return (
    <CodeDiffViewer
      path={path}
      rows={rows}
      folds={folds}
      isChange
      chosen={chosen}
      onChoose={setChosen}
      under={chosen ? <output>{wordsOf(chosen, rows)}</output> : null}
    />
  );
}

/** Shows the code in a block `width` pixels wide, and says what is chosen in it. */
async function read(lines: FileChange["lines"] = CHANGE, width = 500) {
  vi.stubGlobal(
    "ResizeObserver",
    class {
      observe() {}
      disconnect() {}
    },
  );
  vi.spyOn(Element.prototype, "clientWidth", "get").mockReturnValue(width);
  const code = readCode("src/check.rs", { kind: "change", lines }, reader);
  const shown = render(<Reads {...code} path="src/check.rs" />);
  await act(async () => {});
  return {
    ...shown,
    user: userEvent.setup(),
    line: (name: string) => screen.getByRole("button", { name }),
    chosen: () => screen.queryByRole("status")?.textContent ?? null,
  };
}

describe("choosing lines", () => {
  it("takes one, takes in the lines up to another with Shift, and lets go of one chosen", async () => {
    const { user, line, chosen } = await read();
    await user.click(line("Line 1"));
    expect(chosen()).toBe("fn check() {");
    await user.keyboard("{Shift>}");
    await user.click(line("Line 3"));
    await user.keyboard("{/Shift}");
    expect(chosen()).toBe("fn check() {\n    let a = 2;\n}");
    await user.click(line("Line 3"));
    await user.click(line("Line 3"));
    expect(chosen()).toBeNull();
  });

  it("extends under a finger, which has no Shift", async () => {
    const { user, line, chosen } = await read();
    await user.click(line("Line 3"));
    await user.click(screen.getByRole("button", { name: "Extend the choice" }));
    expect(screen.getByRole("button", { name: "Choose the other end" })).toBeTruthy();
    await user.click(line("Added line 2"));
    expect(chosen()).toBe("    let a = 2;\n}");
  });

  it("goes from line to line with the arrows, and takes them in with Shift", async () => {
    const { user, line, chosen } = await read();
    line("Line 1").focus();
    await user.keyboard("{Enter}{ArrowDown}");
    expect(document.activeElement).toBe(line("Removed line 2"));
    await user.keyboard("{ArrowDown}{Enter}{Shift>}{ArrowDown}{/Shift}");
    expect(chosen()).toBe("    let a = 2;\n}");
  });

  it("tells a line the change took out from the one with its number after", async () => {
    const { user, line, chosen } = await read();
    await user.click(line("Removed line 2"));
    expect(chosen()).toBe("    let a = 1;");
    await user.click(line("Added line 2"));
    expect(chosen()).toBe("    let a = 2;");
  });

  it("takes a press on the text of a line, but none that ends a selection to copy", async () => {
    const { user, chosen } = await read();
    const code = screen.getByText("fn check() {");
    const selection = vi.spyOn(window, "getSelection");
    selection.mockReturnValue({ toString: () => "check" } as Selection);
    await user.click(code);
    expect(chosen()).toBeNull();
    selection.mockReturnValue({ toString: () => "" } as Selection);
    await user.click(code);
    expect(chosen()).toBe("fn check() {");
  });
});

describe("what it shows", () => {
  it("opens the lines a change left alone", async () => {
    const around = Array.from({ length: 40 }, (_, at) => ({
      kind: "context" as const,
      old: at + 10,
      new: at + 10,
      text: `line ${at + 10}`,
    }));
    const { user } = await read([...CHANGE, ...around]);
    expect(screen.queryByText("line 30")).toBeNull();
    await user.click(screen.getByRole("button", { name: /unchanged/ }));
    expect(screen.getByText("line 30")).toBeTruthy();
  });

  it("stands side by side where two columns fit, unless the person says otherwise", async () => {
    const { user, container } = await read(CHANGE, 1_100);
    const sides = () =>
      [...container.querySelectorAll(".code-pair")].map((pair) =>
        [...pair.querySelectorAll(".code-line")].map(
          (side) => side.querySelector("code")?.textContent ?? "",
        ),
      );
    expect(sides()).toEqual([
      ["fn check() {", "fn check() {"],
      ["    let a = 1;", "    let a = 2;"],
      ["}", "}"],
    ]);
    await user.click(screen.getByRole("button", { name: "Unified" }));
    expect(sides()).toEqual([]);
  });

  it("offers no layout where two columns do not fit", async () => {
    await read(CHANGE, 1_000);
    expect(screen.queryByRole("group", { name: "Layout of the change" })).toBeNull();
  });

  it("paints another file at once, and none of the colors of the one before", async () => {
    const { rerender } = await read([{ kind: "added", new: 1, text: "fn alpha_only() {}" }]);
    const beta = { kind: "proof", text: "fn beta_only() {}" } as const;
    rerender(<Reads {...readCode("src/beta.rs", beta, reader)} path="src/beta.rs" />);
    expect(screen.getByText("fn beta_only() {}")).toBeTruthy();
    expect(screen.queryByText(/alpha_only/)).toBeNull();
    await act(async () => {});
  });
});
