import { useContext, useId, useLayoutEffect, useRef, useState } from "react";
import { OperationInputs } from "../../components/OperationInputs";
import { AmountToAdd, GrantedLimit } from "./AmountToAdd";
import { evidenceAt } from "./evidence/evidence";
import { Lines } from "./Lines";
import { addressOf, cardPartAt } from "./places";
import { keepFocus, oncePerPress } from "./presses";
import { useRunScreen } from "./runScreen";
import {
  type Acknowledge,
  type Confirmation,
  type LimitForm,
  type NoteGoing,
  READ_AGAIN,
  UNCHECKED_INPUTS,
} from "./runWindow";
import { RunMeter } from "./UsageCard";
import { BuilderContext } from "./WorkflowBuilder";
import { WorkflowName } from "./WorkflowDraftSave";
import { matchesReview } from "./workflowDraft";

/** The id of the confirmation, which takes the focus when it opens. */
export const CONFIRMATION = "run-confirmation";
/** Its text counts as read this close to its end, in pixels: zoom leaves fractions of one. */
const READ_TO_THE_END = 4;

export function Confirming({ confirmation, now }: { confirmation: Confirmation; now: number }) {
  const { live } = useRunScreen();
  const builder = useContext(BuilderContext);
  const choice = builder && live.model.chosenEntry();
  const accepting =
    choice?.view.node === "review" && choice.entry.option === "accept" ? builder : null;
  const naming = accepting?.canSave ? accepting : null;
  const { title, refused, sending, armedAt, endsSomething } = confirmation;
  const blocked =
    confirmation.blocked ??
    accepting?.blocked ??
    (accepting && (!accepting.draft || !choice || !matchesReview(accepting.draft, choice.view))
      ? "The draft changed. Go back and review it again."
      : null);
  const { lines, answers, notes, uncheckedInputs, acknowledge } = confirmation;
  const { text, read, goOn } = useReadToTheEnd(
    JSON.stringify([lines, answers, notes, uncheckedInputs, acknowledge?.heading]),
  );
  const [heading, why] = [useId(), useId()];
  const off = blocked !== null || !read || !!(naming && !naming.maySubmit);
  const confirm = () => {
    if (!read) return goOn();
    if (off) return;
    if (naming) live.act({ kind: "confirm", onResolved: naming.submit });
    else live.act({ kind: "confirm" });
  };
  return (
    <section
      id={CONFIRMATION}
      className="run-confirmation"
      aria-labelledby={heading}
      tabIndex={-1}
      data-ends={endsSomething}
    >
      <div ref={text} className="run-to-sign" tabIndex={read ? undefined : 0}>
        <h2 id={heading}>{naming ? "Approve this workflow?" : title}</h2>
        <Lines lines={lines} />
        {confirmation.granted ? <GrantedLimit granted={confirmation.granted} /> : null}
        <OperationInputs compact title={UNCHECKED_INPUTS} inputs={uncheckedInputs} />
        <Lines lines={answers} />
        {notes.map((note) => (
          <Going key={`${note.place}:${note.words}`} note={note} />
        ))}
        {confirmation.limit ? <Limit limit={confirmation.limit} /> : null}
        {acknowledge ? <Unopened unopened={acknowledge} /> : null}
        {naming ? <WorkflowName builder={naming} disabled={sending} /> : null}
      </div>
      <div className="run-signs">
        <p>{confirmation.signs}</p>
        {refused ? (
          <p role="alert" className="run-line" data-tone="bad">
            {refused}
          </p>
        ) : null}
        {/* It arms before anybody could read why it is off. */}
        <p id={why} className={now < armedAt ? "sr-only" : "run-line"}>
          {blocked ?? (read ? "" : "Read to the last line before you sign.")}
        </p>
      </div>
      <div className="run-bar">
        <RunMeter />
        <div className="run-sign-buttons">
          <button
            type="button"
            className="run-button"
            data-quiet
            aria-disabled={sending}
            onMouseDown={keepFocus}
            onClick={() => live.act({ kind: "back" })}
          >
            Back
          </button>
          {naming && !confirmation.readsAgain ? (
            <button
              type="button"
              className="run-button"
              data-quiet
              disabled={blocked !== null || !read || sending}
              onKeyDown={oncePerPress}
              onMouseDown={keepFocus}
              onClick={() => live.act({ kind: "confirm" })}
            >
              Accept only
            </button>
          ) : null}
          {confirmation.readsAgain ? (
            <button
              type="button"
              className="run-button"
              data-main
              onMouseDown={keepFocus}
              onClick={() => live.act({ kind: "read_again" })}
            >
              {READ_AGAIN}
            </button>
          ) : (
            <button
              type="button"
              className="run-button"
              data-main
              aria-disabled={off}
              aria-describedby={why}
              onMouseDown={keepFocus}
              onKeyDown={oncePerPress}
              onClick={confirm}
            >
              {naming ? "Approve & save" : confirmation.confirm}
            </button>
          )}
        </div>
      </div>
    </section>
  );
}

