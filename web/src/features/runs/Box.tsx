import {
  ArrowRight,
  ArrowUp,
  Check,
  ChevronDown,
  CornerUpLeft,
  GitBranch,
  Square,
  ThumbsUp,
  X,
} from "lucide-react";
import { DropdownMenu } from "radix-ui";
import { useContext, useEffect, useId, useLayoutEffect, useReducer, useRef, useState } from "react";
import { AgentFace } from "../../components/AgentFace";
import { Sign } from "../../components/count/Sign";
import { OperationInputs } from "../../components/OperationInputs";
import { Picker } from "../../components/Picker";
import { ErrorBanner } from "../../components/StateNotice";
import { LevelMark, UsageBar } from "../../components/UsageMeter";
import { GrowingText, WritingBox } from "../../components/WritingBox";
import { markOf } from "../../lib/marks";
import { AgentName } from "../models/AgentName";
import { ModelList, ModelsFooter } from "../models/ModelList";
import type { ModelPill } from "../models/nextModel";
import { ProviderMark } from "../models/ProviderMark";
import { spokenAgentProfile } from "../models/roleBinding";
import { AmountToAdd } from "./AmountToAdd";
import { Confirming } from "./Confirming";
import { LeewayLine, LeewayWays } from "./Leeway";
import { Lines } from "./Lines";
import { PlainText } from "./PlainText";
import { keepFocus, oncePerPress } from "./presses";
import { MESSAGE_FIELD } from "./runPage";
import { useRunScreen } from "./runScreen";
import {
  AN_AMOUNT,
  type Button,
  isAnAgent,
  type KeptNote,
  NOBODY_WORKS,
  type PlanFit,
  READING_OPTIONS,
  type Recipient,
  type TonedLine,
  UNCHECKED_INPUTS,
  type Writing,
} from "./runWindow";
import { RunMeter } from "./UsageCard";
import { useClock, useWindow } from "./useLiveRun";
import { BuilderContext } from "./WorkflowBuilder";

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
  if (box.kind === "reading" && model.untold) return <RunMeter />;
  if (box.kind === "read_only" && box.says !== NOBODY_WORKS) {
    return (
      <div className="run-read-only">
        <p>{box.says}</p>
        <RunMeter />
      </div>
    );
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
  const agent = box && isAnAgent(box.to);
  const primary = agent ? (box.buttons.find(({ main }) => main) ?? null) : null;
  const privateQuestion = primary?.press.kind === "ask_in_side_chat";
  const placeholder = privateQuestion ? "Ask in side chat…" : (box?.placeholder ?? hint);
  return (
    <>
      {box ? <Above box={box} /> : null}
      <label htmlFor={MESSAGE_FIELD} className="sr-only">
        {privateQuestion ? "Ask in side chat, only you" : placeholder || "Message"}
      </label>
      <GrowingText
        id={MESSAGE_FIELD}
        className="run-text"
        readOnly={box === null}
        placeholder={placeholder}
        value={box?.text ?? ""}
        onChange={({ target }) => live.act({ kind: "write", text: target.value })}
      />
      {box ? (
        <Bar box={box} primary={primary} />
      ) : (
        <div className="run-bar run-delivery">
          <RunMeter />
        </div>
      )}
    </>
  );
}

