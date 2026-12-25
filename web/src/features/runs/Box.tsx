import {
  ChevronDown,
  CircleAlert,
  CircleHelp,
  Diamond,
  GitBranch,
  type LucideIcon,
  MessageCircleQuestion,
  ThumbsUp,
  X,
} from "lucide-react";
import { useEffect, useId, useLayoutEffect, useReducer, useRef, useState } from "react";
import { OperationInputs } from "../../components/OperationInputs";
import { Picker } from "../../components/Picker";
import { GrowingText, WritingBox } from "../../components/WritingBox";
import { ModelList, ModelsFooter } from "../models/ModelList";
import type { ModelPill } from "../models/nextModel";
import { ProviderMark } from "../models/ProviderMark";
import { Confirming } from "./Confirming";
import { Lines } from "./Lines";
import { PlainText } from "./PlainText";
import { keepFocus, oncePerPress } from "./presses";
import { MESSAGE_FIELD } from "./runPage";
import { useRunScreen } from "./runScreen";
import {
  type Button,
  type KeptNote,
  NOBODY_WORKS,
  READING_OPTIONS,
  UNCHECKED_INPUTS,
  type Writing,
} from "./runWindow";
import { useClock, useWindow } from "./useLiveRun";

/**
 * The place at the bottom of the window where a person writes to the run, answers it and signs.
 * It is one box at every moment: only what stands around its text changes.
 */
export function Box() {
  const { live } = useRunScreen();
  const now = useClock(live);
  const model = useWindow(live);
  const box = model.writingBox(now);
  const parts = useRef<HTMLDivElement>(null);
  // A confirmation is at least as tall as what the person pressed in, or the thread over it would
  // move while they decide.
  const [written, setWritten] = useState(0);
  const confirms = box.kind === "confirming";
  useLayoutEffect(() => {
    if (!confirms && parts.current) setWritten(parts.current.offsetHeight);
  });
  usePaintIn(box.kind === "confirming" ? box.armedAt - now : 0);
  // A thread nobody can tell has nothing to write about: only what goes on without it stays.
  if (box.kind === "reading" && model.untold) return null;
  if (box.kind === "read_only" && box.says !== NOBODY_WORKS) {
    return <p className="run-read-only">{box.says}</p>;
  }
  return (
    <WritingBox label="Write to the run">
      <div
        ref={parts}
        className="run-box"
        style={confirms ? { minHeight: `${written}px` } : undefined}
      >
        {box.kind === "confirming" ? (
          <Confirming confirmation={box} now={now} />
        ) : (
          <WritingParts
            box={box.kind === "writing" ? box : null}
            hint={box.kind === "read_only" ? box.says : ""}
          />
        )}
      </div>
    </WritingBox>
  );
}

/** Paints the caller once `delay` milliseconds pass, sooner than the clock of the window would. */
function usePaintIn(delay: number): void {
  const [, paint] = useReducer((painted: number) => painted + 1, 0);
  useEffect(() => {
    if (delay <= 0) return;
    const timer = setTimeout(paint, delay);
    return () => clearTimeout(timer);
  }, [delay]);
}

/**
 * The box while a person writes. With no `box` nothing can be sent: the thread is on its way, or no
 * agent works. It keeps its size then, because the next agent comes in a moment, and says `hint`.
 */
function WritingParts({ box, hint }: { box: Writing | null; hint: string }) {
  const { live } = useRunScreen();
  const placeholder = box?.placeholder ?? hint;
  return (
    <>
      {box ? <Above box={box} /> : null}
      <label htmlFor={MESSAGE_FIELD} className="sr-only">
        {placeholder || "Message"}
      </label>
      <GrowingText
        id={MESSAGE_FIELD}
        className="run-text"
        readOnly={box === null}
        placeholder={placeholder}
        value={box?.text ?? ""}
        onChange={({ target }) => live.act({ kind: "write", text: target.value })}
      />
      {box ? <Bar box={box} /> : <div className="run-bar" />}
    </>
  );
}

/** What a person reads before they write: what is asked, and what already goes with an answer. */
function Above({ box }: { box: Writing }) {
  const { live } = useRunScreen();
  const amount = useId();
  return (
    <div className="run-above">
      {box.done.length > 0 ? (
        <div className="run-done">
          <Lines lines={box.done} />
        </div>
      ) : null}
      {box.heading === null ? null : <Asked box={box} />}
      {box.amount ? (
        <div className="run-amount">
          <label htmlFor={amount}>{box.amount.label}</label>
          <input
            id={amount}
            type="text"
            value={box.amount.text}
            placeholder={box.amount.proposed}
            onChange={({ target }) => live.act({ kind: "set_amount", amount: target.value })}
          />
        </div>
      ) : null}
      {box.notes.map((note) => (
        <NoteRow key={`${note.place}:${note.standing.kind}:${note.words}`} note={note} />
      ))}
      {box.quote === null ? null : (
        <div className="run-quoted">
          <span className="run-chip">
            {box.quote}
            <button
              type="button"
              aria-label="Remove quote"
              onMouseDown={keepFocus}
              onClick={() => live.act({ kind: "drop_quote" })}
            >
              <X aria-hidden />
            </button>
          </span>
          {box.keepsNote ? (
            <button
              type="button"
              className="run-button run-small"
              onMouseDown={keepFocus}
              onClick={() => live.act({ kind: "keep_note" })}
            >
              Keep note
            </button>
          ) : null}
        </div>
      )}
    </div>
  );
}

