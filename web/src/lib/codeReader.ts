// How the code a person reads folds, and what each line of a plan's code is.
//
// `yunta_domain::code_folds` decides both for every screen. The page asks it of the browser's
// domain module, which never comes with the page: the window of a run fetches it once it is
// drawn, because a person who opens a task should find its code there.

import { useEffect, useState } from "react";
import { type DomainWasmModule, loadDomainWasmModule } from "./domainWasm";

/** Lines that rest folded, counted from 1, both ends in. */
export interface Fold {
  readonly first: number;
  readonly last: number;
  /** What stands in their place: `fn world() -> World · 12 lines`. */
  readonly says: string;
}

/** A line of the code a plan proposes, without the sign a patch puts before it. */
export interface PlannedLine {
  readonly kind: "context" | "added" | "removed" | "hunk";
  readonly text: string;
}

/** No fold hides a line of `inSight`. */
export interface CodeReader {
  foldsOfProof(path: string, text: string, inSight: readonly number[]): readonly Fold[];
  /** Of `lines` lines, of which `changed` are the ones a change touched. */
  foldsOfChange(
    lines: number,
    changed: readonly number[],
    inSight: readonly number[],
  ): readonly Fold[];
  plannedLines(code: string): readonly PlannedLine[];
}

export function readerOf(module: DomainWasmModule): CodeReader {
  return {
    foldsOfProof: (path, text, inSight) =>
      JSON.parse(module.folds_of_proof(path, text, Uint32Array.from(inSight))),
    foldsOfChange: (lines, changed, inSight) =>
      JSON.parse(
        module.folds_of_change(lines, Uint32Array.from(changed), Uint32Array.from(inSight)),
      ),
    plannedLines: (code) => JSON.parse(module.planned_lines(code)),
  };
}

/** Reads code when the module does not arrive: whole, and with the signs of a patch in its text. */
const WHOLE: CodeReader = {
  foldsOfProof: () => [],
  foldsOfChange: () => [],
  plannedLines: (code) => code.split("\n").map((text) => ({ kind: "context", text })),
};

let held: CodeReader | null = null;

/** Gives the page the module a test read from the disk, which jsdom cannot fetch. */
export function holdCodeReader(reader: CodeReader): void {
  held = reader;
}

/** The reader of code, once its module is here. */
export async function fetchCodeReader(): Promise<CodeReader> {
  if (held) return held;
  try {
    held = readerOf(await loadDomainWasmModule());
    return held;
  } catch {
    // The code itself is there, so a person reads it without its folds.
    return WHOLE;
  }
}

/** The reader of code, or `null` while its module is on its way. */
export function useCodeReader(): CodeReader | null {
  const [reader, setReader] = useState(held);
  useEffect(() => {
    if (reader) return;
    let left = false;
    void fetchCodeReader().then((fetched) => {
      if (!left) setReader(fetched);
    });
    return () => {
      left = true;
    };
  }, [reader]);
  return reader;
}
