import type { StageEnd, StageView } from "../../../../protocol/generated";
import { PlainText } from "../../PlainText";
import { aboutSteps } from "../card";
import { StepChips } from "../StepChips";
import { UndoSign } from "../UndoSign";
import { NumbersKey } from "./NumbersKey";

// The boxes and the arrows of a moment share one plane, in units of about a pixel.
/**
 * The width of the box of a place, for its name in two short lines, and what is between two: the
 * length of an arrow a person can tell from its head. Four places take less, to fit in a phone.
 */
const widthsOf = (places: number) => (places > 3 ? { place: 58, gap: 22 } : { place: 66, gap: 26 });
/** Where the arrows leave the box of the user, and where they reach the places. */
const [UNDER_THE_USER, OVER_THE_PLACES] = [29, 84];
/** Half way down the box of a place, where the arrows between two places go. */
const ACROSS = 106;
/** From one of those arrows to the next one of the same places, and the room for all of them. */
const [NEXT_LINE, OF_A_PLACE] = [9, 36];
/** The top of the places, and their bottom when no name takes more than two lines. */
const [TOP, BOTTOM] = [87, 125];

/** Something that moves by moments: who uses which place in each, and how far there is a way back. */
export function Stages({
  user,
  flows,
  stages,
  numbers,
}: {
  user: string;
  flows: readonly string[];
  stages: readonly StageView[];
  numbers: string | null;
}) {
  const places = Math.max(1, ...stages.map((stage) => stage.places.length));
  const looks = looksOf(flows, stages);
  const inARow = places > 3 ? 1 : places > 2 ? 2 : 4;
  return (
    <>
      <ol
        className="plan-stages"
        style={{ "--stages": Math.min(stages.length, inARow) }}
        // A way back stands once under the moments that share it, while they are all in one row.
        data-in-a-row={stages.length <= inARow}
      >
        {stages.map((stage, at) => (
          <li key={stage.name} data-steps={aboutSteps(stage.steps)} data-under={at >= inARow}>
            <p>
              <b>
                <PlainText text={stage.name} />
              </b>{" "}
              <StepChips steps={stage.steps} />
            </p>
            <Moment stage={stage} user={user} flows={flows} looks={looks} places={places} />
            <p>
              <PlainText text={stage.says} />
            </p>
            {stage.way_back ? (
              <p
                className="plan-way"
                data-undo={stage.way_back.undo}
                data-covered={stage.way_back.covers === 0}
                style={{ "--covers": Math.max(1, stage.way_back.covers) }}
              >
                <UndoSign undo={stage.way_back.undo} />
                <PlainText text={stage.way_back.says} />
              </p>
            ) : null}
          </li>
        ))}
      </ol>
      <p className="plan-key">
        {flows.map((flow, at) => (
          <span key={flow}>
            <svg aria-hidden="true" width="24" height="10" viewBox="0 0 24 10">
              <Arrow look={looks[at]} from={[1, 5]} to={[23, 5]} />
            </svg>
            {flow}
          </span>
        ))}
        {numbers ? <NumbersKey says={numbers} /> : null}
      </p>
    </>
  );
}

/** How a flow is drawn. Its line and its head tell it from the others too, not only its colour. */
interface Look {
  readonly ink: 0 | 1 | 2 | 3 | "between";
  readonly line: "solid" | "dashed";
  readonly head: "full" | "open";
}

/** The flows of who uses the places, in their order. */
const OF_THE_USER: readonly Look[] = [
  { ink: 0, line: "solid", head: "full" },
  { ink: 1, line: "solid", head: "open" },
  { ink: 2, line: "dashed", head: "full" },
  { ink: 3, line: "dashed", head: "open" },
];
/** The ones that only go from a place to another, which stand back in one quiet colour. */
const BETWEEN_PLACES: readonly Look[] = [
  { ink: "between", line: "dashed", head: "full" },
  { ink: "between", line: "solid", head: "open" },
  { ink: "between", line: "dashed", head: "open" },
  { ink: "between", line: "solid", head: "full" },
];

function looksOf(
  flows: readonly string[],
  stages: readonly StageView[],
): readonly (Look | undefined)[] {
  const withTheUser = new Set(
    stages.flatMap((stage) =>
      stage.flows
        .filter(({ from, to }) => from.kind === "user" || to.kind === "user")
        .map(({ flow }) => flow),
    ),
  );
  const taken = { user: 0, between: 0 };
  return flows.map((_, at) =>
    withTheUser.has(at)
      ? OF_THE_USER[taken.user++ % OF_THE_USER.length]
      : BETWEEN_PLACES[taken.between++ % BETWEEN_PLACES.length],
  );
}

