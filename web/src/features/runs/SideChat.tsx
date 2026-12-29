import { ArrowRightLeft, ArrowUp, Check, CornerUpLeft, X } from "lucide-react";
import {
  type KeyboardEvent,
  type ReactNode,
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { Sign } from "../../components/count/Sign";
import { LevelMark, LimitBar, MeterAmount } from "../../components/UsageMeter";
import { GrowingText } from "../../components/WritingBox";
import { markOf } from "../../lib/marks";
import type { RunReference } from "../../protocol/generated";
import { CopyValue } from "./CopyValue";
import { evidenceCited } from "./evidence/evidence";
import { Status } from "./Header";
import { PlainText } from "./PlainText";
import { cardPartAt } from "./places";
import { keepFocus } from "./presses";
import { useRunScreen } from "./runScreen";
import { type ChatAct, type ChatCost, type ExchangeView, SIDE_CHAT_INTRO } from "./runWindow";
import { useClock, useWindow } from "./useLiveRun";

/** The id of the text a question is written in. */
export const QUESTION_FIELD = "run-question";
/** What stays over the last question, in pixels: the padding of the pane. */
const OVER_A_QUESTION = 14;

/** A private chat about the run, which reads it and never changes it. */
export function SideChat() {
  const { live } = useRunScreen();
  const model = useWindow(live);
  const act = (chat: ChatAct) => live.act({ kind: "chat", act: chat });
  const rows = model.sideChat();
  const heading = useId();
  return (
    <aside className="run-chat" aria-labelledby={heading} tabIndex={-1}>
      <header>
        <h2 id={heading}>Side chat</h2>
        <button type="button" onClick={() => act({ kind: "close" })}>
          <span className="run-wide">Close</span>
          <span className="run-narrow">Go to run</span>
        </button>
      </header>
      <RunStrip />
      <Log asked={rows.filter(({ kind }) => kind === "exchange").length}>
        <p className="run-quiet">{SIDE_CHAT_INTRO}</p>
        {rows.map((row, at) =>
          row.kind === "moment" ? (
            // biome-ignore lint/suspicious/noArrayIndexKey: the rows of a chat only grow
            <p key={at} className="run-moved">
              {row.words}
            </p>
          ) : (
            // biome-ignore lint/suspicious/noArrayIndexKey: as above, and one on its way has no id
            <Exchange key={at} exchange={row} act={act} />
          ),
        )}
      </Log>
      <AskBox act={act} />
    </aside>
  );
}

/** Over the run on a narrow screen, the chat says how it goes. */
function RunStrip() {
  const { live } = useRunScreen();
  const header = useWindow(live).header(useClock(live));
  return header ? (
    <p className="run-strip">
      <Status {...header} />
    </p>
  ) : null;
}

/**
 * The exchanges. The last question rises as its answer grows, up to the top of the pane, and stays
 * there: an answer is read from its first line. A person who scrolls keeps the place they chose.
 */
function Log({ asked, children }: { asked: number; children: ReactNode }) {
  const log = useRef<HTMLDivElement>(null);
  const placed = useRef<number | null>(null);
  const place = useCallback(() => {
    const pane = log.current;
    const last = [...(pane?.querySelectorAll<HTMLElement>(".run-exchange") ?? [])].at(-1);
    if (!pane) return;
    pane.scrollTop = last ? last.offsetTop - OVER_A_QUESTION : 0;
    placed.current = pane.scrollTop;
  }, []);
  // biome-ignore lint/correctness/useExhaustiveDependencies: a question asked is what moves it
  useLayoutEffect(place, [asked]);
  useEffect(() => {
    const pane = log.current;
    if (!pane?.firstElementChild) return;
    const sizes = new ResizeObserver(() => {
      if (placed.current !== null) place();
    });
    // The pane also changes alone, when the suggestions come back under an answer.
    sizes.observe(pane);
    sizes.observe(pane.firstElementChild);
    return () => sizes.disconnect();
  }, [place]);
  return (
    <section
      ref={log}
      className="run-chat-log"
      aria-label="Questions and answers"
      // biome-ignore lint/a11y/noNoninteractiveTabindex: a keyboard scrolls what has the focus
      tabIndex={0}
      onScroll={({ currentTarget: pane }) => {
        const put = placed.current;
        if (put !== null && Math.abs(pane.scrollTop - put) > 1) placed.current = null;
      }}
    >
      <div>{children}</div>
    </section>
  );
}

function Exchange({ exchange, act }: { exchange: ExchangeView; act: (act: ChatAct) => void }) {
  const { id, about, question, reading, answer, by, cites, draft, used, problem } = exchange;
  const [initialProblem] = useState(problem);
  const writes = exchange.stops && answer !== "";
  const finished = answer !== "" && !exchange.stops && !problem;
  const isNewFailure = Boolean(
    problem && problem !== initialProblem && problem !== "You stopped it.",
  );
  return (
    <div className="run-exchange">
      <div className="run-asks">
        {about ? <small>{about}</small> : null}
        {question}
      </div>
      {answer ? (
        <p className={writes ? "run-prose run-writes" : "run-prose"}>
          <PlainText text={answer} />
        </p>
      ) : null}
      {reading ? (
        <p className="run-reading">
          <Sign of={markOf("ExchangeState", "answering")} />
          {reading}
        </p>
      ) : null}
      <FinishedAloud answer={finished ? answer : null} />
      {by === null ? null : (
        <p className="run-answered-by">
          <ArrowRightLeft aria-hidden />
          {by}
        </p>
      )}
      {cites.length > 0 ? <Cites cites={cites} /> : null}
      {problem ? (
        <p role={isNewFailure ? "alert" : undefined} className="run-line" data-tone="caution">
          {problem}
        </p>
      ) : null}
      <div className="run-chat-acts">
        {id !== null && draft && !used ? (
          <button
            type="button"
            className="run-button run-small"
            onClick={() => act({ kind: "use_draft", id })}
          >
            <CornerUpLeft aria-hidden />
            {draft}
          </button>
        ) : null}
        {used ? (
          <span className="run-used">
            <Check aria-hidden />
            {used}
          </span>
        ) : null}
        {exchange.copies ? <CopyValue value={answer} label="Copy" /> : null}
        {exchange.stops ? (
          <button
            type="button"
            className="run-button run-small"
            onClick={() => act({ kind: "stop" })}
          >
            Stop
          </button>
        ) : null}
        {id !== null && exchange.asksAgain ? (
          <button
            type="button"
            className="run-button run-small"
            onClick={() => act({ kind: "ask_again", id })}
          >
            Ask again
          </button>
        ) : null}
      </div>
    </div>
  );
}

/** Says an answer aloud once it is whole. One that was there when the chat opened stays quiet. */
function FinishedAloud({ answer }: { answer: string | null }) {
  const [before] = useState(answer);
  return (
    <p className="sr-only" aria-live="polite">
      {answer === before ? "" : answer}
    </p>
  );
}

/** Where an answer comes from. Each goes to its entry of the thread or opens its evidence. */
function Cites({ cites }: { cites: readonly RunReference[] }) {
  const { live, open, goTo, goToPart } = useRunScreen();
  return (
    <div className="run-cites">
      {cites.map(({ label, to }) => (
        <button
          key={label}
          type="button"
          onClick={() => {
            if (to.kind === "entry") {
              goTo(to.id);
              return;
            }
            if (to.kind === "choice") {
              const { choice: id, document } = to;
              const part = cardPartAt(live.model.thread, { place: "choices", of: document });
              if (part) goToPart(part.entry, part.block, { part: { kind: "choice", id } });
              return;
            }
            const cited = evidenceCited(to);
            if (cited) open(cited.evidence, cited.chosen);
          }}
        >
          {label}
        </button>
      ))}
    </div>
  );
}

function AskBox({ act }: { act: (act: ChatAct) => void }) {
  const { live } = useRunScreen();
  const box = useWindow(live).chatBox();
  const suggestions = useRef<HTMLDivElement>(null);
  const why = useId();
  const { about, text, off, suggestions: offered } = box;
  const [initialOff] = useState(off);
  const isNewOffFailure = Boolean(off && off !== initialOff && off !== "It is still answering.");
  const keys = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (event.nativeEvent.isComposing) return;
    if (event.key === "Enter" && !event.shiftKey) {
      event.preventDefault();
      if (!event.repeat) act({ kind: "ask" });
    } else if (event.key === "ArrowUp" && text === "") {
      const last = suggestions.current?.lastElementChild;
      if (last instanceof HTMLElement) {
        event.preventDefault();
        last.focus();
      }
    }
  };
  return (
    <>
      {offered.length === 0 ? null : (
        // biome-ignore lint/a11y/noStaticElementInteractions: the arrows walk its buttons
        <div
          ref={suggestions}
          className="run-suggestions"
          onKeyDown={(event) => walk(event, suggestions.current)}
        >
          {offered.map((question) => (
            <button key={question} type="button" onClick={() => act({ kind: "suggest", question })}>
              {question}
            </button>
          ))}
        </div>
      )}
      <div className="run-ask">
        {about ? (
          <span className="run-chip">
            {about}
            <button
              type="button"
              aria-label="Ask about the whole run"
              onMouseDown={keepFocus}
              onClick={() => act({ kind: "drop_about" })}
            >
              <X aria-hidden />
            </button>
          </span>
        ) : null}
        <GrowingText
          id={QUESTION_FIELD}
          className="run-ask-text"
          aria-label="Question about this run"
          aria-describedby={why}
          placeholder={box.placeholder}
          value={text}
          onChange={({ target }) => act({ kind: "write", text: target.value })}
          onKeyDown={keys}
        />
        <button
          type="button"
          className="run-ask-send"
          aria-label="Ask"
          aria-disabled={!box.canAsk}
          onMouseDown={keepFocus}
          onClick={() => act({ kind: "ask" })}
        >
          <ArrowUp aria-hidden />
        </button>
      </div>
      <p
        id={why}
        role={isNewOffFailure ? "alert" : undefined}
        className="run-cost"
        data-off={off !== null}
      >
        {off ?? (box.cost ? <Cost of={box.cost} /> : null)}
      </p>
    </>
  );
}

function Cost({ of: { answeredBy, amount, level, bar, reader } }: { of: ChatCost }) {
  return (
    <>
      <span aria-hidden="true" className="run-cost-says">
        <span>{answeredBy}</span>
        {bar ? <LimitBar parts={bar} limit={bar.limit} level={level} size="line" /> : null}
        <LevelMark level={level} />
        {amount === null ? null : <MeterAmount of={{ amount }} />}
      </span>
      <span className="sr-only">{reader}</span>
    </>
  );
}

/** The arrows go from one suggestion to the next, and from the last one to the text. */
function walk(event: KeyboardEvent, list: HTMLElement | null): void {
  const step = event.key === "ArrowDown" ? 1 : event.key === "ArrowUp" ? -1 : 0;
  const at = [...(list?.children ?? [])].indexOf(event.target as Element);
  if (step === 0 || at < 0) return;
  event.preventDefault();
  const next = list?.children[at + step];
  const to = next ?? (step > 0 ? document.getElementById(QUESTION_FIELD) : null);
  if (to instanceof HTMLElement) to.focus();
}
