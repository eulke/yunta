import { Fragment } from "react";
import type { PlanStep, RunPlan } from "../../../protocol/generated";
import { proofFilesOf, provesOf } from "../evidenceWords";
import { PlainText } from "../PlainText";
import { useCardOnScreen } from "../plan/card";
import { blockOf, type Chosen } from "./evidence";
import { Note, NotesOn, useNotesOn } from "./PlaceActs";
import { QuotableCode } from "./QuotableCode";

/** What tells that a step is done: what each check proves, how it was before, and its files. */
export function StepProofs({
  step,
  read,
  chosen,
}: {
  step: PlanStep;
  read: RunPlan;
  chosen: Chosen | null;
}) {
  const { document } = useCardOnScreen();
  const checks = { kind: "proof", step: step.id } as const;
  const notes = useNotesOn(checks, document);
  return (
    <>
      <ul className="run-items">
        {provesOf(step, read).map(({ proves: says, how, before }, at) => (
          <li key={`${says}:${how}`}>
            <PlainText text={says} />
            <small>
              <code>{how}</code>
            </small>
            <small>{before}</small>
            {notes
              .filter(({ passage }) => passage?.end === at + 1)
              .map((note) => (
                <Note key={note.words} note={note} />
              ))}
          </li>
        ))}
      </ul>
      <NotesOn part={checks} document={document} />
      {proofFilesOf(step, read).map((path) => {
        const part = { kind: "proof_file", step: step.id, path } as const;
        return (
          <Fragment key={path}>
            <QuotableCode
              path={path}
              code={{ kind: "proof", text: read.proof_files[path] ?? "" }}
              part={part}
              document={document}
              {...blockOf(part, chosen)}
            />
            <NotesOn part={part} document={document} />
          </Fragment>
        );
      })}
    </>
  );
}
