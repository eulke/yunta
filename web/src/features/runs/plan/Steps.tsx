import { Bot, Check, Diamond, type LucideIcon, Minus, X } from "lucide-react";
import { Fragment, type ReactNode, useContext } from "react";
import type { PlanStepState, Share, StepRow, StepsView, Tick } from "../../../protocol/generated";
import { isOf } from "../evidence/evidence";
import { PlainText } from "../PlainText";
import { ShownEvidence } from "../runScreen";
import { type CardPerson, type CardStep, placeKey, useCardOnScreen } from "./card";
import { Lane, LanesAxis, LanesKey } from "./Lanes";
import { UndoSign } from "./UndoSign";
import { Until } from "./Until";
import { useFollow } from "./useFollow";
import { Worded } from "./Worded";

/** The line of time the rows share. `null` for a plan that has none to draw. */
type Line = { readonly ticks: readonly Tick[]; readonly now: Share | null } | null;

/**
 * The steps in their order, with who is needed between them, where there is no way back, and when
 * each one happens.
 */
export function Steps({ view, isCalendar = false }: { view: StepsView; isCalendar?: boolean }) {
  const { key, ticks, rows, now = null } = view;
  const line: Line = ticks.length > 0 ? { ticks, now } : null;
  return (
    <div className="plan-steps" data-lanes={line !== null} data-calendar={isCalendar}>
      <LanesKey marks={key} />
      {line ? <LanesAxis {...line} /> : null}
      <ol>
        {named(rows).map(({ key, row }) => (
          <StepsRow key={key} row={row} line={line} />
        ))}
      </ol>
    </div>
  );
}

/**
 * Each row with a name it keeps while the card changes: its step, or the step it comes after. Two
 * that ask a person for the same thing say the same.
 */
function named(rows: readonly StepRow[]): readonly { key: string; row: StepRow }[] {
  const seen = new Map<string, number>();
  let step = "";
  return rows.map((row) => {
    if (row.kind === "step") {
      step = row.step.id;
      return { key: `step:${step}`, row };
    }
    const kind = `${row.kind}:${step}`;
    const nth = (seen.get(kind) ?? 0) + 1;
    seen.set(kind, nth);
    return { key: `${kind}:${nth}`, row };
  });
}

function StepsRow({ row, line }: { row: StepRow; line: Line }) {
  switch (row.kind) {
    case "step":
      return <Step step={row} line={line} />;
    case "person":
      return <PersonRow person={row} line={line} />;
    case "phase":
      return (
        <li className="plan-phase">
          <PlainText text={row.name} />
        </li>
      );
    case "after":
      return (
        <li className="plan-between" data-kind="after">
          <span className="plan-sign">
            <Bot aria-hidden />
          </span>
          <p>
            <PlainText text={row.says} />
          </p>
          {line ? <Lane bars={row.bars} {...line} /> : null}
        </li>
      );
    case "line":
      return (
        <li className="plan-line" data-undo={row.undo}>
          <UndoSign undo={row.undo} />
          <p>
            <PlainText text={row.says} />
          </p>
        </li>
      );
    default:
      return null;
  }
}

/** A step and how it goes. It opens beside the card, with everything it says under it. */
function Step({ step: row, line }: { step: CardStep; line: Line }) {
  const { step, place, title, state, also, bars } = row;
  const follow = useFollow();
  const shown = useContext(ShownEvidence);
  const { document } = useCardOnScreen();
  const isOpen = shown?.kind === "step" && shown.step === step.id && isOf(shown, document);
  return (
    <li
      value={step.number}
      className="plan-step"
      data-state={state}
      data-place={placeKey(place)}
      data-steps={step.id}
    >
      <button
        type="button"
        aria-current={isOpen || undefined}
        onClick={() => follow({ kind: "evidence", evidence: { kind: "step", step: step.id } })}
      >
        <span className="plan-sign">
          <StepSign state={state} number={step.number} />
        </span>
        <span className="plan-step-says">
          <strong>
            <Worded worded={title} />
          </strong>{" "}
          <small>
            <Beside row={row} />
          </small>
          {also.map((line) => (
            <Fragment key={line}>
              {" "}
              <small>
                <PlainText text={line} />
              </small>
            </Fragment>
          ))}
        </span>
      </button>
      {line ? <Lane bars={bars} {...line} /> : null}
    </li>
  );
}

/** The sign of each way a step ends, the same the thread has for it. */
const ENDED: { readonly [state in PlanStepState]?: LucideIcon } = {
  done: Check,
  failed: X,
  stopped: Minus,
};

/** The number of a step, or the sign of how it ended in its place. */
function StepSign({ state, number }: { state: PlanStepState; number: number }) {
  const Sign = ENDED[state];
  if (!Sign) return <span className="plan-number">{number}</span>;
  return (
    <span className="plan-number">
      <Sign aria-hidden />
      {/* What stands under the title says every other end. */}
      <span className="sr-only">{state === "done" ? `${number} done` : number}</span>
    </span>
  );
}

interface Part {
  readonly key: string;
  readonly is: ReactNode;
  readonly inLanes?: boolean;
}

/** The states whose word is the last thing a step says, and stands out. */
const STANDS_OUT: ReadonlySet<PlanStepState> = new Set(["working", "needs_you", "failed"]);

/**
 * What stands under the title of a step: its files, or who does it, then when it happens. The lanes
 * already draw that last one, so it is there to be read where they are not.
 */
function Beside({ row: { state, says, when, files } }: { row: CardStep }) {
  const last = STANDS_OUT.has(state) ? says.length - 1 : -1;
  const parts: Part[] = says.map((text, at) => ({
    key: text,
    is: at === last ? <em>{text}</em> : <PlainText text={text} />,
  }));
  const [first, ...rest] = parts;
  const time: Part[] = when ? [{ key: "when", is: when, inLanes: files.length > 0 }] : [];
  const all: Part[] =
    files.length > 0
      ? [{ key: "files", is: <Files files={files} /> }, ...parts, ...time]
      : [...(first ? [first] : []), ...time, ...rest];
  return all.map(({ key, is, inLanes }, at) => (
    <span key={key} className={inLanes ? "plan-in-lanes" : undefined}>
      {at > 0 ? " · " : null}
      {is}
    </span>
  ));
}

function Files({ files }: { files: readonly string[] }) {
  return files.map((file, at) => (
    <Fragment key={file}>
      {at > 0 ? ", " : null}
      <code>{file}</code>
    </Fragment>
  ));
}

/** What a person decides or does between two steps, and how long is left when a moment is set. */
function PersonRow({
  person: { who, what, when, until, past = false, bars },
  line,
}: {
  person: CardPerson;
  line: Line;
}) {
  return (
    <li className="plan-between" data-kind="person" data-past={past}>
      <span className="plan-sign">
        {past ? <Check aria-hidden /> : <Diamond aria-hidden />}
        {past ? <span className="sr-only">done</span> : null}
      </span>
      <p>
        <b>{who}</b> <PlainText text={what} />
        {when || until != null ? (
          <>
            {" "}
            <small>
              {when ? <PlainText text={when} /> : null}
              {when && until != null ? " · " : null}
              {until != null ? <Until at={until} /> : null}
            </small>
          </>
        ) : null}
      </p>
      {line ? <Lane bars={bars} {...line} /> : null}
    </li>
  );
}
