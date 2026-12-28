import type { PlanChoice } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { NotesOn, PlaceActs } from "./PlaceActs";

/** Why an agent chose what it chose for the person, and what it passed over. */
export function ChoiceWords({ document, choice }: { document: string; choice: PlanChoice }) {
  const { id, picked, others, answers = [] } = choice;
  const part = { kind: "choice", id } as const;
  return (
    <div className="run-more">
      {picked.says ? (
        <p>
          <PlainText text={picked.says} />
        </p>
      ) : null}
      {others.length > 0 ? (
        <p className="run-quiet">
          Alternatives considered: {others.map(({ name }) => name).join(" · ")}
        </p>
      ) : null}
      {answers.length > 0 ? <p className="run-quiet">Answers {answers.join(", ")}</p> : null}
      <NotesOn part={part} />
      <PlaceActs place={{ part, passage: null, document, removed: false, words: picked.name }} />
    </div>
  );
}
