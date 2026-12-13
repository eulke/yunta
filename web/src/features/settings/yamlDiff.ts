export interface DiffPreviewLine {
  kind: "context" | "added" | "removed";
  oldLine: number | null;
  newLine: number | null;
  text: string;
}

/**
 * Computes a clean Myers/LCS line diff between two YAML strings for pre-save
 * preview in Settings and Workflow Studio.
 */
export function computeLineDiff(before: string, after: string): DiffPreviewLine[] {
  const a = before.length === 0 ? [] : before.replace(/\r\n/g, "\n").split("\n");
  const b = after.length === 0 ? [] : after.replace(/\r\n/g, "\n").split("\n");
  const n = a.length;
  const m = b.length;

  // Guard against quadratic memory on massive files (> 1500 lines): fall back to side summary.
  if (n * m > 1_500_000) {
    return [
      ...a.map((text, idx) => ({
        kind: "removed" as const,
        oldLine: idx + 1,
        newLine: null,
        text,
      })),
      ...b.map((text, idx) => ({ kind: "added" as const, oldLine: null, newLine: idx + 1, text })),
    ];
  }

  const dp: Uint32Array[] = Array.from({ length: n + 1 }, () => new Uint32Array(m + 1));
  for (let i = n - 1; i >= 0; i--) {
    const row = dp[i];
    const nextRow = dp[i + 1];
    if (!row || !nextRow) continue;
    for (let j = m - 1; j >= 0; j--) {
      if (a[i] === b[j]) {
        row[j] = (nextRow[j + 1] ?? 0) + 1;
      } else {
        row[j] = Math.max(nextRow[j] ?? 0, row[j + 1] ?? 0);
      }
    }
  }

  const out: DiffPreviewLine[] = [];
  let i = 0;
  let j = 0;
  while (i < n && j < m) {
    if (a[i] === b[j]) {
      out.push({ kind: "context", oldLine: i + 1, newLine: j + 1, text: a[i] ?? "" });
      i++;
      j++;
    } else if ((dp[i + 1]?.[j] ?? 0) >= (dp[i]?.[j + 1] ?? 0)) {
      out.push({ kind: "removed", oldLine: i + 1, newLine: null, text: a[i] ?? "" });
      i++;
    } else {
      out.push({ kind: "added", oldLine: null, newLine: j + 1, text: b[j] ?? "" });
      j++;
    }
  }
  while (i < n) {
    out.push({ kind: "removed", oldLine: i + 1, newLine: null, text: a[i] ?? "" });
    i++;
  }
  while (j < m) {
    out.push({ kind: "added", oldLine: null, newLine: j + 1, text: b[j] ?? "" });
    j++;
  }
  return out;
}
