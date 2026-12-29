import { MessageCircleQuestion, Quote } from "lucide-react";
import { useMemo } from "react";
import { partKey } from "../../../lib/format";
import type { Part } from "../../../protocol/generated";
import { useRunScreen } from "../runScreen";
import type { KeptNote, Quoted } from "../runWindow";
import { useOfWindow, useWindow } from "../useLiveRun";

/** What a person does with something they point at: take it to the box, or ask about it. */
export function PlaceActs({ place }: { place: Quoted }) {
  const { live, quote, askAbout } = useRunScreen();
  const says = useWindow(live).quoteWords(place);
  return (
    <div className="run-acts">
      {says ? (
        <button type="button" className="run-button run-small" onClick={() => quote(place)}>
          <Quote aria-hidden />
          {says}
        </button>
      ) : null}
      <button type="button" className="run-button run-small" onClick={() => askAbout(place)}>
        <MessageCircleQuestion aria-hidden />
        Ask about this
      </button>
    </div>
  );
}

/** The notes on `part` of the plan `document`. The same list until one of them changes. */
export function useNotesOn(part: Part, document: string | null): readonly KeptNote[] {
  const { live } = useRunScreen();
  const at = partKey(part);
  const said = useOfWindow(live, (model) =>
    JSON.stringify(model.notes(document).filter((note) => partKey(note.part) === at)),
  );
  return useMemo(() => JSON.parse(said) as KeptNote[], [said]);
}

/** The notes on the whole of `part`. */
export function NotesOn({ part, document }: { part: Part; document: string | null }) {
  return useNotesOn(part, document)
    .filter(({ passage }) => passage === null)
    .map((note) => <Note key={note.words} note={note} />);
}

export function Note({ note: { words, says } }: { note: KeptNote }) {
  return (
    <div className="run-noted">
      <p>{words}</p>
      {says ? <small>{says}</small> : null}
    </div>
  );
}
