// What an organization lets each of its projects use, and the one closest to it in a day and in a
// month.

import { AmountInput, AmountRow } from "../../components/AmountRow";
import { LevelMark, MeterAmount, UsageBar } from "../../components/UsageMeter";
import { type AmountKind, amountError, amountOf, writeAmount } from "../../lib/amounts";
import { formatDollars, formatTokens, MICROS_IN_A_DOLLAR, microsOf } from "../../lib/format";
import type { OrgPolicy, PolicyStatusView, ProjectUsageView } from "../../protocol/generated";
import { PRICES_HIDDEN } from "../runs/usageWords";

const LINES = [
  {
    name: "Each run, at most",
    about:
      "What a run of any project may use, whatever limit the run has. Set a cost, tokens, or both: the run stops at whichever it reaches first. Empty is no limit.",
    money: "max_cost_per_run",
    tokens: "max_tokens_per_run",
    period: null,
  },
  {
    name: "Each day",
    about:
      "What each project may use in a day, which starts at midnight UTC. Set a cost, tokens, or both: the project stops at whichever it reaches first. Empty is no limit. The bar is the project closest to it.",
    money: "max_cost_per_day",
    tokens: "max_tokens_per_day",
    period: { of: "today", says: "today" },
  },
  {
    name: "Each month",
    about:
      "What each project may use in a month, which starts at midnight UTC of its first day. Set a cost, tokens, or both: the project stops at whichever it reaches first. Empty is no limit. The bar is the project closest to it.",
    money: "max_cost_per_month",
    tokens: "max_tokens_per_month",
    period: { of: "this_month", says: "this month" },
  },
] as const;

const MEASURES = [
  ["money", "Cost"],
  ["tokens", "Tokens"],
] as const;

type OrganizationLimit = (typeof LINES)[number][AmountKind];
/** What a person writes in each field, before it is an amount. */
export type WrittenLimits = Partial<Record<OrganizationLimit, string>>;

const KINDS = new Map<OrganizationLimit, AmountKind>(
  LINES.flatMap((line) => MEASURES.map(([kind]) => [line[kind], kind] as const)),
);

function kindOf(limit: OrganizationLimit): AmountKind {
  return KINDS.get(limit) ?? "tokens";
}

function limitError(limit: OrganizationLimit, raw: string | undefined): string | undefined {
  return raw?.trim() ? amountError(raw, kindOf(limit)) : undefined;
}

export function hasLimitError(written: WrittenLimits): boolean {
  return [...KINDS.keys()].some((limit) => limitError(limit, written[limit]) !== undefined);
}

/**
 * The limit as the policy keeps it. An empty text is no limit, and one that is no amount yet leaves
 * the policy as it was.
 */
export function limitWritten(limit: OrganizationLimit, raw: string): Partial<OrgPolicy> {
  if (!raw.trim()) return { [limit]: undefined };
  const kind = kindOf(limit);
  const amount = amountOf(raw, kind);
  if (!amount) return {};
  return { [limit]: kind === "money" ? String(amount / MICROS_IN_A_DOLLAR) : amount };
}

export function OrganizationLimits({
  policy,
  written,
  status,
  disabled,
  onWrite,
}: {
  policy: OrgPolicy;
  written: WrittenLimits;
  status: Pick<PolicyStatusView, "today" | "this_month" | "prices_hidden">;
  disabled: boolean;
  onWrite: (limit: OrganizationLimit, raw: string) => void;
}) {
  const measures = MEASURES.filter(([kind]) => !(status.prices_hidden && kind === "money"));
  return (
    <section aria-labelledby="organization-limits" className="min-w-0">
      <h3 id="organization-limits" className="text-body font-medium text-ink-primary">
        Limits
      </h3>
      {status.prices_hidden ? (
        <p className="mt-1 text-caption text-ink-muted">{PRICES_HIDDEN}</p>
      ) : null}
      <div className="divide-y divide-border-subtle">
        {LINES.map((line) => (
          <AmountRow
            key={line.name}
            name={line.name}
            about={line.about}
            fields={measures.map(([kind, label]) => {
              const limit = line[kind];
              const amount = policy[limit];
              const raw =
                written[limit] ?? (amount == null ? "" : writeAmount(String(amount), kind));
              return (
                <AmountInput
                  key={kind}
                  row={line.name}
                  label={label}
                  kind={kind}
                  value={raw}
                  placeholder="No limit"
                  disabled={disabled}
                  error={limitError(limit, raw)}
                  onChange={(next) => onWrite(limit, next)}
                />
              );
            })}
          >
            {line.period ? (
              <ClosestProject used={status[line.period.of]} period={line.period.says} />
            ) : null}
          </AmountRow>
        ))}
      </div>
    </section>
  );
}

/** `shop used $47.50 of $100 today, $9.10 of it in progress`, with its bar. */
function ClosestProject({
  used,
  period,
}: {
  used: ProjectUsageView | null | undefined;
  period: string;
}) {
  if (!used) return null;
  const { project, meter } = used;
  const { in_progress: working, measure } = meter;
  const inProgress =
    measure === "cost"
      ? microsOf(working.cost) > 0 && formatDollars(microsOf(working.cost))
      : working.tokens > 0 && formatTokens(working.tokens);
  return (
    <div className="space-y-2">
      <UsageBar of={meter} size="line" name={`${project} ${period}`} />
      <p className="flex flex-wrap items-center gap-x-1.5 text-label tabular-nums text-ink-muted">
        <LevelMark level={meter.level} />
        <span>
          {project} used <MeterAmount of={meter} /> {period}
          {inProgress ? `, ${inProgress} of it in progress` : ""}
        </span>
      </p>
    </div>
  );
}
