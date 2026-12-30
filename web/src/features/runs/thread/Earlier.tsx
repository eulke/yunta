import { ChevronDown } from "lucide-react";
import { useContext, useRef } from "react";
import type { ThreadEntry } from "../../../protocol/generated";
import { earlierRow, type VisitBody, visitsSay } from "../earlier";
import { entryId, visitsId } from "../rowIds";
import { OpenRows, useRunScreen } from "../runScreen";
import { PrintedByEach } from "./PrintedByEach";
import { StepBy } from "./SessionTalk";
import { StepInside } from "./StepInside";
import { StepAmount, StepTook } from "./StepRow";

/**
 * The visits before the one a row tells, in the words of its count. They open what repeated since
 * the run first came here: each visit by its number, and what ran in between.
 */
export function Earlier({ entry, holder }: { entry: string; holder: VisitBody }) {
  const { fold } = useRunScreen();
  const id = visitsId(entry);
  const open = useContext(OpenRows).get(id) ?? false;
  const button = useRef<HTMLButtonElement>(null);
  const says = visitsSay(holder);
  const inside = holder.inside ?? [];
  if (says === null) return null;
  // A pointer and the keyboard ask the count beside the name. A finger cannot, and reads it here.
  if (inside.length === 0) return <p className="run-quiet run-for-a-finger">{says}</p>;
  return (
    <>
      <button
        ref={button}
        type="button"
        className="run-visits"
        aria-expanded={open}
        onClick={() => button.current && fold(id, button.current, !open)}
      >
        {says}
        <ChevronDown aria-hidden className="run-chevron" />
      </button>
      {open ? (
        <ol className="run-earlier">
          {inside.map((held) => (
            <OneEarlier key={held.id} held={held} holder={holder} />
          ))}
        </ol>
      ) : null}
    </>
  );
}

function OneEarlier({ held, holder }: { held: ThreadEntry; holder: VisitBody }) {
  const { fold } = useRunScreen();
  const { id, body } = held;
  const open = useContext(OpenRows).get(id) ?? false;
  const button = useRef<HTMLButtonElement>(null);
  const { nth, says, came } = earlierRow(body, holder);
  const step = body.kind === "step" ? body : null;
  const failed = body.kind === "checks" && body.failures.length > 0 ? body : null;
  const line = (
    <>
      <span className="run-nth">{nth}</span>
      <span className="run-step-says">
        {says ? <b>{says}</b> : null} {open && step?.by ? <StepBy step={step} /> : came}
      </span>
      {step ? (
        <>
          <span className="run-step-used">
            <StepAmount step={step} />
          </span>
          <StepTook at={held.at} step={step} />
        </>
      ) : null}
    </>
  );
  return (
    <li id={entryId(id)} data-row={id} tabIndex={-1}>
      {step || failed ? (
        <button
          ref={button}
          type="button"
          className="run-earlier-line"
          aria-expanded={open}
          onClick={() => button.current && fold(id, button.current, !open)}
        >
          {line}
          <ChevronDown aria-hidden className="run-chevron" />
        </button>
      ) : (
        <p className="run-earlier-line">{line}</p>
      )}
      {open ? (
        <div className="run-inside">
          {step ? <StepInside entry={id} step={step} /> : null}
          {failed ? <PrintedByEach checks={failed} /> : null}
        </div>
      ) : null}
    </li>
  );
}
