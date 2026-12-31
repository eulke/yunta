import { Link } from "@tanstack/react-router";
import { memo, useState } from "react";
import { Filled } from "../../../components/count/Total";
import { Visits } from "../../../components/count/Visits";
import { ErrorBanner } from "../../../components/StateNotice";
import { STEPS } from "../../../lib/breakdown";
import { ordinal } from "../../../lib/visits";
import type {
  Event,
  NodeRouteView,
  RunThread,
  RunView,
  VisitLine,
} from "../../../protocol/generated";
import { useRunEvents, useWorkflowGraph } from "../../../protocol/queries";
import { AgentName } from "../../models/AgentName";
import { ExplainedFigure } from "../../models/ModelFigure";
import { stepAgents } from "../../models/relay";
import {
  decidedAt,
  decisionCame,
  PLAN_STEPS,
  stepSays,
  stepsFacts,
  stepsInOrder,
  taskSays,
  visitsOf,
} from "../recordWords";
import { useRunScreen } from "../runScreen";
import { tasksOf } from "../runView";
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
            {PLAN_STEPS} <Filled counts={tasksOf(run)} noun={STEPS} />
          </h3>
          <ul className="run-items">
            {run.tasks.map((task) => (
              <li key={task.id}>
                {task.title}
                <small>{taskSays(run, task)}</small>
              </li>
            ))}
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
  const visits = thread ? visitsOf(thread, path) : [];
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
        <Visits sign={step.sign} />
      </p>
      <small>{stepSays(run, step)}</small>
      {stepAgents(run.sessions, step).map(
        ({ role, agent_profile: profile, icon, seat, figure }) => (
          <small key={role} className="run-step-agent">
            {role && role !== profile && role !== seat?.binding?.role && <span>{role} </span>}
            {seat?.binding && (
              <AgentName name={seat.agent_profile} icon={seat.icon} binding={seat.binding} />
            )}
            {profile && (!seat?.binding || profile !== seat.agent_profile) && (
              <span>
                {seat?.binding && "Ran as "}
                <AgentName name={profile} icon={icon} />
              </span>
            )}{" "}
            <ExplainedFigure of={figure} />
          </small>
        ),
      )}
      {visits.length > 0 ? (
        <ol className="run-record-times">
          {visits.map((visit) => (
            <OneVisit key={visit.number} visit={visit} />
          ))}
        </ol>
      ) : null}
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

/** `2nd  failed · exit 1 · after fix`, and when it began. */
function OneVisit({ visit: { number, went, more, started } }: { visit: VisitLine }) {
  const at = new Date(started.at);
  return (
    <li>
      <span>{ordinal(number)}</span>
      <span>
        <b>{went}</b>
        {more.map((said) => ` · ${said}`)}
      </span>
      <span>
        <time dateTime={at.toISOString()} title={at.toLocaleString()}>
          {at.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" })}
        </time>
        {` · event ${started.seq}`}
      </span>
    </li>
  );
}
