import { Link } from "@tanstack/react-router";
import { memo } from "react";
import type { RunView } from "../../../protocol/generated";
import { useMaintenanceState, usePolicyStatus } from "../../../protocol/queries";
import { ModelFigure } from "../../models/ModelFigure";
import { alone, figureOf } from "../../models/relay";
import { grouped } from "../../models/words";
import {
  COUNT_NAMES,
  SENTENCES,
  type SessionCounts,
  sessionCounts,
  usageFacts,
} from "../recordWords";
import { Facts } from "./Facts";

/** What the run spent, against its limit and by session. */
export const Usage = memo(function Usage({ run }: { run: RunView }) {
  const measured = sessionCounts(run);
  return (
    <>
      <Facts facts={usageFacts(run, usePriceShows())} />
      {measured.some(({ marks }) => marks.includes("uncertain")) ? (
        <p className="run-line" data-tone="caution">
          {SENTENCES.uncertain}
        </p>
      ) : null}
      <p>
        <Link to="/health" className="run-link">
          Compare in Health
        </Link>
      </p>
      {measured.length > 0 ? <BySession measured={measured} /> : null}
    </>
  );
});

/** Whether the policy of this machine lets a price show, or `null` until it is read. */
function usePriceShows(): boolean | null {
  const { workspaceReady } = useMaintenanceState();
  const { data, isError } = usePolicyStatus(workspaceReady);
  if (isError) return false;
  if (!data) return null;
  const { metrics_allowed: allowed, metrics_groups_deny: denied } = data.policy;
  return allowed !== false && !denied?.includes("economics");
}

/** The calls of a session and the ones that failed share a column, after its prompt. */
const COLUMNS = COUNT_NAMES.filter((name) => name !== "Tools" && name !== "Tool errors");

function BySession({ measured }: { measured: readonly SessionCounts[] }) {
  return (
    <section>
      <h3>By session</h3>
      <p className="run-quiet">
        {SENTENCES.output_counts_reasoning} A dash is something the provider did not say.
      </p>
      {/* biome-ignore lint/a11y/noNoninteractiveTabindex: a keyboard scrolls what has the focus */}
      <section className="run-table" aria-label="Usage by session" tabIndex={0}>
        <table>
          <thead>
            <tr>
              <th>Task or step</th>
              <th>Model</th>
              {COLUMNS.map((name) => (
                <th key={name}>{name}</th>
              ))}
              <th>Prompt bytes</th>
              <th>Tools / errors</th>
            </tr>
          </thead>
          <tbody>
            {measured.map(({ session, accounting, about, marks, counts, prompt }) => (
              <tr key={session.id}>
                <th title={session.id}>{[about, ...marks].join(" · ")}</th>
                <td>
                  <ModelFigure of={figureOf(alone(session))} />
                </td>
                {COLUMNS.map((name) => (
                  <td key={name}>{shown(counts[COUNT_NAMES.indexOf(name)])}</td>
                ))}
                <td title={prompt}>{grouped(accounting.prompt_bytes)}</td>
                <td>
                  {accounting.tool_calls} / {accounting.tool_errors}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </section>
    </section>
  );
}

function shown(count: number | null | undefined): string {
  return count == null ? "—" : grouped(count);
}