/**
 * Whether the person had the whole of `words` in front of them: what does not fit has to be read to
 * its end. Other words, like the ones that come after `Reading what follows from it…`, start over.
 */
function useReadToTheEnd(words: string) {
  const text = useRef<HTMLDivElement>(null);
  const [readOnce, setReadOnce] = useState<string | null>(null);
  useLayoutEffect(() => {
    const at = text.current;
    if (!at) return;
    const look = () => {
      const left = at.scrollHeight - at.scrollTop - at.clientHeight;
      if (left <= READ_TO_THE_END) setReadOnce(words);
    };
    look();
    at.addEventListener("scroll", look, { passive: true });
    const sizes = new ResizeObserver(look);
    sizes.observe(at);
    return () => {
      at.removeEventListener("scroll", look);
      sizes.disconnect();
    };
  }, [words]);
  const goOn = () => {
    const at = text.current;
    at?.scrollBy({ top: at.clientHeight * 0.9 });
    at?.focus({ preventScroll: true });
  };
  return { text, read: readOnce === words, goOn };
}

function Going({ note: { place, words, goes, warning } }: { note: NoteGoing }) {
  return (
    <div className="run-going">
      <small>{place}</small>
      <p>{words}</p>
      <Lines lines={[goes]} />
      {warning ? (
        <p className="run-line" data-tone="caution">
          {warning}
        </p>
      ) : null}
    </div>
  );
}

/** The places nobody opened. Each opens from here, and the check goes on without them. */
function Unopened({ unopened: { heading, places, words, accepted } }: { unopened: Acknowledge }) {
  const { live, open, goToPart } = useRunScreen();
  return (
    <div className="run-unopened">
      <Lines lines={[{ tone: "caution", text: heading }]} />
      <ul>
        {places
          .filter(({ opened }) => !opened)
          .map(({ id, label }) => {
            const address = addressOf(live.model, live.model.decisionInTheBox(), id);
            const evidence = evidenceAt(address);
            const part = cardPartAt(live.model.thread, address);
            return (
              <li key={id}>
                {evidence || part ? (
                  <button
                    type="button"
                    className="run-link"
                    onClick={() => {
                      if (evidence) open(evidence);
                      else if (part) goToPart(part.entry, part.block, null);
                    }}
                  >
                    {label}
                  </button>
                ) : (
                  label
                )}
              </li>
            );
          })}
      </ul>
      <label>
        <input
          type="checkbox"
          checked={accepted}
          onChange={({ target }) => live.act({ kind: "accept", on: target.checked })}
        />
        {words}
      </label>
    </div>
  );
}

function Limit({ limit: { caps, cap, nodes, node, amount, placeholder } }: { limit: LimitForm }) {
  const { live } = useRunScreen();
  const id = useId();
  return (
    <>
      <div className="run-limit">
        <label htmlFor={`${id}-cap`}>Limit</label>
        <select
          id={`${id}-cap`}
          value={cap}
          onChange={({ target }) => {
            const chosen = caps.find((one) => one.cap === target.value);
            if (chosen) live.act({ kind: "set_limit", cap: chosen.cap, node });
          }}
        >
          {caps.map((one) => (
            <option key={one.cap} value={one.cap}>
              {one.label}
            </option>
          ))}
        </select>
        {nodes.length > 0 ? (
          <>
            <label htmlFor={`${id}-node`}>For</label>
            <select
              id={`${id}-node`}
              value={node ?? ""}
              onChange={({ target }) =>
                live.act({ kind: "set_limit", cap, node: target.value || null })
              }
            >
              <option value="">The whole run</option>
              {nodes.map((one) => (
                <option key={one} value={one}>
                  {one}
                </option>
              ))}
            </select>
          </>
        ) : null}
      </div>
      <AmountToAdd key={`${cap}:${node}`} field={amount} example={placeholder} />
    </>
  );
}
