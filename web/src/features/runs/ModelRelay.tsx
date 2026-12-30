import { Link } from "@tanstack/react-router";
import { ArrowRightLeft, ChevronDown } from "lucide-react";
import { useContext, useId, useState } from "react";
import { useActiveProject } from "../../lib/project";
import { isMotionReduced } from "../../lib/ui-helpers";
import { AgentName } from "../models/AgentName";
import { ModelFigure } from "../models/ModelFigure";
import { type Along, type Relay, spokenFigure } from "../models/relay";
import { sessionSeat, spokenAgentProfile } from "../models/roleBinding";
import { OpenRows, useRunScreen } from "./runScreen";

/**
 * Where another model comes in: who stopped and who goes on, with what happened under it once a
 * person opens it.
 */
export function ModelRelay({
  id,
  relay: { figure, sentence, listOf, agent_profile: profile, icon, session },
  along,
  isNews,
}: {
  /** What tells it from every other relay on screen, the same when a person comes back to it. */
  id: string;
  relay: Relay;
  along: Along;
  /** Whether it happens while the person looks, so it moves as it comes. */
  isNews: boolean;
}) {
  const { live, fold, leavesBy } = useRunScreen();
  const { run } = live.model;
  const author = run?.sessions.find(({ id }) => id === session);
  const seat = author && sessionSeat(run, author);
  const binding = profile && seat?.agent_profile === profile ? seat.binding : null;
  const open = useContext(OpenRows).get(id) ?? false;
  const [isFresh] = useState(() => isNews && !isMotionReduced());
  const why = useId();
  return (
    <div
      className="run-said"
      data-along={along}
      data-fresh={isFresh}
      data-news={isNews || undefined}
    >
      <div id={relayId(id)} data-row={id} className="run-relay">
        <button
          type="button"
          aria-expanded={open}
          aria-controls={why}
          aria-label={`${spokenFigure(figure)}, ${figure.label}`}
          aria-description={
            profile && binding
              ? spokenAgentProfile({ name: profile, binding })
              : (profile ?? undefined)
          }
          onClick={(event) => fold(id, event.currentTarget, !open)}
        >
          <span className="run-relay-node">
            <ArrowRightLeft aria-hidden />
          </span>
          <span className="run-relay-words">
            {profile && <AgentName name={profile} icon={icon} binding={binding} />}
            <ModelFigure of={figure} />
            <span className="run-relay-label">
              {figure.label}
              <ChevronDown aria-hidden className="run-chevron" />
            </span>
          </span>
        </button>
        <p id={why} hidden={!open}>
          {sentence}
          {listOf && seat?.binding?.source !== "workflow" ? (
            <>
              {" "}
              <WhoTakesOver
                of={listOf}
                project={live.model.run?.project ?? null}
                workspace={live.model.run?.target?.workspace}
                onLeave={() => leavesBy(id)}
              />
            </>
          ) : null}
        </p>
      </div>
    </div>
  );
}

/** The id on the page of the relay `id`. */
export function relayId(id: string): string {
  return `relay-${id}`;
}

/** The way to the list of the profile `of`, in the Settings of the project of the run. */
function WhoTakesOver({
  of,
  project: ofTheRun,
  workspace,
  onLeave,
}: {
  of: string;
  project: string | null;
  workspace: string | null | undefined;
  onLeave: () => void;
}) {
  const { activeProject, setActiveProject } = useActiveProject();
  const project = ofTheRun === "default" ? null : ofTheRun;
  return (
    <Link
      to="/settings/$scope"
      params={{ scope: "execution" }}
      search={{ layer: "project", takes_over_from: of }}
      hash="profiles"
      onClick={() => {
        onLeave();
        // Settings writes the project in use, and a run can be of another one.
        if (project !== activeProject) setActiveProject(project, workspace);
      }}
    >
      Choose who takes over
    </Link>
  );
}
