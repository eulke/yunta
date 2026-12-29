import { TriangleAlert } from "lucide-react";
import { useState } from "react";
import { RouteRail } from "../../components/RouteRail";
import { repositoryName } from "../../components/RunTarget";
import { Words } from "../../components/Words";
import { formatWhen } from "../../lib/format";
import { useNow } from "../../lib/useNow";
import type { RunTarget } from "../../protocol/generated";
import type { Draft } from "./draft";
import { IT_RESETS, type LowPlans } from "./limit";
import { DETAILS, HIDE_DETAILS } from "./newRun";

/**
 * What the run does, before it does it: its sentence, where it may write, its route and what to
 * know before it starts.
 */
export function Outline({ draft }: { draft: Draft }) {
  const [detailed, setDetailed] = useState(false);
  const outline = draft.model.outline();
  const now = useNow();
  const lowPlans = draft.model.lowPlans(now);
  const warnings = draft.model.warnings(now);
  if (!outline && !lowPlans && warnings.length === 0) {
    return draft.isChecking() ? (
      <div className="run-outline run-outline-coming" aria-hidden />
    ) : null;
  }
  const target = draft.model.report()?.target;
  return (
    <div className="run-outline">
      {outline ? (
        <>
          <p>
            {outline.summary}{" "}
            {target ? (
              <button type="button" aria-expanded={detailed} onClick={() => setDetailed(!detailed)}>
                {detailed ? HIDE_DETAILS : DETAILS}
              </button>
            ) : null}
          </p>
          {target && detailed ? <Details target={target} /> : null}
          <RouteRail stops={outline.stops} />
        </>
      ) : null}
      {lowPlans ? <LowPlansNotice of={lowPlans} now={now} /> : null}
      {warnings.map((warning) => (
        <p key={warning} className="run-warning">
          <TriangleAlert aria-hidden />
          <span>
            <Words of={warning} />
          </span>
        </p>
      ))}
    </div>
  );
}

/** The plans that may not have room for the run. A person can start all the same. */
function LowPlansNotice({ of: { plans, text }, now }: { of: LowPlans; now: number }) {
  return (
    <div className="low-plans">
      {plans.map(({ says, resetsAt }) => (
        <p key={says}>
          <TriangleAlert aria-hidden />
          <span>
            {says}
            {resetsAt === null ? null : ` ${IT_RESETS} ${formatWhen(resetsAt, now)}.`}
          </span>
        </p>
      ))}
      <p>{text}</p>
    </div>
  );
}

function Details({ target }: { target: RunTarget }) {
  const kept = target.protected_paths ?? [];
  return (
    <dl>
      <dt>Writes</dt>
      <dd>{writes(target)}</dd>
      {kept.length > 0 ? (
        <>
          <dt>Protected</dt>
          <dd>{kept.join(", ")}</dd>
        </>
      ) : null}
      <dt>Repository</dt>
      <dd title={target.repository_id}>{repositoryName(target)}</dd>
    </dl>
  );
}

function writes({ writable_paths: paths, dynamic_scope: dynamic }: RunTarget): string {
  if (paths.length === 0) return dynamic ? "Selected at runtime" : "Nothing";
  const named = paths.includes("**") ? "Any file in its worktree" : paths.join(", ");
  return dynamic ? `${named} + runtime paths` : named;
}
