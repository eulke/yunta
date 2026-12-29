import { rowsOfText } from "../../../lib/diff";
import type { Part, Passage } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { useRunScreen } from "../runScreen";
import type { Chosen } from "./evidence";
import { Note, PlaceActs, useNotesOn } from "./PlaceActs";

/**
 * Words a person quotes and asks about as they do with lines of code, where a plan has no code to
 * show. `from` is the number of their first line.
 */
export function QuotableWords({
  words,
  from,
  part,
  document,
  block,
  chosen,
}: {
  words: string;
  from: number;
  part: Part;
  document: string;
  /** Its name in the address, among the blocks of the evidence. */
  block: string;
  chosen: Chosen | null;
}) {
  const { choose } = useRunScreen();
  const passage = { start: from, end: from + rowsOfText(words).length - 1 };
  const isHere = ({ start, end }: Passage) => start <= passage.end && end >= passage.start;
  const isChosen = chosen !== null && isHere(chosen.passage);
  const endsHere = (at: Passage | null) => at !== null && isHere({ start: at.end, end: at.end });
  const notes = useNotesOn(part, document).filter((note) => endsHere(note.passage));
  return (
    <>
      <button
        type="button"
        className="plan-told"
        aria-pressed={isChosen}
        onClick={() => choose(isChosen ? null : { block, passage })}
      >
        <PlainText text={words} />
      </button>
      {isChosen ? <PlaceActs place={{ part, passage, document, removed: false, words }} /> : null}
      {notes.map((note) => (
        <Note key={note.words} note={note} />
      ))}
    </>
  );
}
