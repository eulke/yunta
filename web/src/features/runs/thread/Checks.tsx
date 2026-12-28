import { Filled, Signed } from "../../../components/count/Total";
import { Visits } from "../../../components/count/Visits";
import { CHECKS } from "../../../lib/breakdown";
import { marked } from "../../../lib/marks";
import type { ThreadEntry } from "../../../protocol/generated";
import { opensByItself } from "../rowsKept";
import { checksOf, checksSay, failureSays } from "../runWindow";
import { Earlier } from "./Earlier";
import { type ChecksBody, PrintedByEach } from "./PrintedByEach";
import { Took, VisitRow } from "./VisitRow";

/** The run's own checks over a commit: a line, or a card with what failed while that is what the run
 *  is at. */
export function Checks({
  entry,
  checks,
  open,
}: {
  entry: ThreadEntry;
  checks: ChecksBody;
  /** `undefined` until the person opens or closes it. */
  open: boolean | undefined;
}) {
  const { label, state, passed, failed, failures, sign, inside = [], over } = checks;
  if (failed > 0 && !over) return <ChecksThatFailed entry={entry} checks={checks} />;
  const holds = failures.length > 0 || inside.length > 0;
  const goesOn = state === "running";
  return (
    <VisitRow
      id={entry.id}
      of={marked("ChecksState", state)}
      label={label}
      visits={sign}
      over={over}
      says={checksSay(label, state, passed, failed).slice(label.length).trim()}
      when={goesOn ? <Took at={entry.at} ended={null} /> : null}
      open={holds ? (open ?? opensByItself(checks)) : null}
    >
      <PrintedByEach checks={checks} />
      <Earlier entry={entry.id} holder={checks} />
    </VisitRow>
  );
}

function ChecksThatFailed({ entry, checks }: { entry: ThreadEntry; checks: ChecksBody }) {
  const { label, state, passed, failed, failures, sign, inside = [] } = checks;
  const { mark, word } = marked("ChecksState", state);
  // One by itself needs no total: its title says how it went.
  const [alone] = failures.length === 1 && passed === 0 ? failures : [];
  return (
    <section className="run-card" aria-label={checksSay(label, state, passed, failed)}>
      <header>
        <h2>{label}</h2>
        <Visits sign={sign} />
        {alone ? (
          <>
            <Signed mark={mark}>{word}</Signed>
            <span>· {failureSays(alone)}</span>
          </>
        ) : (
          <Filled
            counts={checksOf(checks)}
            noun={CHECKS}
            done={marked("ChecksState", "passed").word}
          />
        )}
      </header>
      <PrintedByEach checks={checks} titled={alone !== undefined} />
      {inside.length > 0 ? <Earlier entry={entry.id} holder={checks} /> : null}
    </section>
  );
}
