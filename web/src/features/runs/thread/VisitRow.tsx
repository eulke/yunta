import { ChevronDown } from "lucide-react";
import { type ReactNode, useRef } from "react";
import { useCardOnFocus } from "../../../components/count/CountCard";
import { Visits, VisitsWithin } from "../../../components/count/Visits";
import type { Marked } from "../../../lib/marks";
import type { VisitsSign } from "../../../protocol/generated";
import { useRunScreen } from "../runScreen";
import { span } from "../timeWords";
import { useClock } from "../useLiveRun";
import { Mark } from "./Mark";

/**
 * The line of one visit, to a step or to the checks: how it stands, what it is of, how many times
 * the run came to it and what came of it. It opens what it has inside. One that a later visit made
 * part of the past is `over`, and grey.
 */
export function VisitRow({
  id,
  of,
  label,
  visits,
  over,
  says,
  used,
  when,
  open,
  children,
}: {
  id: string;
  of: Marked;
  label: string;
  visits: VisitsSign | null | undefined;
  over: boolean | undefined;
  says: string | null | undefined;
  /** What it cost, and whether another model came in. */
  used?: ReactNode;
  when: ReactNode;
  /** `null` when it has nothing inside. */
  open: boolean | null;
  children?: ReactNode;
}) {
  const { fold } = useRunScreen();
  const row = useRef<HTMLButtonElement>(null);
  const { held, control } = useCardOnFocus();
  if (open === null) {
    return (
      <p className="run-fact" data-over={over}>
        <Mark of={of} plain={over ?? false} />
        <span>
          <b>{label}</b> <Visits sign={visits} /> {says}
        </span>
        {when}
      </p>
    );
  }
  return (
    <div className="run-step" data-over={over}>
      <button
        ref={row}
        type="button"
        aria-expanded={open}
        onClick={() => row.current && fold(id, row.current, !open)}
        {...control}
      >
        <Mark of={of} plain={over ?? false} />
        <span className="run-step-name">
          <b>{label}</b>
          <VisitsWithin sign={visits} held={held} />
        </span>
        <span className="run-step-says">{says}</span>
        <span className="run-step-used">{used}</span>
        {when}
        <ChevronDown aria-hidden className="run-chevron" />
      </button>
      {open ? <div className="run-inside">{children}</div> : null}
    </div>
  );
}

/** How long something took, or has taken while nobody ended it. */
export function Took({ at, ended }: { at: number; ended: number | null | undefined }) {
  return (
    <span className="run-time" title={`Started ${new Date(at).toLocaleString()}`}>
      {ended == null ? <Elapsed since={at} /> : span(ended - at)}
    </span>
  );
}

function Elapsed({ since }: { since: number }) {
  return span(Math.max(0, useClock(useRunScreen().live) - since));
}
