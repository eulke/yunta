import type { ChangedLine } from "../protocol/generated";
import type { CodeReader, Fold } from "./codeReader";

/** A stretch of the text of a line, by character. */
export interface InlineRange {
  start: number;
  end: number;
}

/** One line of code as a screen shows it: of a file, of what a run changed, of what a plan writes. */
export interface CodeRow {
  /** `hunk` is a line of a diff that names a place and is no code. */
  readonly kind: "context" | "added" | "removed" | "hunk";
  /** The number a person points at it by. */
  readonly number: number;
  /**
   * `number` counts the lines of the base, where the ones a run took out are. Another line can have
   * the same number.
   */
  readonly base: boolean;
  /** Its number at the base, for a line both sides have. */
  readonly old: number | null;
  readonly text: string;
  /** What tells it from the line it took the place of. */
  readonly emphasis?: InlineRange;
}

/** Rows that rest folded until a person opens them. */
export interface CodeFold {
  readonly id: string;
  readonly says: string;
  readonly rows: readonly CodeRow[];
}

export type CodeEntry = CodeRow | CodeFold;

export function isFold(entry: CodeEntry): entry is CodeFold {
  return "rows" in entry;
}

/** What parts two lines where one took the place of the other. */
export function computeIntralineRanges(
  removed: string,
  added: string,
): { removedRange?: InlineRange; addedRange?: InlineRange } {
  if (removed === added || removed.length === 0 || added.length === 0) {
    return {};
  }
  let prefix = 0;
  const maxPrefix = Math.min(removed.length, added.length);
  while (prefix < maxPrefix && removed.charCodeAt(prefix) === added.charCodeAt(prefix)) {
    prefix++;
  }
  let suffix = 0;
  const maxSuffix = Math.min(removed.length - prefix, added.length - prefix);
  while (
    suffix < maxSuffix &&
    removed.charCodeAt(removed.length - 1 - suffix) === added.charCodeAt(added.length - 1 - suffix)
  ) {
    suffix++;
  }
  const remEnd = removed.length - suffix;
  const addEnd = added.length - suffix;
  return {
    ...(remEnd > prefix ? { removedRange: { start: prefix, end: remEnd } } : {}),
    ...(addEnd > prefix ? { addedRange: { start: prefix, end: addEnd } } : {}),
  };
}

/**
 * Splits text into lines as `yunta_domain::document::split_lines` does, whose numbers a note names:
 * no text is no line, the line break that ends a file adds none, and a `\r` before one is part of it.
 */
function splitLines(text: string): string[] {
  if (text.length === 0) return [];
  const lines = (text.endsWith("\n") ? text.slice(0, -1) : text).split("\n");
  return lines.map((line) => (line.endsWith("\r") ? line.slice(0, -1) : line));
}

/** The lines of a whole file, or of a piece of code. */
export function rowsOfText(text: string): CodeRow[] {
  return splitLines(text).map((line, at) => row("context", at + 1, line));
}

function row(kind: CodeRow["kind"], number: number, text: string): CodeRow {
  return { kind, number, base: false, old: null, text };
}

/**
 * The lines of the code a plan proposes, which can be a patch. They keep the number they have in
 * that text, since it is what a note on them names.
 */
export function rowsOfPlannedCode(code: string, reader: CodeReader): CodeRow[] {
  return withEmphasis(
    reader.plannedLines(code).map(({ kind, text }, at) => row(kind, at + 1, text)),
  );
}

/** The lines of a file a run changed. */
export function rowsOfChange(lines: readonly ChangedLine[]): CodeRow[] {
  return withEmphasis(
    lines.map(({ kind, old, new: now, text }) => ({
      kind,
      number: (kind === "removed" ? old : now) ?? 0,
      base: kind === "removed",
      old: old ?? null,
      text,
    })),
  );
}

