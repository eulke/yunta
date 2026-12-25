import type {
  DecisionMenuEntry,
  Part,
  RunnerChangeView,
  RunStatus,
  RunView,
  StopReason,
} from "../protocol/generated";

const CROCKFORD_ALPHABET = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/** As many letters as git itself shows, which tell the commits of a repository apart. */
const SHORT_COMMIT = 7;

/** Decodes the UTC epoch millisecond timestamp prefix from a Crockford Base32 ULID. */
export function decodeUlidTimestampMs(id: string): number | null {
  if (id.length < 10) return null;
  let ts = 0;
  for (let i = 0; i < 10; i++) {
    const ch = id.charAt(i).toUpperCase();
    const digit = CROCKFORD_ALPHABET.indexOf(ch);
    if (digit < 0) return null;
    ts = ts * 32 + digit;
  }
  return Number.isFinite(ts) && ts > 0 ? ts : null;
}

/** `text` with a capital first. */
export function capital(text: string): string {
  return text.charAt(0).toUpperCase() + text.slice(1);
}

/**
 * The words an option reads as, in sentence case as the thread says the one that was taken: the
 * engine's `label` when the view carries one, else its id (`changes_requested` reads
 * `Changes requested`).
 */
export function formatOptionLabel(entry: Pick<DecisionMenuEntry, "option" | "label">): string {
  const words = entry.label || entry.option.replaceAll(/[_-]+/g, " ").trim() || entry.option;
  return capital(words);
}

/** One runner a `rebind` would apply: `runners.builder  Latest Opus on Claude Code -> GPT 6.2 Sol on Codex`. */
export function formatRunnerChange(change: RunnerChangeView): string {
  return `runners.${change.runner}  ${change.from ?? "(not in this run)"} -> ${change.to}`;
}

/** The first letters of a commit, enough to know it by. */
export function shortCommit(commit: string): string {
  return commit.slice(0, SHORT_COMMIT);
}

export function shortRunId(runId: string): string {
  const trimmed = runId.trim();
  if (trimmed.length <= 6) {
    return trimmed;
  }
  return trimmed.slice(-6);
}

export function formatRelativeAge(
  timestampMs: number | null | undefined,
  nowMs = Date.now(),
): string {
  if (timestampMs === null || timestampMs === undefined || !Number.isFinite(timestampMs)) {
    return "just now";
  }
  const diffSec = Math.max(0, Math.floor((nowMs - timestampMs) / 1000));
  if (diffSec < 45) {
    return "just now";
  }
  const diffMin = Math.floor(diffSec / 60);
  if (diffMin < 60) {
    return `${diffMin}m ago`;
  }
  const diffHr = Math.floor(diffMin / 60);
  if (diffHr < 24) {
    return `${diffHr}h ago`;
  }
  const diffDay = Math.floor(diffHr / 24);
  return `${diffDay}d ago`;
}

export function formatRelativeExpiry(
  expiresAtMs: number | null | undefined,
  nowMs = Date.now(),
): string {
  if (expiresAtMs === null || expiresAtMs === undefined || !Number.isFinite(expiresAtMs)) {
    return "";
  }
  const deltaSec = Math.round((expiresAtMs - nowMs) / 1000);
  if (deltaSec <= 0) {
    return `Expired ${formatRelativeAge(expiresAtMs, nowMs)}`;
  }
  if (deltaSec < 60) {
    return `Expires in ${deltaSec}s`;
  }
  const mins = Math.round(deltaSec / 60);
  if (mins < 60) {
    return `Expires in ${mins}m`;
  }
  const hrs = Math.round(mins / 60);
  if (hrs < 24) {
    return `Expires in ${hrs}h`;
  }
  return `Expires in ${Math.round(hrs / 24)}d`;
}

export function formatUptime(secs: number): string {
  if (secs < 60) {
    return `${secs}s`;
  }
  const mins = Math.floor(secs / 60);
  if (mins < 60) {
    return `${mins}m ${secs % 60}s`;
  }
  const hrs = Math.floor(mins / 60);
  if (hrs < 24) {
    return `${hrs}h ${mins % 60}m`;
  }
  const days = Math.floor(hrs / 24);
  return `${days}d ${hrs % 24}h`;
}

