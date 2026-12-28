import { memo } from "react";
import { useDecision } from "../../../protocol/queries";
import { type RoundBefore, roundBefore, SENTENCES } from "../evidenceWords";
import { Lines } from "../Lines";
import { PlainText } from "../PlainText";
import { useRunScreen } from "../runScreen";
import { useWindow } from "../useLiveRun";
import { Reading } from "./Reading";

/** What was answered the last time a plan came to be read, and what came of it. */
export const RoundEvidence = memo(function RoundEvidence({ decision }: { decision: string }) {
  const { live } = useRunScreen();
  const query = useDecision({ run_id: live.model.id, decision_id: decision });
  const entries = useWindow(live).thread?.entries ?? [];
  return (
    <Reading query={query} what="the round before">
      {(view) => <Round round={roundBefore(view, entries)} />}
    </Reading>
  );
});

function Round({ round }: { round: RoundBefore | null }) {
  if (!round) return <p className="run-quiet">{SENTENCES.nothing_before_this_round}</p>;
  const { took, text, notes, moved } = round;
  return (
    <>
      {took ? (
        <p>
          <b>{took}</b>
        </p>
      ) : null}
      {text ? (
        <p>
          <PlainText text={text} />
        </p>
      ) : null}
      {notes.length > 0 ? (
        <section>
          <h3>What became of each note</h3>
          {notes.map(({ place, words, by, says }) => (
            <div key={`${place}:${words}`} className="run-noted">
              <small>{place}</small>
              <p>{words}</p>
              <small>{by}</small>
              <Lines lines={says} />
            </div>
          ))}
        </section>
      ) : null}
      {moved.length > 0 ? (
        <section>
          <h3>What changed since</h3>
          <ul className="run-items">
            {moved.map((line) => (
              <li key={line}>
                <PlainText text={line} />
              </li>
            ))}
          </ul>
        </section>
      ) : null}
    </>
  );
}
