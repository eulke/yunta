import type { HeldCard } from "../../components/count/CountCard";
import { Visits, VisitsWithin } from "../../components/count/Visits";
import { caseTitle, failedStepOf, howItFailed, type InboxCase } from "./inbox";

/** What a case is about. A step that failed has its visits beside its name:
 *  `upload ↻ 4 · Command failed · Exit 7`. With `held`, a control has the title inside and opens the
 *  card of the visits. */
export function CaseTitle({ item, held }: { item: InboxCase; held?: HeldCard }) {
  const failed = failedStepOf(item);
  if (!failed) return caseTitle(item);
  const sign = failed.failure?.sign;
  return (
    <>
      {failed.node} {held ? <VisitsWithin sign={sign} held={held} /> : <Visits sign={sign} />} ·{" "}
      {howItFailed(failed)}
    </>
  );
}
