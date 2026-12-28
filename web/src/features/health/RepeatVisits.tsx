// How many times runs had to come back to something, and why. `RepeatVisits::said` in
// `crates/domain/src/visits.rs` words the same count for the screens that paint no sign.

import { Fragment } from "react";
import { Part } from "../../components/count/Total";
import type { Breakdown } from "../../lib/breakdown";
import { grouped } from "../../lib/words";
import type { RepeatVisits as Counts, RunView } from "../../protocol/generated";

export function repeatVisitsOf(runs: readonly RunView[]): Counts {
  const sum = (reason: keyof Counts) =>
    runs.reduce((all, { repeat_visits }) => all + repeat_visits[reason], 0);
  return { after_failure: sum("after_failure"), sent_back: sum("sent_back") };
}

/** The reasons that brought some run back, as the parts of one count. */
export function reasonsOf({ after_failure, sent_back }: Counts): Breakdown {
  const reasons: Breakdown = [
    { mark: "failed", count: after_failure, word: "after a failure" },
    { mark: "sent_back", count: sent_back, word: "sent back" },
  ];
  return reasons.filter(({ count }) => count > 0);
}

export function totalRepeats({ after_failure, sent_back }: Counts): number {
  return after_failure + sent_back;
}

/** `30 · ✕ 25 after a failure · ← 5 sent back`, all of it quiet, because it is over. A reason that
 *  is alone is the total, so it is not written twice. */
export function RepeatVisits({ of }: { of: Counts }) {
  const reasons = reasonsOf(of);
  const alone = reasons.length === 1;
  return (
    <span>
      {alone ? null : grouped(totalRepeats(of))}
      {reasons.map((reason) => (
        <Fragment key={reason.mark}>
          {alone ? null : " · "}
          <Part of={reason} plain />
        </Fragment>
      ))}
    </span>
  );
}