export function formatTokens(count: number): string {
  if (count >= 1_000_000) {
    return `${(count / 1_000_000).toFixed(2)}M`;
  }
  if (count >= 1_000) {
    return `${(count / 1_000).toFixed(1)}k`;
  }
  return String(count);
}

export function formatBytes(bytes: number): string {
  if (bytes >= 1024 * 1024 * 1024) {
    return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GiB`;
  }
  if (bytes >= 1024 * 1024) {
    return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
  }
  if (bytes >= 1024) {
    return `${(bytes / 1024).toFixed(1)} KiB`;
  }
  return `${bytes} B`;
}

export function formatStopReason(reason: StopReason | null | undefined): string | null {
  if (!reason) {
    return null;
  }
  switch (reason.kind) {
    case "person":
      return "Stopped by person";
    case "cap":
      return `Hit ${reason.cap} cap`;
    case "provider_limit":
      return `Provider rate limit until ${new Date(reason.come_back_at).toLocaleTimeString()}`;
    case "engine_fault":
      return `Engine fault (${reason.fault_id})`;
  }
}

export function partKey(part: Part): string {
  switch (part.kind) {
    case "decision":
    case "plan":
    case "choices":
    case "out_of_scope":
    case "risks":
    case "findings":
      return part.kind;
    case "task":
      return `task:${part.task}`;
    case "change":
      return `change:${part.task}:${part.path}`;
    case "shape":
      return `shape:${part.name}`;
    case "proof":
      return `proof:${part.task}`;
    case "proof_file":
      return `proof_file:${part.task}:${part.path}`;
    case "choice":
      return `choice:${part.id}`;
    case "finding":
      return `finding:${part.id}`;
    case "changed_file":
      return `changed_file:${part.path}`;
    case "shown":
      return `shown:${part.index}`;
    case "qualified_shown":
      return `qualified:${part.index}:${partKey(part.inner)}`;
  }
}

export type RunGroupKey = "needs_you" | "running" | "stopped" | "finished_closed";

export const RUN_GROUP_ORDER: readonly RunGroupKey[] = [
  "needs_you",
  "running",
  "stopped",
  "finished_closed",
];

export const RUN_GROUP_LABELS: Record<RunGroupKey, string> = {
  needs_you: "Needs you",
  running: "Running",
  stopped: "Stopped",
  finished_closed: "Finished / Closed",
};

export function runGroupForStatus(status: RunStatus): RunGroupKey {
  switch (status) {
    case "waiting":
      return "needs_you";
    case "running":
      return "running";
    case "stopped":
      return "stopped";
    case "finished":
    case "closed":
      return "finished_closed";
  }
}

export function groupRuns(runs: readonly RunView[]): Record<RunGroupKey, RunView[]> {
  const groups: Record<RunGroupKey, RunView[]> = {
    needs_you: [],
    running: [],
    stopped: [],
    finished_closed: [],
  };
  for (const run of runs) {
    groups[runGroupForStatus(run.status)].push(run);
  }
  return groups;
}

export function inferLanguageFromPath(path: string): string {
  const lower = path.toLowerCase();
  if (lower.endsWith(".rs")) return "rust";
  if (lower.endsWith(".tsx")) return "tsx";
  if (lower.endsWith(".ts") || lower.endsWith(".mts") || lower.endsWith(".cts"))
    return "typescript";
  if (
    lower.endsWith(".js") ||
    lower.endsWith(".mjs") ||
    lower.endsWith(".cjs") ||
    lower.endsWith(".jsx")
  ) {
    return "javascript";
  }
  if (lower.endsWith(".yaml") || lower.endsWith(".yml")) return "yaml";
  if (lower.endsWith(".json")) return "json";
  if (lower.endsWith(".md") || lower.endsWith(".mdx")) return "markdown";
  if (lower.endsWith(".sh") || lower.endsWith(".bash") || lower.endsWith(".zsh"))
    return "shellscript";
  if (lower.endsWith(".py")) return "python";
  if (lower.endsWith(".go")) return "go";
  if (lower.endsWith(".sql")) return "sql";
  if (lower.endsWith(".toml")) return "toml";
  if (lower.endsWith(".diff") || lower.endsWith(".patch")) return "diff";
  return "text";
}
