import { Bot, Check, Diamond, GitPullRequest, Terminal, Workflow, X } from "lucide-react";
import { useLayoutEffect, useRef } from "react";
import type { RouteStop, RouteStopKind, RouteStopMark } from "../protocol/generated";
import "./RouteRail.css";

const KIND_SIGNS = {
  agent: Bot,
  command: Terminal,
  gate: Diamond,
  pull_request: GitPullRequest,
  call: Workflow,
} as const satisfies Record<Exclude<RouteStopKind, "undecided">, unknown>;

/** What a mark says to a reader who does not see its color or its sign. */
const MARK_WORDS: Record<RouteStopMark, string | null> = {
  ahead: null,
  asks: "asks you",
  answered: "decided",
  running: "running",
  waiting: "waits for you",
  done: "done",
  failed: "failed",
};

function Sign({ stop: { kind, mark } }: { stop: RouteStop }) {
  if (mark === "done" || mark === "answered") return <Check aria-hidden />;
  if (mark === "failed") return <X aria-hidden />;
  if (kind === "undecided") return null;
  const Kind = KIND_SIGNS[kind];
  return <Kind aria-hidden />;
}

/**
 * The stops of a run's route in the order it reaches them, before it starts and while it goes on.
 * Not `RunStages`, which places one decision in the life of a run.
 */
export function RouteRail({ stops }: { stops: readonly RouteStop[] }) {
  const rail = useRef<HTMLOListElement>(null);
  const at = stops.findLastIndex(({ mark }) => mark === "running" || mark === "waiting");
  // On a phone the rail is one row that scrolls: the stop the run is at comes into sight.
  useLayoutEffect(() => {
    const row = rail.current;
    const stop = row?.children[at];
    if (row && stop instanceof HTMLElement) {
      row.scrollLeft = stop.offsetLeft - row.clientWidth / 3;
    }
  }, [at]);
  if (stops.length === 0) return null;
  return (
    <ol ref={rail} className="route-rail" aria-label="Steps">
      {stops.map((stop, position) => {
        const words = MARK_WORDS[stop.mark];
        return (
          <li
            // biome-ignore lint/suspicious/noArrayIndexKey: a route may stop at one label twice
            key={`${position}:${stop.label}`}
            data-mark={stop.mark}
            data-kind={stop.kind}
            aria-current={position === at ? "step" : undefined}
          >
            <Sign stop={stop} />
            <span>{stop.label}</span>
            {words ? <span className="sr-only">, {words}</span> : null}
          </li>
        );
      })}
    </ol>
  );
}