/** The runs of rows of one kind, in order. */
function runsOf(rows: readonly CodeRow[]): CodeRow[][] {
  const runs: CodeRow[][] = [];
  for (const one of rows) {
    const last = runs.at(-1);
    if (last?.[0]?.kind === one.kind) last.push(one);
    else runs.push([one]);
  }
  return runs;
}

/** Marks what changed inside the lines that took the place of others. */
function withEmphasis(rows: readonly CodeRow[]): CodeRow[] {
  const runs = runsOf(rows);
  return runs.flatMap((run, at) => {
    const [before, after] = [runs[at - 1], runs[at + 1]];
    if (run[0]?.kind === "removed" && after?.[0]?.kind === "added") {
      return run.map((one, i) => {
        const other = after[i];
        const range = other && computeIntralineRanges(one.text, other.text).removedRange;
        return range ? { ...one, emphasis: range } : one;
      });
    }
    if (run[0]?.kind === "added" && before?.[0]?.kind === "removed") {
      return run.map((one, i) => {
        const other = before[i];
        const range = other && computeIntralineRanges(other.text, one.text).addedRange;
        return range ? { ...one, emphasis: range } : one;
      });
    }
    return run;
  });
}

/** A row of a change side by side: what the base has, and what took its place. */
export interface CodePair {
  readonly left: CodeRow | null;
  readonly right: CodeRow | null;
}

export function sideBySide(rows: readonly CodeRow[]): CodePair[] {
  const runs = runsOf(rows);
  const pairs: CodePair[] = [];
  for (let at = 0; at < runs.length; at++) {
    const run = runs[at] ?? [];
    if (run[0]?.kind !== "removed" && run[0]?.kind !== "added") {
      pairs.push(...run.map((one) => ({ left: one, right: one })));
      continue;
    }
    const removed = run[0].kind === "removed" ? run : [];
    const next = runs[at + 1];
    const added = run[0].kind === "added" ? run : next?.[0]?.kind === "added" ? next : [];
    if (removed.length > 0 && added.length > 0) at++;
    for (let i = 0; i < Math.max(removed.length, added.length); i++) {
      pairs.push({ left: removed[i] ?? null, right: added[i] ?? null });
    }
  }
  return pairs;
}

/** `rows` with `folds` in the place of the ones they hide. A fold counts the rows from 1. */
export function foldRows(rows: readonly CodeRow[], folds: readonly Fold[]): readonly CodeEntry[] {
  const entries: CodeEntry[][] = [];
  let at = 0;
  for (const { first, last, says } of folds) {
    const hidden = rows.slice(first - 1, last);
    const id = `${hidden[0]?.number}-${hidden.at(-1)?.number}`;
    entries.push(rows.slice(at, first - 1), [{ id, says, rows: hidden }]);
    at = last;
  }
  entries.push(rows.slice(at));
  return entries.flat();
}

/** The code a person reads: a proof, what a plan writes, or what the run changed in a file. */
export type Code =
  | { readonly kind: "proof" | "planned"; readonly text: string }
  | { readonly kind: "change"; readonly lines: readonly ChangedLine[] };

/** The lines of a piece of code, and what of them rests folded while others stay in sight. */
export interface ReadCode {
  readonly rows: readonly CodeRow[];
  readonly folds: (inSight: readonly number[]) => readonly Fold[];
}

export function readCode(path: string, code: Code, reader: CodeReader): ReadCode {
  if (code.kind === "proof") {
    const { text } = code;
    return {
      rows: rowsOfText(text),
      folds: (inSight) => reader.foldsOfProof(path, text, inSight),
    };
  }
  const rows =
    code.kind === "change" ? rowsOfChange(code.lines) : rowsOfPlannedCode(code.text, reader);
  const changed = rows.flatMap(({ kind }, at) => (kind === "context" ? [] : [at + 1]));
  return { rows, folds: (inSight) => reader.foldsOfChange(rows.length, changed, inSight) };
}
