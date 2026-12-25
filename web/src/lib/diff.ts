import type { ChangedLine } from "../protocol/generated";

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

const HUNK_HEADER = /^@@ -\d+(?:,\d+)? \+\d+(?:,\d+)? @@/;

/**
 * The lines of the code a plan proposes, which can be a patch. They keep the number they have in
 * that text, since it is what a note on them names.
 */
export function rowsOfPlannedCode(code: string): CodeRow[] {
  const lines = splitLines(code);
  const starts = (head: string) => lines.some((line) => line.startsWith(head));
  const isPatch =
    lines.some((line) => HUNK_HEADER.test(line)) || (starts("--- ") && starts("+++ "));
  if (!isPatch) return rowsOfText(code);
  const rows = lines.map((line, at) => {
    if (HUNK_HEADER.test(line) || line.startsWith("+++ ") || line.startsWith("--- ")) {
      return row("hunk", at + 1, line);
    }
    if (line.startsWith("+")) return row("added", at + 1, line.slice(1));
    if (line.startsWith("-")) return row("removed", at + 1, line.slice(1));
    return row("context", at + 1, line.startsWith(" ") ? line.slice(1) : line);
  });
  return withEmphasis(rows);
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

/** The unchanged lines that stay in sight on each side of a change: what a patch gives. */
const AROUND_A_CHANGE = 3;
/** Fewer unchanged lines than this take the room their fold would. */
const WORTH_A_FOLD = 6;

/** A pinned row never folds: a person chose it, or it has a note. */
type Pinned = (row: CodeRow) => boolean;

/** Folds the long stretches a change left as they were. Code that changes nothing stays whole. */
export function foldUnchanged(rows: readonly CodeRow[], pinned: Pinned): readonly CodeEntry[] {
  const runs = runsOf(rows);
  if (runs.length < 2) return rows;
  return runs.flatMap((run, at): CodeEntry[] => {
    if (run[0]?.kind !== "context") return run;
    const from = at === 0 ? 0 : AROUND_A_CHANGE;
    const to = run.length - (at === runs.length - 1 ? 0 : AROUND_A_CHANGE);
    const hidden = run.slice(from, to);
    if (hidden.length < WORTH_A_FOLD || hidden.some(pinned)) return run;
    const says = `${hidden.length} unchanged lines`;
    return [...run.slice(0, from), foldOf(hidden, says), ...run.slice(to)];
  });
}

function foldOf(rows: readonly CodeRow[], says: string): CodeFold {
  return { id: `${rows[0]?.number}-${rows.at(-1)?.number}`, says, rows };
}

const TEST_START =
  /^\s*(#\[(?:tokio::)?test\b|#\[cfg\(test\)\]|def test_|func Test|it\(|test\(|describe\()/;
const FUNCTION_START =
  /^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:fn\s+[a-zA-Z0-9_]+|function\s+[a-zA-Z0-9_]+|def\s+[a-zA-Z0-9_]+|func\s+[a-zA-Z0-9_]+)/;
/** A helper of fewer lines than this takes the room its fold would. */
const LONG_HELPER = 4;

/**
 * Folds the functions of a proof that are no test, so that what a person signs comes first. It
 * knows the languages whose functions are between braces, and leaves the others whole.
 */
export function foldHelpers(rows: readonly CodeRow[], pinned: Pinned): CodeEntry[] {
  const entries: CodeEntry[] = [];
  let afterATestMark = false;
  let at = 0;
  while (at < rows.length) {
    const one = rows[at];
    if (!one) break;
    const { text } = one;
    if (TEST_START.test(text)) {
      afterATestMark = true;
      entries.push(one);
      at++;
      continue;
    }
    const starts = !afterATestMark && FUNCTION_START.test(text) && !/\btest_/i.test(text);
    if (text.trim() !== "" && !text.trim().startsWith("#[")) afterATestMark = false;
    const end = starts && text.includes("{") ? endOfBlock(rows, at) : null;
    const helper = end === null ? [] : rows.slice(at, end + 1);
    if (end !== null && helper.length >= LONG_HELPER && !helper.some(pinned)) {
      const signature = (text.split("{", 1)[0] ?? text).trim();
      entries.push(foldOf(helper, `${signature} · ${helper.length} lines`));
      at = end + 1;
      continue;
    }
    entries.push(one);
    at++;
  }
  return entries;
}

/** The row where the braces that open at `from` close, or `null` when they do not. */
function endOfBlock(rows: readonly CodeRow[], from: number): number | null {
  let depth = 0;
  for (let at = from; at < rows.length; at++) {
    for (const mark of rows[at]?.text ?? "") {
      if (mark === "{") depth++;
      else if (mark === "}") depth--;
    }
    if (depth <= 0) return depth === 0 ? at : null;
  }
  return null;
}
