import { memo } from "react";
import { formatOptionLabel, shortCommit } from "../../../lib/format";
import type { DecisionView, NoteView, PartDiffState } from "../../../protocol/generated";
import { useDecision } from "../../../protocol/queries";
import { PlainText } from "../PlainText";
import { useRunScreen } from "../runScreen";
import { placeLabel } from "../runWindow";
import { Reading } from "./Reading";

/** What was answered the last time a plan came to be read, and what came of it. */
export const RoundEvidence = memo(function RoundEvidence({ decision }: { decision: string }) {
  const { live } = useRunScreen();
  const query = useDecision({ run_id: live.model.id, decision_id: decision });
  return (
    <Reading query={query} what="the round before">
      {(view) => <Round view={view} />}
    </Reading>
  );
});

const CAME_OF_IT: Readonly<Record<PartDiffState, string>> = {
  new: "new",
  changed: "changed",
  gone: "gone",
  stands: "stands as it was",
  settled: "settled",
};

function Round({ view: { menu, previous_round: before } }: { view: DecisionView }) {
  if (!before) return <p className="run-quiet">Nothing came before this round.</p>;
  const parts = Object.entries(before.part_changes);
  const moved = parts.filter(([, state]) => state !== "stands");
  const stands = parts.length - moved.length;
  const option = before.option_taken;
  return (
    <>
      <p>
        <b>{formatOptionLabel(menu.find((entry) => entry.option === option) ?? { option })}</b>
      </p>
      {before.answer_text ? (
        <p>
          <PlainText text={before.answer_text} />
        </p>
      ) : null}
      {before.notes.length > 0 ? (
        <section>
          <h3>What became of each note</h3>
          {before.notes.map((note) => (
            <CameOfANote key={note.index} note={note} />
          ))}
        </section>
      ) : null}
      {parts.length > 0 ? (
        <section>
          <h3>What changed since</h3>
          <ul className="run-items">
            {moved.map(([part, state]) => (
              <li key={part}>
                {part.replace(":", " ").replaceAll("_", " ")} · {CAME_OF_IT[state]}
              </li>
            ))}
            {stands === 1 ? <li>1 more stands as it was</li> : null}
            {stands > 1 ? <li>{stands} more stand as they were</li> : null}
          </ul>
        </section>
      ) : null}
    </>
  );
}

function CameOfANote({ note }: { note: NoteView }) {
  const { author, text, state, answers = [], part, passage_status } = note;
  // A whole decision has nothing that changes: what its note got is said under it.
  const status = part.kind === "decision" ? null : passage_status;
  return (
    <div className="run-noted">
      <small>
        {placeLabel(note)}
        {status ? ` · ${CAME_OF_IT[status]}` : ""}
      </small>
      <p>{text}</p>
      <small>{author}</small>
      {state === "reached_no_session" ? (
        <p className="run-line" data-tone="caution">
          No agent read it.
        </p>
      ) : null}
      {answers.map(({ session_id: session, followed, text: said, commit, work_not_kept }) => (
        <p key={session} className="run-line" data-tone={followed ? undefined : "caution"}>
          {followed ? "Followed" : "Not followed"}
          {commit ? ` in ${shortCommit(commit)}` : ""}: <PlainText text={said} />
          {work_not_kept ? " Its work was not kept." : ""}
        </p>
      ))}
    </div>
  );
}