function Asked({ box }: { box: Writing }) {
  const { live } = useRunScreen();
  const { heading, details, which } = box;
  const [Sign, tone] = signOf(box, live.model.thread?.entries ?? []);
  return (
    <div className="run-asked" data-tone={tone}>
      <Sign aria-hidden />
      <div>
        <h2>{heading === null ? null : <PlainText text={heading} />}</h2>
        <Lines lines={details.filter(({ text }) => text !== READING_OPTIONS)} />
        <OperationInputs compact title={UNCHECKED_INPUTS} inputs={box.uncheckedInputs} />
      </div>
      {which ? (
        <button
          type="button"
          className="run-link"
          onMouseDown={keepFocus}
          onClick={() => live.act({ kind: "go_to", decision: which.next })}
        >
          {which.words}
        </button>
      ) : null}
    </div>
  );
}

type AskedTone = "caution" | "bad" | "plain";

function signOf(
  { to }: Writing,
  entries: NonNullable<ReturnType<typeof useWindow>["thread"]>["entries"],
): readonly [LucideIcon, AskedTone] {
  if (to.kind !== "decision") return [CircleAlert, "plain"];
  const asks = entries.flatMap(({ body }) =>
    body.kind === "decision" && body.decision === to.decision ? [body.decision_kind] : [],
  )[0];
  switch (asks) {
    case "failure":
      return [CircleAlert, "bad"];
    case "questions":
      return [CircleHelp, "caution"];
    default:
      return [Diamond, "caution"];
  }
}

function NoteRow({ note }: { note: KeptNote }) {
  const { live } = useRunScreen();
  const { part, passage, place, words, says, standing, removable } = note;
  const mine = standing.kind !== "kept" || standing.by === null;
  return (
    <div className="run-note">
      <div>
        <small>{place}</small>
        <p>{words}</p>
        {says ? (
          <p className="run-line" data-tone={standing.kind === "not_kept" ? "bad" : undefined}>
            {says}
          </p>
        ) : null}
      </div>
      {mine && standing.kind !== "keeping" ? (
        <button
          type="button"
          className="run-link"
          aria-label={`Open the note on ${place}`}
          onMouseDown={keepFocus}
          onClick={() => live.act({ kind: "open_note", part, passage })}
        >
          Open
        </button>
      ) : null}
      {removable ? (
        <button
          type="button"
          className="run-link"
          aria-label={`Remove the note on ${place}`}
          onMouseDown={keepFocus}
          onClick={() => live.act({ kind: "remove_note", part, passage })}
        >
          Remove
        </button>
      ) : null}
    </div>
  );
}

/** Whom it goes to and what can be done with it. */
function Bar({ box }: { box: Writing }) {
  const { recipients, buttons, note, off, to } = box;
  const aside = buttons.filter(({ press }) => press.kind === "ask_in_side_chat");
  const others = buttons.filter(({ press }) => press.kind !== "ask_in_side_chat");
  // The daemon names first the option that goes forward, and it stands last, where Send does.
  const ends = to.kind === "decision" ? others.toReversed() : others;
  const why = [...new Set(others.filter((button) => saysWhyOff(button, box)).map(whyOff(others)))];
  // What passes in a moment stands where there is room for it, so that the box keeps its size.
  const passes =
    to.kind === "next_agent"
      ? why.splice(0)
      : box.details.flatMap(({ text }) => (text === READING_OPTIONS ? [text] : []));
  return (
    <>
      {off ? (
        <div className="run-why">
          <Lines lines={[off]} />
        </div>
      ) : null}
      {!off && why.length > 0 ? (
        <div className="run-why">
          {why.map((words) => (
            <p key={words} className="run-line">
              <PlainText text={words} />
            </p>
          ))}
        </div>
      ) : null}
      <div className="run-bar">
        <span className="run-whom">
          <Recipients box={box} />
          {off
            ? null
            : passes.map((words) => (
                <span key={words} className="run-to">
                  {words}
                </span>
              ))}
        </span>
        {note ? (
          <span className="run-from">
            <GitBranch aria-hidden />
            {note}
          </span>
        ) : null}
        {aside.map((button) => (
          <BoxButton key={button.label} button={button} box={box} />
        ))}
        {recipients.length > 0 ? <span className="run-spring" /> : null}
        {ends.map((button) =>
          button.model ? (
            // One key for all, so its picker stays open when a pick hands it to another button.
            <span key="model" className="run-goes-on">
              <NextModelPill pill={button.model} off={box.off?.text ?? null} />
              <BoxButton key={keyOf(button)} button={button} box={box} />
            </span>
          ) : (
            <BoxButton key={keyOf(button)} button={button} box={box} />
          ),
        )}
      </div>
    </>
  );
}

