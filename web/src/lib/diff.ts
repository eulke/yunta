export type DiffLineKind = "context" | "added" | "removed" | "hunk";

export interface InlineRange {
  start: number;
  end: number;
}

export interface UnifiedDiffRow {
  kind: DiffLineKind;
  lineNo: number;
  text: string;
  emphasis?: InlineRange;
}

export interface SplitDiffRow {
  left: UnifiedDiffRow | null;
  right: UnifiedDiffRow | null;
}

export interface FoldedProofBlock {
  kind: "fold";
  id: string;
  signature: string;
  startLine: number;
  endLine: number;
  lineCount: number;
  lines: Array<{ lineNo: number; text: string }>;
}

export interface ProofCodeLine {
  kind: "line";
  lineNo: number;
  text: string;
}

export type ProofDisplayEntry = ProofCodeLine | FoldedProofBlock;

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
  const out: { removedRange?: InlineRange; addedRange?: InlineRange } = {};
  if (remEnd > prefix) {
    out.removedRange = { start: prefix, end: remEnd };
  }
  if (addEnd > prefix) {
    out.addedRange = { start: prefix, end: addEnd };
  }
  return out;
}

const UNIFIED_HUNK_HEADER_RE = /^@@ -\d+(?:,\d+)? \+\d+(?:,\d+)? @@/;

/**
 * Splits file text into 1-based numbered lines matching `yunta_domain::document::split_lines`:
 * empty string produces zero lines, a single trailing `\n` is stripped so POSIX files do not
 * emit a phantom blank final line, and trailing `\r` is trimmed.
 */
export function splitNumberedLines(text: string): Array<[number, string]> {
  if (text.length === 0) {
    return [];
  }
  const trimmed = text.endsWith("\n") ? text.slice(0, -1) : text;
  return trimmed
    .split("\n")
    .map((line, i) => [i + 1, line.endsWith("\r") ? line.slice(0, -1) : line]);
}

export function looksLikeUnifiedDiff(lines: ReadonlyArray<[number, string]>): boolean {
  let hasMinusHeader = false;
  let hasPlusHeader = false;
  for (const [, text] of lines) {
    if (UNIFIED_HUNK_HEADER_RE.test(text)) {
      return true;
    }
    if (text.startsWith("--- ")) {
      hasMinusHeader = true;
    } else if (text.startsWith("+++ ")) {
      hasPlusHeader = true;
    }
  }
  return hasMinusHeader && hasPlusHeader;
}

export function buildUnifiedDiffRows(
  numberedLines: ReadonlyArray<[number, string]>,
  allowDiffDetection = true,
): UnifiedDiffRow[] {
  const isDiff = allowDiffDetection && looksLikeUnifiedDiff(numberedLines);
  const rows: UnifiedDiffRow[] = [];

  for (const [lineNo, raw] of numberedLines) {
    if (!isDiff) {
      rows.push({
        kind: "context",
        lineNo,
        text: raw,
      });
      continue;
    }

    if (UNIFIED_HUNK_HEADER_RE.test(raw) || raw.startsWith("+++ ") || raw.startsWith("--- ")) {
      rows.push({ kind: "hunk", lineNo, text: raw });
      continue;
    }
    if (raw.startsWith("+")) {
      rows.push({
        kind: "added",
        lineNo,
        text: raw.slice(1),
      });
      continue;
    }
    if (raw.startsWith("-")) {
      rows.push({
        kind: "removed",
        lineNo,
        text: raw.slice(1),
      });
      continue;
    }
    const content = raw.startsWith(" ") ? raw.slice(1) : raw;
    rows.push({
      kind: "context",
      lineNo,
      text: content,
    });
  }

  // Pair consecutive removed/added runs for offset-based intraline emphasis.
  let idx = 0;
  while (idx < rows.length) {
    if (rows[idx]?.kind !== "removed") {
      idx++;
      continue;
    }
    const remStart = idx;
    while (idx < rows.length && rows[idx]?.kind === "removed") {
      idx++;
    }
    const addStart = idx;
    while (idx < rows.length && rows[idx]?.kind === "added") {
      idx++;
    }
    const pairCount = Math.min(addStart - remStart, idx - addStart);
    for (let k = 0; k < pairCount; k++) {
      const remRow = rows[remStart + k];
      const addRow = rows[addStart + k];
      if (remRow && addRow) {
        const { removedRange, addedRange } = computeIntralineRanges(remRow.text, addRow.text);
        if (removedRange) remRow.emphasis = removedRange;
        if (addedRange) addRow.emphasis = addedRange;
      }
    }
  }

  return rows;
}

