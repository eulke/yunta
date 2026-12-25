import { Link } from "@tanstack/react-router";
import { memo } from "react";
import { formatTokens } from "../../../lib/format";
import type { RunView, SessionAccounting, SessionView } from "../../../protocol/generated";
import { useMaintenanceState, usePolicyStatus } from "../../../protocol/queries";
import { formatUsdFromCents } from "../../health/healthData";
import { baselineCents } from "../../health/healthHistory";
import { ModelInUse, sessionInUse } from "../../models/ModelInUse";

interface Measured {
  readonly session: SessionView;
  readonly counts: SessionAccounting;
}

/** What the run spent, against its limit and by session. */
export const Usage = memo(function Usage({ run }: { run: RunView }) {
  const { weighted_tokens: spent, cap } = run.usage;
  const measured = run.sessions.flatMap((session) =>
    session.accounting ? [{ session, counts: session.accounting }] : [],
  );
  const sum = (count: (counts: SessionAccounting) => number) =>
    measured.reduce((total, { counts }) => total + count(counts), 0);
  const live = sum((counts) => counts.in_flight_weighted);
  const reserved = sum((counts) => counts.reserved_weighted ?? 0);
  const left = Math.max(0, cap - spent - live - reserved);
  const reports = run.route.nodes
    .filter((node) => node.in_walk)
    .flatMap((node) => Object.values(node.review_roles ?? {}));
  const passed = run.tasks.filter(({ status }) => status === "passed").length;
  const facts: readonly (readonly [string, string | null])[] = [
    ["Weighted tokens", formatTokens(spent)],
    ["Limit", cap > 0 ? `${formatTokens(cap)}, ${formatTokens(left)} left` : "None"],
    ["In progress", live > 0 ? formatTokens(live) : null],
    ["Reserved", reserved > 0 ? formatTokens(reserved) : null],
    ["Cost", useCostSays(spent)],
    ["Tasks", run.tasks.length > 0 ? `${passed} of ${run.tasks.length} passed` : null],
    [
      "Review reports",
      reports.length > 0
        ? `${reports.filter(Boolean).length} of ${reports.length} on this candidate`
        : null,
    ],
  ];
  return (
    <>
      <dl className="run-facts">
        {facts.map(([name, value]) =>
          value === null ? null : (
            <div key={name}>
              <dt>{name}</dt>
              <dd>{value}</dd>
            </div>
          ),
        )}
      </dl>
      {measured.some(({ counts }) => counts.uncertain) ? (
        <p className="run-line" data-tone="caution">
          A provider did not say what one of its turns spent, so the count can be higher.
        </p>
      ) : null}
      <p>
        <Link to="/health" className="run-link">
          Compare in Health
        </Link>
      </p>
      {measured.length > 0 ? <BySession measured={measured} head={run.head_commit} /> : null}
    </>
  );
});

/** The price of `tokens`, where the policy of this machine lets it show. */
function useCostSays(tokens: number): string {
  const { workspaceReady } = useMaintenanceState();
  const { data } = usePolicyStatus(workspaceReady);
  const policy = data?.policy;
  const shows =
    data !== undefined &&
    policy?.metrics_allowed !== false &&
    !policy?.metrics_groups_deny?.includes("economics");
  if (!shows) return "Not shown on this machine";
  if (tokens === 0) return "Nothing spent yet";
  return `About ${formatUsdFromCents(baselineCents(tokens))}, at $3 per million weighted tokens`;
}

const COUNTS: readonly (readonly [string, (one: Measured) => number | null | undefined])[] = [
  ["Visit", ({ session }) => session.visit],
  ["Turns", ({ counts }) => counts.turns],
  ["Repairs", ({ counts }) => counts.repair_turns],
  ["Weighted", ({ counts }) => counts.tokens.weighted_tokens],
  ["In progress", ({ counts }) => counts.in_flight_weighted],
  ["Reserved", ({ counts }) => counts.reserved_weighted],
  ["New input", ({ counts }) => counts.tokens.uncached_input],
  ["Cache read", ({ counts }) => counts.tokens.cache_read],
  ["Cache write", ({ counts }) => counts.tokens.cache_write],
  ["Output", ({ counts }) => counts.tokens.output],
  ["Reasoning", ({ counts }) => counts.reasoning],
];

function BySession({ measured, head }: { measured: readonly Measured[]; head: string }) {
  return (
    <section>
      <h3>By session</h3>
      <p className="run-quiet">
        The output of a finished turn counts its reasoning too. A dash is something the provider did
        not say.
      </p>
      {/* biome-ignore lint/a11y/noNoninteractiveTabindex: a keyboard scrolls what has the focus */}
      <section className="run-table" aria-label="Usage by session" tabIndex={0}>
        <table>
          <thead>
            <tr>
              <th>Task or step</th>
              <th>Model</th>
              {COUNTS.map(([name]) => (
                <th key={name}>{name}</th>
              ))}
              <th>Prompt bytes</th>
              <th>Tools / errors</th>
            </tr>
          </thead>
          <tbody>
            {measured.map((one) => {
              const { session, counts } = one;
              const { reviewed_commit: reviewed } = counts;
              return (
                <tr key={session.id}>
                  <th title={session.id}>
                    {counts.task ?? counts.review_role ?? session.node}
                    {reviewed && reviewed === head ? " · reviewed" : ""}
                    {counts.uncertain ? " · uncertain" : ""}
                  </th>
                  <td>
                    <ModelInUse of={sessionInUse(session)} />
                  </td>
                  {COUNTS.map(([name, count]) => (
                    <td key={name}>{count(one)?.toLocaleString() ?? "—"}</td>
                  ))}
                  <td title={partsSay(counts)}>{counts.prompt_bytes.toLocaleString()}</td>
                  <td>
                    {counts.tool_calls} / {counts.tool_errors}
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </section>
    </section>
  );
}

function partsSay({ prompt_parts: parts = {} }: SessionAccounting): string {
  return Object.entries(parts)
    .map(([part, bytes]) => `${part} ${bytes} bytes`)
    .join(", ");
}
