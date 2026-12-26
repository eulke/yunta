import {
  Check,
  CircleAlert,
  CircleDashed,
  CirclePause,
  LoaderCircle,
  type LucideIcon,
  Minus,
  X,
} from "lucide-react";
import type { FactTone, StepState, ThreadTaskState } from "../../../protocol/generated";

type State = StepState | ThreadTaskState | FactTone;

const MARKS: Record<State, readonly [LucideIcon, string]> = {
  working: [LoaderCircle, "working"],
  waiting: [CirclePause, "waiting"],
  done: [Check, "done"],
  failed: [X, "failed"],
  stopped: [Minus, "stopped"],
  proposed: [CircleDashed, "proposed"],
  good: [Check, ""],
  bad: [CircleAlert, ""],
  neutral: [Minus, ""],
};

/** The sign of how something goes, and the word for it where no word beside it says it. */
export function Mark({ state }: { state: State }) {
  const [Sign, words] = MARKS[state];
  return (
    <span className="run-mark" data-state={state}>
      <Sign aria-hidden />
      {words ? <span className="sr-only">{words}</span> : null}
    </span>
  );
}
