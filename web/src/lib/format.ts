import type {
  AgentProfileChangeView,
  Part,
  RunStatus,
  SpendLimit,
  StopReason,
  Usd,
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

/** One profile a `rebind` would apply: `agent_profiles.builder  Latest Opus on Claude Code -> GPT 6.2 Sol on Codex`. */
export function formatAgentProfileChange(change: AgentProfileChangeView): string {
  return `agent_profiles.${change.agent_profile}  ${change.from ?? "(not in this run)"} -> ${change.to}`;
}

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

/** In how many days a day of the week still says which one it is. */
const DAYS_OF_A_NAME = 6;

/** The day of an instant beside today's: `today`, `on Friday`, `on January 12`. */
export function formatDay(timestampMs: number, nowMs = Date.now()): string {
  const midnight = (at: number) => new Date(at).setHours(0, 0, 0, 0);
  const apart = Math.abs(midnight(timestampMs) - midnight(nowMs));
  if (apart === 0) return "today";
  const days = Math.round(apart / (24 * 60 * 60 * 1000));
  return `on ${new Date(timestampMs).toLocaleDateString(
    "en-US",
    days <= DAYS_OF_A_NAME ? { weekday: "long" } : { month: "long", day: "numeric" },
  )}`;
}

/** `18:00`, where the person is. */
export function formatTimeOfDay(timestampMs: number): string {
  return new Date(timestampMs).toLocaleTimeString("en-US", {
    hour: "2-digit",
    minute: "2-digit",
    hourCycle: "h23",
  });
}

/** When something comes, beside now: `at 18:00`, `on Friday at 18:00`. */
export function formatWhen(timestampMs: number, nowMs = Date.now()): string {
  const day = formatDay(timestampMs, nowMs);
  return `${day === "today" ? "" : `${day} `}at ${formatTimeOfDay(timestampMs)}`;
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

export const MICROS_IN_A_DOLLAR = 1_000_000;
const MICROS_IN_A_CENT = 10_000;
/** From here on an amount reads in whole dollars. */
const CENTS_OF_WHOLE_DOLLARS = 100_000;
const FIGURES_OF_A_COUNT = 3;
const COUNT_UNITS = [
  [1_000_000_000, "B"],
  [1_000_000, "M"],
  [1_000, "K"],
] as const;

/** The millionths of a dollar in an amount of the daemon, which add up without losing any. */
export function microsOf(amount: Usd): number {
  const [dollars = "0", decimals = ""] = amount.split(".");
  return Number(dollars) * MICROS_IN_A_DOLLAR + Number(decimals.padEnd(6, "0"));
}

/**
 * What was used, in dollars: `$3.95`, `<$0.01`, `$1,244`. Not the words of a meter, which the
 * daemon writes, nor a limit, which has the decimals its author wrote.
 */
export function formatDollars(micros: number): string {
  const whole = Math.round(micros);
  if (whole > 0 && whole < MICROS_IN_A_CENT) return "<$0.01";
  const cents = halfUp(whole, MICROS_IN_A_CENT);
  return cents < CENTS_OF_WHOLE_DOLLARS
    ? `$${Math.floor(cents / 100)}.${String(cents % 100).padStart(2, "0")}`
    : `$${formatCount(halfUp(whole, MICROS_IN_A_DOLLAR))}`;
}

/** A count of tokens in three figures: `950`, `35.2K`, `8.68M`. */
export function formatTokens(count: number): string {
  const whole = Math.round(count);
  const dropped = String(whole).length - FIGURES_OF_A_COUNT;
  if (dropped <= 0) return String(whole);
  const step = 10 ** dropped;
  const shown = halfUp(whole, step) * step;
  const [size, unit] = COUNT_UNITS.find(([size]) => shown >= size) ?? [1, ""];
  const decimals = Math.max(0, FIGURES_OF_A_COUNT - String(Math.floor(shown / size)).length);
  const figures = (shown / size).toLocaleString("en-US", {
    minimumFractionDigits: decimals,
    maximumFractionDigits: decimals,
  });
  return `${figures}${unit}`;
}

/** Every figure of a count, for a detail: `8,679,906`. */
export function formatCount(count: number): string {
  return Math.round(count).toLocaleString("en-US");
}

/**
 * A limit or a price in dollars, as its author writes it: `$25`, `$0.50`, `$0.0375`. Not what was
 * used, which always has its cents.
 */
export function writeDollars(micros: number): string {
  const dollars = Math.floor(micros / MICROS_IN_A_DOLLAR);
  const decimals = String(micros % MICROS_IN_A_DOLLAR)
    .padStart(6, "0")
    .replace(/0+$/, "");
  return `$${formatCount(dollars)}${decimals ? `.${decimals.padEnd(2, "0")}` : ""}`;
}

/** A limit in tokens, as its author writes it: `40M`, `1.5M`, `600K`, `8,679,906`. */
export function writeTokens(count: number): string {
  // A unit serves when two decimals of it say the whole count.
  const [size, unit] = COUNT_UNITS.find(
    ([size]) => count >= size && count % (size / 100) === 0,
  ) ?? [1, ""];
  return `${(count / size).toLocaleString("en-US", { maximumFractionDigits: 2 })}${unit}`;
}

/** What limits something: `$25`, `40M tokens`, `$25 or 40M tokens`. `null` for no limit. */
export function formatLimit({ cost, tokens }: SpendLimit): string | null {
  const amounts = [
    cost != null ? writeDollars(microsOf(cost)) : null,
    tokens != null ? `${writeTokens(tokens)} tokens` : null,
  ];
  return amounts.filter(Boolean).join(" or ") || null;
}

/** `amount` in units of `step`, a half of one rounded up. */
function halfUp(amount: number, step: number): number {
  return Math.floor((amount + step / 2) / step);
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
      return "Stopped by a person";
    // Its run says who reached it, in `limit_reached`.
    case "cap":
    case "project_limit":
      return "Stopped at a limit";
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
    case "claim":
    case "why":
    case "picture":
    case "look_first":
    case "outcomes":
    case "how":
    case "money":
    case "choices":
    case "risks":
    case "same":
    case "left_out":
    case "unchecked":
    case "findings":
      return part.kind;
    case "step":
      return `step:${part.step}`;
    case "change":
      return `change:${part.step}:${part.path}`;
    case "shape":
      return `shape:${part.name}`;
    case "proof":
      return `proof:${part.step}`;
    case "proof_file":
      return `proof_file:${part.step}:${part.path}`;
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

/** Whether the run is neither stopped nor over: it works, asks a person or waits for a day. */
export function isLive(status: RunStatus): boolean {
  return status === "waiting" || goesOnByItself(status);
}

/** Whether the run goes on with nobody to answer: it works, or a day has to come. */
export function goesOnByItself(status: RunStatus): boolean {
  return status === "running" || status === "held";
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

const DAY_MS = 86_400_000;
const DAYS_OF_A_WEEK = 7;

/** What the calendar and the clock of `zone`, or of this browser, show at `moment`. */
function onTheCalendar(moment: number, zone?: string) {
  const parts = new Intl.DateTimeFormat("en-US", {
    timeZone: zone,
    calendar: "gregory",
    numberingSystem: "latn",
    hourCycle: "h23",
    year: "numeric",
    month: "numeric",
    day: "numeric",
    hour: "numeric",
    minute: "numeric",
    second: "numeric",
  }).formatToParts(moment);
  const read = (of: Intl.DateTimeFormatPartTypes) =>
    Number(parts.find(({ type }) => type === of)?.value);
  const [year, hour, minute] = [read("year"), read("hour"), read("minute")];
  const midnight = Date.UTC(year, read("month") - 1, read("day"));
  const named = (part: "weekday" | "month") =>
    new Intl.DateTimeFormat("en-US", { [part]: "long", timeZone: "UTC" }).format(midnight);
  return {
    year,
    midnight,
    weekday: named("weekday"),
    day: `${read("day")} ${named("month")}`,
    clock: `${hour}:${String(minute).padStart(2, "0")}`,
    begins: hour + minute + read("second") === 0,
  };
}

/**
 * What a run held until `at` says to whoever reads it at `now`: `Resumes Friday at 9:30`. A day that
 * begins says no hour, and one a week away or more says its date.
 */
export function resumes(at: number, now: number, zone?: string): string {
  if (at <= now) return "Resumes any moment";
  const then = onTheCalendar(at, zone);
  const today = onTheCalendar(now, zone);
  const days = (then.midnight - today.midnight) / DAY_MS;
  const year = then.year === today.year ? "" : ` ${then.year}`;
  const date = `${then.weekday} ${then.day}${year}`;
  const near = ["today", "tomorrow"][days] ?? then.weekday;
  const day = days < DAYS_OF_A_WEEK ? near : date;
  return then.begins ? `Resumes ${day}` : `Resumes ${day} at ${then.clock}`;
}
