import { Bot, Check, Diamond, GitPullRequest, Minus, Terminal, Workflow, X } from "lucide-react";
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
  waiting: "waits for an answer",
  done: "done",
  failed: "failed",
  stopped: "stopped",
};

/** The marks of the stop a run is at: the first of these that some stop has says which. */
const HERE: readonly (readonly RouteStopMark[])[] = [
  ["waiting"],
  ["running"],
  ["failed", "stopped"],
];

/** The place in `stops` of the last with one of `marks`, or -1. */
const lastOf = (stops: readonly RouteStop[], marks: readonly RouteStopMark[]) =>
  stops.findLastIndex(({ mark }) => marks.includes(mark));

function Sign({ stop: { kind, mark } }: { stop: RouteStop }) {
  if (mark === "done" || mark === "answered") return <Check aria-hidden />;
  if (mark === "failed") return <X aria-hidden />;
  if (mark === "stopped") return <Minus aria-hidden />;
  if (kind === "undecided") return null;
  const Kind = KIND_SIGNS[kind];
  return <Kind aria-hidden />;
}

/** Where the stops of a rail lead, on the screen that shows what each step did. */
interface RailWay {
  /** What the step has there, or `null` while it has nothing. */
  entryOf(step: string): string | null;
  goTo(entry: string): void;
}

/** How much of the stop before the shown one stays in sight, in pixels: it says there is more. */
const OF_THE_STOP_BEFORE = 28;

/**
 * The stops of a run's route in the order it reaches them, before it starts and while it goes on.
 * Not `RunStages`, which places one decision in the life of a run.
 *
 * With a `way`, it is one row that scrolls sideways, and a stop with something behind leads there.
 */
export function RouteRail({ stops, way }: { stops: readonly RouteStop[]; way?: RailWay }) {
  const rail = useRef<HTMLOListElement>(null);
  const at = HERE.map((marks) => lastOf(stops, marks)).find((place) => place >= 0) ?? -1;
  const shown = at < 0 ? lastOf(stops, ["done"]) : at;
  // Where it is one row, the stop the run is at comes into sight, or the last one behind it.
  useLayoutEffect(() => {
    const row = rail.current;
    if (!row) return;
    const stop = row.children[shown];
    if (stop instanceof HTMLElement) {
      const [from, to] = [row.scrollLeft, row.scrollLeft + row.clientWidth];
      if (stop.offsetLeft < from || stop.offsetLeft + stop.offsetWidth > to) {
        row.scrollLeft = stop.offsetLeft - OF_THE_STOP_BEFORE;
      }
    }
    // It fades on the side where stops are out of sight.
    const fade = () => {
      const left = row.scrollLeft > 2 ? "l" : "";
      const right = row.scrollLeft + row.clientWidth < row.scrollWidth - 2 ? "r" : "";
      row.dataset.more = left + right;
      // The arrows scroll a row they can reach: through a stop that leads somewhere, or by itself.
      if (left + right && !row.querySelector("button")) row.tabIndex = 0;
      else row.removeAttribute("tabindex");
    };
    fade();
    row.addEventListener("scroll", fade, { passive: true });
    window.addEventListener("resize", fade);
    return () => {
      row.removeEventListener("scroll", fade);
      window.removeEventListener("resize", fade);
    };
  }, [shown]);
  if (stops.length === 0) return null;
  return (
    <ol ref={rail} className="route-rail" aria-label="Steps" data-one-row={way !== undefined}>
      {stops.map((stop, position) => {
        const words = MARK_WORDS[stop.mark];
        const entry = stop.node == null ? null : (way?.entryOf(stop.node) ?? null);
        const says = (
          <>
            <Sign stop={stop} />
            <span>{stop.label}</span>
            {words ? <span className="sr-only">, {words}</span> : null}
          </>
        );
        return (
          <li
            // biome-ignore lint/suspicious/noArrayIndexKey: a route may stop at one label twice
            key={`${position}:${stop.label}`}
            data-mark={stop.mark}
            data-kind={stop.kind}
            aria-current={position === at ? "step" : undefined}
          >
            {way && entry !== null ? (
              <button type="button" onClick={() => way.goTo(entry)}>
                {says}
              </button>
            ) : (
              says
            )}
          </li>
        );
      })}
    </ol>
  );
}