function keyOf({ press }: Button): string {
  return press.kind === "option" ? `option:${press.option}` : press.kind;
}

/** Whether the reason needs a line: that something has to be written shows by itself. */
function saysWhyOff({ off, press }: Button, { text, quote, to }: Writing): boolean {
  if (off === null) return false;
  return (
    press.kind === "option" || to.kind === "next_agent" || text.trim() !== "" || quote !== null
  );
}

/** The reason, after the name of its button where another one stands beside it. */
function whyOff(buttons: readonly Button[]) {
  return ({ label, off }: Button) => (buttons.length > 1 ? `${label}: ${off}` : (off ?? ""));
}

function Recipients({ box: { recipients, to } }: { box: Writing }) {
  const { live } = useRunScreen();
  if (recipients.length > 1) {
    return (
      <span className="run-to">
        <select
          aria-label="Recipient"
          value={recipients.findIndex(({ chosen }) => chosen)}
          onChange={({ target }) => {
            const recipient = recipients[Number(target.value)];
            if (recipient) live.act({ kind: "write_to", to: recipient.to });
          }}
        >
          {recipients.map(({ label }, at) => (
            <option key={label} value={at}>
              {label}
            </option>
          ))}
        </select>
      </span>
    );
  }
  // What the box says over the text already tells whom an answer or another run is for.
  const alone = to.kind === "session" || to.kind === "next_agent" ? recipients[0]?.label : null;
  return alone ? <span className="run-to">{alone}</span> : null;
}

function BoxButton({ button, box }: { button: Button; box: Writing }) {
  const { live } = useRunScreen();
  const why = useId();
  const { press, label, to, main, recommended } = button;
  const off = box.off?.text ?? button.off;
  const quiet = !main && (press.kind === "ask_in_side_chat" || press.kind === "interrupt");
  return (
    <button
      type="button"
      className="run-button"
      data-main={main}
      data-quiet={quiet}
      aria-disabled={off !== null}
      aria-describedby={off === null ? undefined : why}
      title={off ?? undefined}
      onKeyDown={oncePerPress}
      onMouseDown={keepFocus}
      onClick={() => {
        live.act({ kind: "press", press });
        // What it lacks is words, so that is where the person goes.
        if (button.off !== null && press.kind !== "option") writeInTheBox();
      }}
    >
      {press.kind === "ask_in_side_chat" ? <MessageCircleQuestion aria-hidden /> : null}
      {label}
      {to === null ? null : <small> → {to}</small>}
      {recommended ? (
        <span className="run-recommended">
          <ThumbsUp aria-hidden />
          <span className="sr-only">, recommended</span>
        </span>
      ) : null}
      {off === null ? null : (
        <span id={why} hidden>
          {off}
        </span>
      )}
    </button>
  );
}

/** The model the button after it goes on with, and the picker of another one. */
function NextModelPill({ pill, off }: { pill: ModelPill; off: string | null }) {
  const { live } = useRunScreen();
  const view = live.model.models(useClock(live));
  const close = () => live.act({ kind: "model", act: { kind: "close" } });
  return (
    <Picker
      label="Model"
      sheetTitle="Model"
      align="end"
      open={view !== null}
      onOpenChange={(open) => {
        if (open) live.act({ kind: "model", act: { kind: "open" } });
        else close();
      }}
      trigger={
        <button
          type="button"
          className="pill"
          data-pill="open"
          aria-disabled={off !== null}
          title={off ?? undefined}
          aria-label={pill.spoken}
        >
          {pill.provider === null ? null : <ProviderMark cli={pill.cli} />}
          <span>{pill.label}</span>
          <ChevronDown aria-hidden />
        </button>
      }
    >
      {view ? (
        <>
          <ModelList
            view={view}
            onAct={(step) => live.act({ kind: "model", act: { kind: "step", step } })}
            onDone={close}
          />
          <ModelsFooter
            footer={view.footer}
            onLook={() =>
              live.act({ kind: "model", act: { kind: "step", step: { kind: "look_for_new" } } })
            }
          />
        </>
      ) : null}
    </Picker>
  );
}

/** Puts the person at the end of what they wrote. */
export function writeInTheBox(): void {
  const text = document.getElementById(MESSAGE_FIELD);
  if (!(text instanceof HTMLTextAreaElement)) return;
  text.focus({ preventScroll: true });
  if (text.selectionEnd === 0) text.setSelectionRange(text.value.length, text.value.length);
}
