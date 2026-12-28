import { Bot, Diamond, GitPullRequest, Terminal, Workflow } from "lucide-react";
import { useLayoutEffect, useRef } from "react";
import { stepStands } from "../features/runs/runView";
import { sentenceOf } from "../lib/breakdown";
import { marked, markOf } from "../lib/marks";
import type { RouteStop, RouteStopKind, RunView, StepStanding } from "../protocol/generated";
import { WithCard } from "./count/CountCard";
import { Sign } from "./count/Sign";
import { VisitsPill } from "./count/Visits";
import "./RouteRail.css";

const KIND_SIGNS = {
  agent: Bot,
  command: Terminal,
  gate: Diamond,
  pull_request: GitPullRequest,
  call: Workflow,
} as const satisfies Record<Exclude<RouteStopKind, "undecided">, unknown>;

/** The standings of the stop a run is at: the first of these that some stop has says which. */
const HERE: readonly (readonly StepStanding["kind"][])[] = [
  ["waiting"],
  ["running"],
  ["failed", "stopped"],
];

/** The place in `stops` of the last with one of `standings`, or -1. */
const lastOf = (stops: readonly RouteStop[], standings: readonly StepStanding["kind"][]) =>
  stops.findLastIndex(({ standing }) => standings.includes(standing.kind));

/** Whether the run got to the stop. One it ended without reaching keeps the icon of its kind. */
const hasBegun = ({ standing }: RouteStop) =>
  standing.kind !== "asks" && standing.kind !== "ahead" && standing.kind !== "left_out";

/** The stops as a run on its way shows them. Where the run is stands out, so a gate it has yet to
 *  reach reads like every other stop ahead. */
const onTheWay = (stop: RouteStop): RouteStop =>
  stop.standing.kind === "asks" || stop.standing.kind === "answered"
    ? { ...stop, standing: { kind: "ahead" } }
    : stop;

/** What is ahead shows what it is. What has begun shows how it stands. */
function StopSign({ stop }: { stop: RouteStop }) {
  if (hasBegun(stop)) return <Sign of={markOf("StepStanding", stop.standing)} plain />;
  if (stop.kind === "undecided") return null;
  const Kind = KIND_SIGNS[stop.kind];
  return <Kind aria-hidden />;
}

/** What a reader who sees no sign is told after the name of the stop: `, done. Visited 2 times:
 *  failed once, then done`. One ahead has nothing to add, except that a gate will ask. */
function standsAs(stop: RouteStop, run: RunView | undefined): string {
  const { node, standing, sign } = stop;
  const { word } = run && node ? stepStands(run, node, standing) : marked("StepStanding", standing);
  // by hand: a gate the run did not reach asks for nothing yet, so it says what it will do
  const asks = standing.kind === "asks" ? ", asks you" : "";
  return `${hasBegun(stop) ? `, ${word}` : asks}${sign ? `. ${sentenceOf(sign)}` : ""}`;
}

/** A run on its way, and where the stops of its rail lead on the screen that shows it. */
interface RailWay {
  readonly run: RunView;
  /** What the step has there, or `null` while it has nothing. */
  entryOf(step: string): string | null;
  goTo(entry: string): void;
}

/** How much of the stop before the shown one stays in sight, in pixels: it says there is more. */
const OF_THE_STOP_BEFORE = 28;

/** The room that the count of visits takes beside a name, with its gap, in pixels. */
const OF_ITS_VISITS = 6;

/**
 * The stops of a run's route in the order it reaches them, before it starts and while it goes on.
 * Not `RunStages`, which places one decision in the life of a run.
 *
 * With a `way`, it is one row that scrolls sideways, and a stop with something behind leads there.
 */
export function RouteRail({
  stops: declared,
  way,
}: {
  stops: readonly RouteStop[];
  way?: RailWay;
}) {
  const rail = useRef<HTMLOListElement>(null);
  const stops = way ? declared.map(onTheWay) : declared;
  const at = HERE.map((standings) => lastOf(stops, standings)).find((place) => place >= 0) ?? -1;
  const shown = at < 0 ? lastOf(stops, ["done"]) : at;
  // Where it is one row, the stop the run is at comes into sight, or the last one behind it.
  useLayoutEffect(() => {
    const row = rail.current;
    if (!row) return;
    const stop = row.children[shown];
    if (stop instanceof HTMLElement) {
      const [from, to] = [row.scrollLeft, row.scrollLeft + row.clientWidth];
      if (stop.offsetLeft < from || stop.offsetLeft + stop.offsetWidth > to) {
        const visits = stop.previousElementSibling?.querySelector<HTMLElement>(".visits-pill");
        const theirs = visits ? visits.offsetWidth + OF_ITS_VISITS : 0;
        row.scrollLeft = stop.offsetLeft - OF_THE_STOP_BEFORE - theirs;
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
        const entry = stop.node == null ? null : (way?.entryOf(stop.node) ?? null);
        const says = (
          <>
            <StopSign stop={stop} />
            <span>{stop.label}</span>
            {stop.sign ? <VisitsPill of={stop.sign} /> : null}
            <span className="sr-only">{standsAs(stop, way?.run)}</span>
          </>
        );
        return (
          <li
            // biome-ignore lint/suspicious/noArrayIndexKey: a route may stop at one label twice
            key={`${position}:${stop.label}`}
            data-toned
            data-mark={markOf("StepStanding", stop.standing)}
            data-asks={stop.standing.kind === "asks"}
            data-kind={stop.kind}
            aria-current={position === at ? "step" : undefined}
          >
            {way && entry !== null ? (
              <WithCard card={stop.sign}>
                <button type="button" onClick={() => way.goTo(entry)}>
                  {says}
                </button>
              </WithCard>
            ) : (
              says
            )}
          </li>
        );
      })}
    </ol>
  );
}