/** What a person reads before they write: what is asked, and what already goes with an answer. */
function Above({ box }: { box: Writing }) {
  const { live } = useRunScreen();
  const [initialDone] = useState(() => new Set(box.done.map((line) => line.text)));
  const decisionId = box.to.kind === "decision" ? box.to.decision : null;
  const openedPlacesErr = live.openedPlacesError(decisionId);
  return (
    <div className="run-above">
      {box.done.length > 0 ? (
        <div className="run-done">
          {box.done.map((line) => (
            <div
              key={line.text}
              role={line.tone === "bad" && !initialDone.has(line.text) ? "alert" : undefined}
            >
              <Lines lines={[line]} />
            </div>
          ))}
        </div>
      ) : null}
      {openedPlacesErr && decisionId ? (
        <ErrorBanner error={openedPlacesErr} onRetry={() => live.retryOpenedPlaces(decisionId)} />
      ) : null}
      {box.heading === null ? null : <Asked box={box} />}
      {box.leeway?.options ? <LeewayWays options={box.leeway.options} /> : null}
      {box.mayNotFit ? <MayNotFit fit={box.mayNotFit} /> : null}
      {box.amount ? (
        <AmountToAdd field={box.amount} example={box.amount.proposed || AN_AMOUNT} />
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
  const { heading, leeway, details, which } = box;
  const builder = useContext(BuilderContext);
  const card = builder && box.to.kind === "decision" ? live.model.questions(box.to.decision) : null;
  if (card && !leeway && !which && !Object.keys(box.uncheckedInputs).length) {
    return <Lines lines={details.filter((line) => line.tone !== "plain" || line.opens)} />;
  }
  const mark = markOf("Asks", box.asks);
  return (
    <div className="run-asked" data-mark={mark}>
      <Sign of={mark} />
      <div>
        <h2>{heading === null ? null : <PlainText text={heading} />}</h2>
        {leeway ? <LeewayLine line={leeway.line} open={leeway.options !== null} /> : null}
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

function MayNotFit({ fit: { title, line, meter, expected } }: { fit: PlanFit }) {
  return (
    <div className="run-fits">
      <h3>
        <LevelMark level="near" />
        {title}
      </h3>
      <UsageBar of={meter} expected={expected} size="block" />
      <p className="run-line">{line}</p>
    </div>
  );
}

function NoteRow({ note }: { note: KeptNote }) {
  const { live } = useRunScreen();
  const { place, words, says, standing, editable } = note;
  return (
    <div className="run-note">
      <div>
        <small>{place}</small>
        <p>{words}</p>
        {says ? (
          <p
            className="run-line"
            data-mark={markOf("NoteStanding", standing)}
            data-toned={standing.kind === "not_kept"}
          >
            {says}
          </p>
        ) : null}
      </div>
      {editable ? (
        <>
          <button
            type="button"
            className="run-link"
            aria-label={`Open the note on ${place}`}
            onMouseDown={keepFocus}
            onClick={() => live.act({ kind: "open_note", note })}
          >
            Open
          </button>
          <button
            type="button"
            className="run-link"
            aria-label={`Remove the note on ${place}`}
            onMouseDown={keepFocus}
            onClick={() => live.act({ kind: "remove_note", note })}
          >
            Remove
          </button>
        </>
      ) : null}
    </div>
  );
}

/** Whom it goes to and what can be done with it. */
function Bar({ box, primary }: { box: Writing; primary: Button | null }) {
  const builder = useContext(BuilderContext);
  const { buttons, note, off, to, whyOff } = box;
  const recipient = box.shownRecipients.find(({ chosen }) => chosen);
  const privateQuestion = primary?.press.kind === "ask_in_side_chat";
  const aside = buttons.find(({ press }) => press.kind === "ask_in_side_chat");
  // What passes in a moment stands where there is room for it, so that the box keeps its size.
  const waits = to.kind === "next_agent";
  const passes = waits ? whyOff : box.details.flatMap(readsOptions);
  return (
    <>
      {builder?.blocked && to.kind === "decision" && builder.review?.id === to.decision ? (
        <p className="run-why run-line" data-tone="caution" role="status">
          {builder.blocked}
        </p>
      ) : null}
      {off ? (
        <div className="run-why">
          <Lines lines={[off]} />
        </div>
      ) : null}
      {!waits && whyOff.length > 0 ? (
        <div className="run-why">
          {whyOff.map((words) => (
            <p key={words} className="run-line">
              <PlainText text={words} />
            </p>
          ))}
        </div>
      ) : null}
      <div className={primary ? "run-bar run-delivery" : "run-bar"} data-private={privateQuestion}>
        <span className="run-whom">
          {recipient ? (
            <Recipients box={box} current={recipient} privateQuestion={privateQuestion} />
          ) : null}
          {off
            ? null
            : passes.map((words) => (
                <span key={words} className="run-to run-passing">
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
        <RunMeter />
        {aside && !primary ? <BoxButton button={aside} box={box} /> : null}
        {primary ? (
          <BoxButton
            button={primary}
            box={box}
            send={
              privateQuestion || !recipient
                ? primary.label
                : `Send to ${recipient.label.replace(/^To /, "")}`
            }
          />
        ) : (
          <div className="run-options">
            {buttons.map((button) => {
              if (button.press.kind === "ask_in_side_chat") return null;
              return button.model ? (
                // One key for all, so its picker stays open when a pick hands it to another button.
                <span key="model" className="run-goes-on">
                  <NextModelPill pill={button.model} off={box.off?.text ?? null} />
                  <BoxButton key={keyOf(button)} button={button} box={box} />
                </span>
              ) : (
                <BoxButton key={keyOf(button)} button={button} box={box} />
              );
            })}
          </div>
        )}
      </div>
    </>
  );
}

function keyOf({ press }: Button): string {
  return press.kind === "option" ? `option:${press.option}` : press.kind;
}

/** The line that says the options are on their way, which stands in the bar and not in the text. */
function readsOptions({ text }: TonedLine): readonly string[] {
  return text === READING_OPTIONS ? [text] : [];
}

function Recipients({
  box,
  current,
  privateQuestion,
}: {
  box: Writing;
  current: Recipient;
  privateQuestion: boolean;
}) {
  const { live } = useRunScreen();
  const { shownRecipients: recipients, mayAsk } = box;
  const interrupt = box.buttons.find(({ press }) => press.kind === "interrupt");
  const label = privateQuestion ? "Side chat" : current.label;
  const name = label.replace(/^To /, "").split(" · ")[0];
  const avatar = privateQuestion ? <PrivateChatMark /> : <RecipientMark recipient={current} />;
  const description = privateQuestion ? "Only you" : profileDescription(current);
  const change = interrupt ? "Change recipient or interrupt turn" : "Change recipient";
  if (recipients.length === 1 && !mayAsk && !interrupt) {
    return (
      <span className="run-to" title={description}>
        {avatar}
        {label}
      </span>
    );
  }
  return (
    <DropdownMenu.Root modal={false}>
      <DropdownMenu.Trigger asChild>
        <button
          type="button"
          className="run-to"
          aria-label={`Recipient: ${label}`}
          aria-description={description}
          title={
            privateQuestion
              ? "Side chat · Only you"
              : [description, change].filter(Boolean).join(". ")
          }
        >
          {avatar}
          <span>{name}</span>
          <ChevronDown aria-hidden />
        </button>
      </DropdownMenu.Trigger>
      <span role="status" className="sr-only">
        {privateQuestion ? "Side chat. Only you can see this question." : label}
      </span>
      <DropdownMenu.Portal>
        <DropdownMenu.Content
          className="run-menu run-recipients"
          aria-label="Recipient"
          side="top"
          align="start"
          sideOffset={5}
          collisionPadding={8}
          onCloseAutoFocus={(event) => {
            if (document.activeElement !== document.body) event.preventDefault();
          }}
        >
          <DropdownMenu.Label>Send to</DropdownMenu.Label>
          <DropdownMenu.RadioGroup value={privateQuestion ? "side_chat" : current.id}>
            {recipients.map((recipient) => {
              const { id, label, to } = recipient;
              const details = profileDescription(recipient);
              return (
                <DropdownMenu.RadioItem
                  key={id}
                  value={id}
                  aria-label={label}
                  aria-description={details}
                  title={details}
                  onSelect={() =>
                    live.act(
                      id === current.id && isAnAgent(to)
                        ? { kind: "address_message", audience: "agent" }
                        : { kind: "write_to", to },
                    )
                  }
                >
                  <RecipientMark recipient={recipient} />
                  <span>{label.replace(/^To /, "")}</span>
                  <DropdownMenu.ItemIndicator>
                    <Check aria-hidden />
                  </DropdownMenu.ItemIndicator>
                </DropdownMenu.RadioItem>
              );
            })}
            {mayAsk ? (
              <DropdownMenu.RadioItem
                value="side_chat"
                aria-label="Side chat"
                aria-description="Only you"
                onSelect={() => live.act({ kind: "address_message", audience: "side_chat" })}
              >
                <PrivateChatMark />
                Side chat <small>Only you</small>
                <DropdownMenu.ItemIndicator>
                  <Check aria-hidden />
                </DropdownMenu.ItemIndicator>
              </DropdownMenu.RadioItem>
            ) : null}
          </DropdownMenu.RadioGroup>
          {interrupt ? (
            <>
              <DropdownMenu.Separator />
              <DropdownMenu.Item
                disabled={interrupt.off !== null}
                title={interrupt.off ?? undefined}
                onKeyDown={oncePerPress}
                onSelect={() => live.act({ kind: "press", press: interrupt.press })}
              >
                <Square aria-hidden />
                {interrupt.label}
              </DropdownMenu.Item>
            </>
          ) : null}
        </DropdownMenu.Content>
      </DropdownMenu.Portal>
    </DropdownMenu.Root>
  );
}

function profileDescription({ agent_profile: profile, icon }: Recipient) {
  if (!profile) return undefined;
  return icon ? `Agent profile ${profile} · ${icon}` : `Agent profile ${profile}`;
}

function RecipientMark({ recipient }: { recipient: Recipient }) {
  return isAnAgent(recipient.to) ? (
    <AgentFace icon={recipient.icon} size={25} />
  ) : (
    <GitBranch aria-hidden />
  );
}

function PrivateChatMark() {
  return (
    <svg aria-hidden className="run-avatar run-private" viewBox="0 0 28 28" fill="currentColor">
      <path d="M14 2.8c7 0 11.8 4.2 11.8 10.4 0 6.5-5.9 10.7-12.8 10.4-1.2-.1-2.6-.5-3.5-.8-1.7 1.2-4 1.9-6 2.1a.96.96 0 0 1-.9-1.5c1.1-1.9 1.6-3.5 1.7-4.7a10.5 10.5 0 0 1-2.1-6C2.2 7 7.7 2.8 14 2.8Z" />
      <path
        d="M11.4 12.5v-1.8a2.7 2.7 0 0 1 5.4 0v1.8"
        fill="none"
        stroke="var(--s-surface-base)"
        strokeWidth="1.9"
      />
      <rect fill="var(--s-surface-base)" x="9.9" y="12" width="8.4" height="6.3" rx="1.6" />
    </svg>
  );
}

const DIRECTION = {
  forward: { Arrow: ArrowRight, says: ", goes to" },
  return: { Arrow: CornerUpLeft, says: ", returns to" },
};

function BoxButton({ button, box, send }: { button: Button; box: Writing; send?: string }) {
  const { live } = useRunScreen();
  const builder = useContext(BuilderContext);
  const why = useId();
  const { press, label, to, main, recommended } = button;
  const reviewOption =
    press.kind === "option" && box.to.kind === "decision" && box.to.decision === builder?.review?.id
      ? press.option
      : null;
  const blocked = reviewOption === "accept" ? builder?.blocked : null;
  const fixNote = reviewOption === "revise" && !box.text ? builder?.fixNote : null;
  const off = box.off?.text ?? button.off ?? blocked;
  const asks = press.kind === "ask_in_side_chat";
  const route = to && DIRECTION[to.direction];
  const name = send ?? (asks ? label : undefined);
  return (
    <button
      type="button"
      className={send ? "run-button run-send" : asks ? "run-button run-private" : "run-button"}
      data-main={main}
      aria-label={name}
      aria-keyshortcuts={main ? "Control+Enter Meta+Enter" : undefined}
      aria-disabled={off !== null}
      aria-describedby={off === null ? undefined : why}
      title={off ?? name}
      onKeyDown={oncePerPress}
      onMouseDown={keepFocus}
      onClick={() => {
        if (blocked) return;
        if (fixNote && !off) live.act({ kind: "write", text: fixNote });
        live.act({ kind: "press", press });
        // What it lacks is words, so that is where the person goes.
        if (button.off !== null && press.kind !== "option") writeInTheBox();
      }}
    >
      {send ? (
        <span>
          <ArrowUp aria-hidden />
        </span>
      ) : asks ? (
        <>
          <PrivateChatMark />
          {main ? label : null}
        </>
      ) : (
        <>
          <span>
            {fixNote ? "Request a fix" : label}
            {recommended ? (
              <span className="run-recommended">
                <ThumbsUp aria-hidden />
                <span className="sr-only">, recommended</span>
              </span>
            ) : null}
          </span>
          {to && route ? (
            <small>
              <route.Arrow aria-hidden />
              <span className="sr-only">{route.says}</span> <span>{to.node}</span>
            </small>
          ) : null}
        </>
      )}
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
  const { target } = pill;
  const reviewer = target?.reviewer ? `${target.reviewer} · ` : "";
  const description = target
    ? reviewer + spokenAgentProfile(target)
    : `Workflow role: ${pill.role}${pill.icon ? ` · ${pill.icon}` : ""}`;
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
          title={off ?? description}
          aria-label={pill.spoken}
          aria-description={description}
        >
          {pill.icon ? (
            <AgentFace icon={pill.icon} size={19} />
          ) : pill.provider ? (
            <ProviderMark cli={pill.cli} />
          ) : null}
          <span>{pill.label}</span>
          <ChevronDown aria-hidden />
        </button>
      }
    >
      {view ? (
        <>
          {target && (
            <div className="picker-back">
              <span className="pl-2 [overflow-wrap:anywhere]">
                {reviewer}
                <AgentName {...target} />
              </span>
            </div>
          )}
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
