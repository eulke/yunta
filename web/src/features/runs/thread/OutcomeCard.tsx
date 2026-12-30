import { Link } from "@tanstack/react-router";
import { GitFork } from "lucide-react";
import { useContext } from "react";
import { shortCommit } from "../../../lib/format";
import { useActiveProject } from "../../../lib/project";
import { hasMinimumRole } from "../../../protocol/client";
import type { ThreadEntryBody } from "../../../protocol/generated";
import { runDestination } from "../../../protocol/queries";
import { useRunScreen } from "../runScreen";
import { outcomeRows } from "../runWindow";
import { useRun } from "../useLiveRun";
import { BuilderContext } from "../WorkflowBuilder";
import { WorkflowResult } from "../WorkflowDraftSave";

export function OutcomeCard({
  outcome,
}: {
  outcome: Extract<ThreadEntryBody, { kind: "outcome" }>;
}) {
  const { open, live } = useRunScreen();
  const builder = useContext(BuilderContext);
  const run = useRun(live);
  const { setActiveProject } = useActiveProject();
  const { pull_request: pullRequest, receipt } = outcome;
  const headline = builder?.accepted ? "Workflow draft accepted" : outcome.headline;
  return (
    <section className="run-card" aria-label={headline}>
      <header>
        <h2>{headline}</h2>
        {pullRequest ? <span>pull request #{pullRequest.number}</span> : null}
        {receipt ? (
          <button
            type="button"
            className="run-link"
            onClick={() => open({ kind: "record", section: "receipt" })}
          >
            Receipt
          </button>
        ) : null}
      </header>
      <dl className="run-facts">
        {outcomeRows(outcome).map(([name, value]) => (
          <div key={name}>
            <dt>{name}</dt>
            <dd>
              {name === "Pull request" && pullRequest ? (
                <a className="run-link" href={pullRequest.url} target="_blank" rel="noreferrer">
                  {value}
                </a>
              ) : name === "Commit" ? (
                <code title={value}>{shortCommit(value)}</code>
              ) : name === "Branch" ? (
                <code>{value}</code>
              ) : (
                value
              )}
            </dd>
          </div>
        ))}
      </dl>
      {run?.status === "finished" &&
        (builder ? (
          <WorkflowResult builder={builder} />
        ) : hasMinimumRole(live.model.role, "runner") &&
          run.route.nodes.some((node) => node.visits > 0) ? (
          <Link
            className="run-link run-build-from"
            to="/editor"
            search={{ fromRun: run.id }}
            onClick={() => {
              const { activeProject, activeWorkspace } = runDestination(run);
              setActiveProject(activeProject, activeWorkspace);
            }}
          >
            <GitFork aria-hidden size={15} /> Build from this run
          </Link>
        ) : null)}
    </section>
  );
}
