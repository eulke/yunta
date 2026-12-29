import { Diamond } from "lucide-react";
import type { LaneBar, LaneKey, LaneMark, Share, Tick } from "../../../protocol/generated";
import { percent, WHOLE } from "./card";

/** Narrower than this, in pixels, a stretch of a lane is hard to see. */
const THINNEST = 6;
/** Past this share a label is wider than what is left of the line, so it ends at its mark. */
const NEAR_THE_END = 8_500;
/** The same for `now`, which is short: ended at its mark any sooner, it covers the name before it. */
const NOW_NEAR_THE_END = 9_000;

/** What each mark of the lanes means. */
export function LanesKey({ marks }: { marks: readonly LaneKey[] }) {
  if (marks.length === 0) return null;
  return (
    <p className="plan-key">
      {marks.map(({ mark, says }) => (
        <span key={mark}>
          <Sample mark={mark} />
          {says}
        </span>
      ))}
    </p>
  );
}

function Sample({ mark }: { mark: LaneMark }) {
  if (mark === "you") return <Diamond aria-hidden className="plan-you" />;
  return (
    <>
      <i className="plan-bar" data-mark={mark} />
      {mark === "loose" ? <i className="plan-bar" data-mark="spare" /> : null}
    </>
  );
}

/** The line of time over the lanes. The rows say when each thing happens in words. */
export function LanesAxis({ ticks, now }: { ticks: readonly Tick[]; now: Share | null }) {
  return (
    <div className="plan-axis" aria-hidden="true">
      <span className="plan-lane">
        {ticks.map(({ at, label }) => (
          <span key={label} data-side={sideOf(at)} style={{ left: percent(at) }}>
            {label}
          </span>
        ))}
        {now === null ? null : (
          <span
            className="plan-now-name"
            data-side={sideOf(now, NOW_NEAR_THE_END)}
            style={{ left: percent(now) }}
          >
            now
          </span>
        )}
      </span>
    </div>
  );
}

function sideOf(at: Share, nearTheEnd = NEAR_THE_END): "start" | "end" | undefined {
  return at === 0 ? "start" : at > nearTheEnd ? "end" : undefined;
}

/** When one row happens. */
export function Lane({
  bars,
  ticks,
  now,
}: {
  bars: readonly LaneBar[];
  ticks: readonly Tick[];
  now: Share | null;
}) {
  const stretches = stretchesOf(bars);
  const columns = stretches.map(({ mark, share }) =>
    mark ? `minmax(${THINNEST}px, ${share}fr)` : `minmax(0, ${share}fr)`,
  );
  return (
    <span className="plan-lane" aria-hidden="true">
      {ticks.map(({ at, label }) => (
        <i key={label} className="plan-tick" style={{ left: percent(at) }} />
      ))}
      {now === null ? null : <i className="plan-now" style={{ left: percent(now) }} />}
      {stretches.length > 0 ? (
        <span className="plan-bars" style={{ gridTemplateColumns: columns.join(" ") }}>
          {stretches.map(({ from, mark }) => (
            <i key={from} className={mark ? "plan-bar" : undefined} data-mark={mark ?? undefined} />
          ))}
        </span>
      ) : null}
      {bars
        .filter(({ mark }) => mark === "you")
        .map(({ from }) => (
          <span key={from} className="plan-you-at" style={{ left: percent(from) }}>
            <Diamond className="plan-you" />
          </span>
        ))}
    </span>
  );
}

interface Stretch {
  readonly from: Share;
  readonly share: number;
  /** `null` where nothing happens. */
  readonly mark: LaneMark | null;
}

/**
 * The whole line cut where its bars start and end. Each one takes what is left by the ones before
 * it, so that two that touch stay apart and the last one ends inside the line.
 */
function stretchesOf(bars: readonly LaneBar[]): readonly Stretch[] {
  const long = bars.filter(({ mark }) => mark !== "you").toSorted((a, b) => a.from - b.from);
  if (long.length === 0) return [];
  const stretches: Stretch[] = [];
  let at = 0;
  for (const { from, to, mark } of long) {
    if (from > at) stretches.push({ from: at, share: from - at, mark: null });
    const start = Math.max(from, at);
    stretches.push({ from: start, share: Math.max(0, to - start), mark });
    at = Math.max(at, to);
  }
  if (at < WHOLE) stretches.push({ from: at, share: WHOLE - at, mark: null });
  return stretches;
}
