import { Link } from "@tanstack/react-router";
import { ArrowRightLeft, ChevronRight } from "lucide-react";
import { useId, useState } from "react";
import { useActiveProject } from "../../lib/project";
import { isMotionReduced } from "../../lib/ui-helpers";
import type { RunView } from "../../protocol/generated";
import { ModelFigure } from "../models/ModelFigure";
import { type Relay, spokenFigure } from "../models/relay";

/** How the dashed line goes on under a relay, or beside what the other model wrote. */
export type Line = "on" | "ends" | "fades";

/**
 * Where another model takes a conversation: who stopped and who goes on, with what happened under it
 * once a person opens it.
 */
export function ModelRelay({
  relay: { figure, sentence, offersChoice },
  place,
  line,
  isNews,
  open,
  onToggle,
  run,
  role,
  onLeave,
}: {
  relay: Relay;
  /** What tells it from the other relays of the run. */
  place: string;
  line: Line;
  /** Whether it happens while the person looks, so it moves as it comes. */
  isNews: boolean;
  open: boolean;
  onToggle: () => void;
  run: RunView;
  /** The runner whose list says who takes over. */
  role: string;
  /** The person takes its link, which stands this far under the top of the page. */
  onLeave: (top: number) => void;
}) {
  const id = useId();
  const [isFresh] = useState(() => isNews && !isMotionReduced());
  const { activeProject, setActiveProject } = useActiveProject();
  const project = run.project && run.project !== "default" ? run.project : null;
  return (
    <div className="talk-item model-relay" data-line={line} data-fresh={isFresh} data-relay={place}>
      <button
        type="button"
        aria-expanded={open}
        aria-controls={id}
        aria-label={`${spokenFigure(figure)}, ${figure.label}`}
        onClick={onToggle}
      >
        <span className="relay-node">
          <ArrowRightLeft aria-hidden />
        </span>
        <span className="relay-words">
          <ModelFigure of={figure} />
          <span className="relay-label">
            {figure.label}
            <ChevronRight aria-hidden />
          </span>
        </span>
      </button>
      <p id={id} hidden={!open}>
        {sentence}
        {offersChoice ? (
          <>
            {" "}
            <Link
              to="/settings/$scope"
              params={{ scope: "project" }}
              search={{ takes_over_from: role }}
              onClick={(event) => {
                onLeave(event.currentTarget.getBoundingClientRect().top);
                // Settings writes the project in use, and a run can be of another one.
                if (project !== activeProject) setActiveProject(project, run.target?.workspace);
              }}
            >
              Choose who takes over
            </Link>
          </>
        ) : null}
      </p>
    </div>
  );
}