export function buildSplitDiffRows(unified: readonly UnifiedDiffRow[]): SplitDiffRow[] {
  const split: SplitDiffRow[] = [];
  let idx = 0;
  while (idx < unified.length) {
    const row = unified[idx];
    if (!row) {
      break;
    }
    if (row.kind === "hunk" || row.kind === "context") {
      split.push({ left: row, right: row });
      idx++;
      continue;
    }
    if (row.kind === "removed") {
      const removed: UnifiedDiffRow[] = [];
      while (idx < unified.length && unified[idx]?.kind === "removed") {
        const item = unified[idx];
        if (item) removed.push(item);
        idx++;
      }
      const added: UnifiedDiffRow[] = [];
      while (idx < unified.length && unified[idx]?.kind === "added") {
        const item = unified[idx];
        if (item) added.push(item);
        idx++;
      }
      const maxLen = Math.max(removed.length, added.length);
      for (let k = 0; k < maxLen; k++) {
        split.push({
          left: removed[k] ?? null,
          right: added[k] ?? null,
        });
      }
      continue;
    }
    split.push({ left: null, right: row });
    idx++;
  }
  return split;
}

const TEST_ATTR_RE =
  /^\s*(#\[(?:tokio::)?test\b|#\[cfg\(test\)\]|def test_|func Test|it\(|test\(|describe\()/;
const HELPER_FN_RE =
  /^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:fn\s+[a-zA-Z0-9_]+|function\s+[a-zA-Z0-9_]+|def\s+[a-zA-Z0-9_]+|func\s+[a-zA-Z0-9_]+)/;

/**
 * Folds non-test helper functions in proof files to a single unnumbered summary row
 * while keeping exact 1-based original line numbers on every visible line.
 * Any folded helper overlapping an active note or anchor line range opens automatically.
 */
export function foldProofFileLines(
  source: string,
  pinnedLineRanges: ReadonlyArray<{ start: number; end: number }>,
  expandedFoldIds: ReadonlySet<string>,
): ProofDisplayEntry[] {
  if (source.length === 0) {
    return [];
  }
  const rawLines = source.split("\n");
  const entries: ProofDisplayEntry[] = [];
  let i = 0;
  let prevWasTestAttr = false;

  while (i < rawLines.length) {
    const text = rawLines[i] ?? "";
    const lineNo = i + 1;

    if (TEST_ATTR_RE.test(text)) {
      prevWasTestAttr = true;
      entries.push({ kind: "line", lineNo, text });
      i++;
      continue;
    }

    const isHelperStart = !prevWasTestAttr && HELPER_FN_RE.test(text) && !/\btest_/i.test(text);
    if (text.trim().length > 0 && !text.trim().startsWith("#[")) {
      prevWasTestAttr = false;
    }

    if (isHelperStart && text.includes("{")) {
      let depth = 0;
      let j = i;
      let sawBrace = false;
      while (j < rawLines.length) {
        const candidate = rawLines[j] ?? "";
        for (const ch of candidate) {
          if (ch === "{") {
            depth++;
            sawBrace = true;
          } else if (ch === "}") {
            depth--;
          }
        }
        if (sawBrace && depth <= 0) {
          break;
        }
        j++;
      }

      const endIdx = Math.min(j, rawLines.length - 1);
      const spanLen = endIdx - i + 1;
      if (sawBrace && depth === 0 && spanLen >= 4) {
        const startLine = i + 1;
        const endLine = endIdx + 1;
        const foldId = `fold-${startLine}-${endLine}`;
        const overlapsPinned = pinnedLineRanges.some(
          (r) => r.start <= endLine && r.end >= startLine,
        );
        if (!overlapsPinned && !expandedFoldIds.has(foldId)) {
          const lines: Array<{ lineNo: number; text: string }> = [];
          for (let k = i; k <= endIdx; k++) {
            lines.push({ lineNo: k + 1, text: rawLines[k] ?? "" });
          }
          const sigMatch = /^([^{]*)/.exec(text);
          const signature = (sigMatch?.[1] ?? text).trim();
          entries.push({
            kind: "fold",
            id: foldId,
            signature,
            startLine,
            endLine,
            lineCount: spanLen,
            lines,
          });
          i = endIdx + 1;
          continue;
        }
      }
    }

    entries.push({ kind: "line", lineNo, text });
    i++;
  }

  return entries;
}
