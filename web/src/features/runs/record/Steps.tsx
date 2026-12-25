import { Link } from "@tanstack/react-router";
import { memo, useState } from "react";
import { ErrorBanner } from "../../../components/StateNotice";
import { shortCommit } from "../../../lib/format";
import type { Event, NodeRouteView, RunView } from "../../../protocol/generated";
import { useRunEvents, useWorkflowGraph } from "../../../protocol/queries";
import { ModelInUse } from "../../models/ModelInUse";
import { useRunScreen } from "../runScreen";
import { agentsOf, stepState } from "../runView";
import { StepsMap } from "./StepsMap";

/** Every step of the workflow, the ones the run left out too, and what became of each. */
export const Steps = memo(function Steps({ run }: { run: RunView }) {
  const events = useRunEvents(run.id).data?.items ?? [];
  const graph = useWorkflowGraph(null, run.id);
  const [map, setMap] = useState(false);
  const steps = inTheOrderOfTheRail(run);
  return (
    <>
      {graph.isError ? (
        <ErrorBanner error={graph.error} onRetry={() => void graph.refetch()} />
      ) : null}
      {graph.data && graph.data.nodes.length > 1 ? (
        <button
          type="button"
          className="run-button run-small"
          aria-expanded={map}
          onClick={() => setMap(!map)}
        >
          {map ? "Hide the map" : "Show the map"}
        </button>
      ) : null}
      {map && graph.data ? <StepsMap graph={graph.data} run={run} /> : null}
      <ol className="run-steps">
        {steps.map((step) => (
          <OneStep key={step.path} step={step} run={run} events={events} />
        ))}
      </ol>
      {run.tasks.length > 0 ? (
        <section>
          <h3>
            Tasks <span>{run.tasks.length}</span>
          </h3>
          <ul className="run-items">
            {run.tasks.map(({ id, title, status, commit }) => (
              <li key={id}>
                {title}
                <small>
                  {[id, status, commit && shortCommit(commit)].filter(Boolean).join(" · ")}
                </small>
              </li>
            ))}
          </ul>
        </section>
      ) : null}
      {run.failures?.length ? (
        <section>
          <h3>
            Failed attempts <span>{run.failures.length}</span>
          </h3>
          <ul className="run-items">
            {run.failures.map(({ at, node, visit, kind, exit_code: exit }) => (
              <li key={`${node}:${visit}:${at}`}>
                {node} · attempt {visit}
                <small>
                  {new Date(at).toLocaleString()} · {kind.replaceAll("_", " ")}
                  {exit == null ? "" : ` · exit ${exit}`}
                </small>
              </li>
            ))}
          </ul>
        </section>
      ) : null}
    </>
  );
});

/** The steps as the rail of the window has them, and after them the ones it leaves out. */
function inTheOrderOfTheRail({ route: { nodes, stops = [] } }: RunView): NodeRouteView[] {
  const order = ({ path }: NodeRouteView) => {
    const at = stops.findIndex(({ node }) => node === path);
    return at < 0 ? stops.length : at;
  };
  return nodes.toSorted((one, other) => order(one) - order(other));
}

function OneStep({
  step,
  run,
  events,
}: {
  step: NodeRouteView;
  run: RunView;
  events: readonly Event[];
}) {
  const { path, visits, excluded_reason: why } = step;
  const { live, goTo } = useRunScreen();
  const entry = live.model.entryOf(path);
  const began = events.flatMap(({ seq, body }) =>
    body.kind === "node_started" && body.node === path ? [{ visit: body.visit, seq }] : [],
  );
  const decisions = run.decisions.filter(({ node }) => node === path);
  return (
    <li>
      <p>
        {entry ? (
          <button type="button" className="run-link" onClick={() => goTo(entry)}>
            {path}
          </button>
        ) : (
          <b>{path}</b>
        )}
      </p>
      <small>
        {[stepState(run, path), visits > 1 ? `${visits} visits` : "", why ?? ""]
          .filter(Boolean)
          .join(" · ")}
      </small>
      {agentsOf(run, step).map(({ role, model }) => (
        <small key={role}>
          {role === null ? null : <span>{role} </span>}
          <ModelInUse of={model} />
        </small>
      ))}
      {began.length > 1 ? (
        <small>{began.map(({ visit, seq }) => `Visit ${visit} at event ${seq}`).join(" · ")}</small>
      ) : null}
      {decisions.map(({ id, open, resolved_option: option }) => (
        <small key={id}>
          <Link
            to="/runs/$runId/decisions/$decisionId"
            params={{ runId: run.id, decisionId: id }}
            className="run-link"
          >
            {open ? "Open decision" : `Decided: ${option ?? "closed"}`}
          </Link>
          {resolvedAt(events, id)}
        </small>
      ))}
    </li>
  );
}

function resolvedAt(events: readonly Event[], decision: string): string {
  const resolved = events.find(
    ({ body }) => body.kind === "decision_resolved" && body.decision === decision,
  );
  return resolved ? ` at event ${resolved.seq}` : "";
}
