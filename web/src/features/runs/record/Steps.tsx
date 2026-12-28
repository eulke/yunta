import { Link } from "@tanstack/react-router";
import { memo, useState } from "react";
import { ErrorBanner } from "../../../components/StateNotice";
import type { Event, NodeRouteView, RunThread, RunView } from "../../../protocol/generated";
import { useRunEvents, useWorkflowGraph } from "../../../protocol/queries";
import { ExplainedFigure } from "../../models/ModelFigure";
import { stepAgents } from "../../models/relay";
import {
  decidedAt,
  decisionCame,
  failedAttempt,
  stepSays,
  stepsFacts,
  stepsInOrder,
  taskSays,
  visitsSay,
} from "../recordWords";
import { useRunScreen } from "../runScreen";
import { Facts } from "./Facts";
import { StepsMap } from "./StepsMap";

/** Every step of the workflow, the ones the run left out too, and what became of each. */
export const Steps = memo(function Steps({
  run,
  thread,
}: {
  run: RunView;
  /** `null` until it is read: it names what was decided, and each step leads to its place in it. */
  thread: RunThread | null;
}) {
  const events = useRunEvents(run.id).data?.items ?? [];
  const graph = useWorkflowGraph(null, run.id);
  const [map, setMap] = useState(false);
  const facts = stepsFacts(run);
  return (
    <>
      {facts.length > 0 ? <Facts facts={facts} /> : null}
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
        {stepsInOrder(run).map((step) => (
          <OneStep key={step.path} step={step} run={run} thread={thread} events={events} />
        ))}
      </ol>
      {run.tasks.length > 0 ? (
        <section>
          <h3>
            Tasks <span>{run.tasks.length}</span>
          </h3>
          <ul className="run-items">
            {run.tasks.map((task) => (
              <li key={task.id}>
                {task.title}
                <small>{taskSays(task)}</small>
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
            {run.failures.map((failure) => {
              const { title, says } = failedAttempt(failure);
              return (
                <li key={`${title}:${failure.at}`}>
                  {title}
                  <small>
                    {new Date(failure.at).toLocaleString()} · {says}
                  </small>
                </li>
              );
            })}
          </ul>
        </section>
      ) : null}
    </>
  );
});

function OneStep({
  step,
  run,
  thread,
  events,
}: {
  step: NodeRouteView;
  run: RunView;
  thread: RunThread | null;
  events: readonly Event[];
}) {
  const { path } = step;
  const { live, goTo } = useRunScreen();
  const entry = live.model.entryOf(path);
  const visits = visitsSay(path, events);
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
      <small>{stepSays(run, step)}</small>
      {stepAgents(run.sessions, step).map(({ role, figure }) => (
        <small key={role} className="run-step-agent">
          {role === null ? null : <span>{role} </span>}
          <ExplainedFigure of={figure} />
        </small>
      ))}
      {visits ? <small>{visits}</small> : null}
      {decisions.map((decision) => (
        <small key={decision.id}>
          <Link
            to="/runs/$runId/decisions/$decisionId"
            params={{ runId: run.id, decisionId: decision.id }}
            className="run-link"
          >
            {decisionCame(decision, thread?.entries ?? [])}
          </Link>
          {decidedAt(decision.id, events)}
        </small>
      ))}
    </li>
  );
}