function Moment({
  stage,
  user,
  flows,
  looks,
  places,
}: {
  stage: StageView;
  user: string;
  flows: readonly string[];
  looks: readonly (Look | undefined)[];
  /** How many places the drawing has room for, the same in every moment. */
  places: number;
}) {
  const { place, gap } = widthsOf(places);
  const width = places * place + (places - 1) * gap + 2;
  const left = (at: number) => 1 + at * (place + gap);
  const nameOf = (end: StageEnd) =>
    end.kind === "user" ? user : (stage.places[end.at]?.name ?? "");
  return (
    <div
      className="plan-moment"
      style={{
        maxWidth: width,
        columnGap: `${(gap / width) * 100}%`,
        gridTemplateColumns: `repeat(${places}, minmax(0, 1fr))`,
      }}
    >
      <svg aria-hidden="true" viewBox={`0 0 ${width} ${BOTTOM}`}>
        {arrowsOf(stage, { width, place, left }).map(({ key, flow, from, to }) => (
          <Arrow key={key} look={looks[flow]} from={from} to={to} />
        ))}
      </svg>
      <span className="plan-over" style={{ aspectRatio: `${width} / ${TOP}` }}>
        <span className="plan-box">
          <PlainText text={user} />
        </span>
      </span>
      {stage.places.map(({ name, is }, at) =>
        is === "absent" ? null : (
          <span
            key={name}
            className="plan-box"
            data-is={is}
            style={{ gridColumn: at + 1, aspectRatio: `${place} / ${BOTTOM - TOP}` }}
          >
            <PlainText text={name} />
          </span>
        ),
      )}
      <ul className="sr-only">
        {stage.flows.map(({ from, to, flow }) => (
          <li key={`${flow}:${nameOf(from)}:${nameOf(to)}`}>
            {flows[flow]}: {nameOf(from)} → {nameOf(to)}
          </li>
        ))}
      </ul>
    </div>
  );
}

type Point = readonly [x: number, y: number];

interface Drawn {
  readonly key: string;
  readonly flow: number;
  readonly from: Point;
  readonly to: Point;
}

/** The arrows of a moment, the ones that go along the same way side by side. */
function arrowsOf(
  stage: StageView,
  { width, place: wide, left }: { width: number; place: number; left: (at: number) => number },
): readonly Drawn[] {
  const middle = width / 2;
  const between = new Map<number, number>();
  const heights = heightsOf(stage);
  return stage.flows.flatMap(({ from, to, flow }, order): Drawn[] => {
    const key = `${order}`;
    if (from.kind === "place" && to.kind === "place") {
      const [start, end] = [left(from.at), left(to.at)];
      const y = heights.get(order) ?? ACROSS;
      return end > start
        ? [{ key, flow, from: [start + wide + 3, y], to: [end - 3, y] }]
        : [{ key, flow, from: [start - 3, y], to: [end + wide + 3, y] }];
    }
    const place = from.kind === "place" ? from.at : to.kind === "place" ? to.at : 0;
    const beside = between.get(place) ?? 0;
    between.set(place, beside + 1);
    // The first one goes on the far side of the user, and the next ones come closer to it.
    const centre = left(place) + wide / 2;
    const side = Math.sign(centre - middle) || 1;
    const atUser: Point = [middle + side * (23 - beside * 17), UNDER_THE_USER];
    const atPlace: Point = [centre + side * (10 - beside * 23), OVER_THE_PLACES];
    return from.kind === "user"
      ? [{ key, flow, from: atUser, to: atPlace }]
      : [{ key, flow, from: atPlace, to: atUser }];
  });
}

/**
 * How far down each arrow from a place to another goes, by its order. The ones that share a stretch
 * take a line each: two that go opposite ways would read as one with two heads.
 */
function heightsOf({ flows }: StageView): ReadonlyMap<number, number> {
  const lines: { from: number; to: number }[][] = [];
  const lineOf = new Map<number, number>();
  for (const [order, { from, to }] of flows.entries()) {
    if (from.kind !== "place" || to.kind !== "place") continue;
    const way = { from: Math.min(from.at, to.at), to: Math.max(from.at, to.at) };
    const isFree = (line: (typeof lines)[number]) =>
      line.every((other) => way.to <= other.from || other.to <= way.from);
    const free = lines.findIndex(isFree);
    const at = free < 0 ? lines.push([]) - 1 : free;
    lines[at]?.push(way);
    lineOf.set(order, at);
  }
  const apart = Math.min(NEXT_LINE, OF_A_PLACE / lines.length);
  const down = (line: number) => ACROSS + (line - (lines.length - 1) / 2) * apart;
  return new Map([...lineOf].map(([order, line]) => [order, down(line)]));
}

/** The length of the head of an arrow. */
const HEAD = 6;

function Arrow({ look, from, to }: { look: Look | undefined; from: Point; to: Point }) {
  const angle = Math.atan2(to[1] - from[1], to[0] - from[0]);
  const wing = (turn: number) =>
    [to[0] - HEAD * Math.cos(angle + turn), to[1] - HEAD * Math.sin(angle + turn)]
      .map((one) => one.toFixed(1))
      .join(" ");
  // An open head is two strokes and a full one is closed.
  const closes = look?.head === "full" ? "Z" : "";
  return (
    <g className="plan-arrow" data-ink={look?.ink} data-line={look?.line}>
      <path d={`M${from.join(" ")}L${to.join(" ")}`} />
      <path data-head={look?.head} d={`M${wing(0.5)}L${to.join(" ")}L${wing(-0.5)}${closes}`} />
    </g>
  );
}
