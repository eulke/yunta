import { ArrowDown } from "lucide-react";
import { memo, type RefObject, useLayoutEffect, useRef, useState } from "react";
import { shortRunId } from "../../../lib/format";
import type { ThreadEntry } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { PlanCard } from "../plan/PlanCard";
import { entryId, isInside } from "../rowIds";
import { useRunScreen } from "../runScreen";
import { insideOf, type RunWindow } from "../runWindow";
import { useWindow } from "../useLiveRun";
import { type SteadyScroll, useFresh } from "../useSteadyScroll";
import { ChangesCard } from "./ChangesCard";
import { Checks } from "./Checks";
import { DecisionEntry } from "./DecisionEntry";
import { Fact } from "./Fact";
import { OutcomeCard } from "./OutcomeCard";
import { MessageBubble, OutgoingBubble, RequestBubble } from "./PersonSays";
import { RunLink } from "./RunLink";
import { StepRow } from "./StepRow";

/** The run told from top to bottom, and the way back to its last line. */
export function Thread({
  pane,
  scroll,
  rows,
  marked,
  decision,
}: {
  pane: RefObject<HTMLDivElement | null>;
  scroll: SteadyScroll;
  /** The rows the person opened or closed. */
  rows: ReadonlyMap<string, boolean>;
  /** The entry a citation or a stop of the rail led to. */
  marked: { readonly entry: string } | null;
  /** The decision the address names. */
  decision: string | null;
}) {
  const { live } = useRunScreen();
  const model = useWindow(live);
  const entries = model.thread?.entries;
  const list = useRef<HTMLDivElement>(null);
  // Before it goes anywhere: a run the window already holds is all here from the first paint.
  useLayoutEffect(() => (pane.current ? scroll.attach(pane.current) : undefined), [pane, scroll]);

  // It starts where the person is needed, once for each decision they come to by its address: from
  // then on it stays where they put it.
  const started = useRef<string | null>(undefined);
  const waits = entries === undefined || model.run === null;
  useLayoutEffect(() => {
    const isAnother = decision !== null && decision !== started.current;
    if (waits || (started.current !== undefined && !isAnother)) return;
    started.current = decision;
    const at = startOf(live.model, decision);
    const entry = at === null ? null : entryIn(list.current, at);
    if (entry) scroll.show(entry);
    else scroll.toTheEnd();
  }, [waits, live, scroll, decision]);

  // An entry that came after the thread was on screen fades in. The ones it opened with do not.
  const [known] = useState(() => new Set<string>());
  const first = known.size === 0;
  const arrives = (id: string) => !first && !known.has(id);
  const arriving = new Set((entries ?? []).filter(({ id }) => arrives(id)).map(({ id }) => id));
  useLayoutEffect(() => {
    for (const { id } of entries ?? []) known.add(id);
  }, [entries, known]);

  // What a person reads neither closes by itself nor goes inside the row of a later visit: all of
  // it while they are over the end, and wherever they are the row that has the keyboard and the ones
  // they opened something of. The rest does once more comes and they are at the end.
  useLayoutEffect(() => {
    live.keeps = (entry) =>
      scroll.isHeld ||
      hasTheKeyboard(entry) ||
      [...rows].some(([id, open]) => open && isOf(entry, id));
  }, [live, scroll, rows]);

  return (
    <div className="run-thread-pane">
      {/* biome-ignore lint/a11y/noNoninteractiveTabindex: a keyboard scrolls what has the focus */}
      <section ref={pane} className="run-scroll" aria-label="Thread" tabIndex={0}>
        <div ref={list} className="run-col run-thread">
          {(entries ?? []).map((entry) => (
            <Entry
              key={entry.id}
              entry={entry}
              rows={rowsOf(entry, rows)}
              stays={live.heldOpen.has(entry.id)}
              arrives={arriving.has(entry.id)}
              marked={marked && isOf(entry, marked.entry) ? marked : null}
            />
          ))}
          {model.outgoing().map((message) => (
            <OutgoingBubble key={message.ticket} message={message} />
          ))}
        </div>
        {model.untold ? (
          <div role="alert" className="run-col run-untold flex flex-wrap items-center gap-3">
            <p className="run-line" data-tone={model.untold.tone}>
              <PlainText text={model.untold.text} />
            </p>
            <button type="button" className="run-button run-small" onClick={() => live.readAgain()}>
              Retry
            </button>
          </div>
        ) : null}
      </section>
      <FreshRows pane={pane} scroll={scroll} />
    </div>
  );
}

/** A decision already answered starts at its own row, and the one in the box at what it is about. */
function startOf(model: RunWindow, decision: string | null): string | null {
  if (decision === null || decision === model.decisionInTheBox()) return model.startsAt();
  const answered = model.thread?.entries.find(
    ({ body }) => body.kind === "decision" && body.decision === decision,
  );
  return answered?.id ?? model.startsAt();
}

function entryIn(list: Element | null, id: string): Element | null {
  return [...(list?.children ?? [])].find((entry) => entry.id === entryId(id)) ?? null;
}

const NOTHING_OPENED: ReadonlyMap<string, boolean> = new Map();

/** Whether the person opened something of `entry`, so that an entry they did not touch keeps. */
function rowsOf(entry: ThreadEntry, rows: ReadonlyMap<string, boolean>) {
  for (const row of rows.keys()) if (isOf(entry, row)) return rows;
  return NOTHING_OPENED;
}

/** Whether `row` is `entry`, one that it holds, or something that opens inside one of them. */
function isOf(entry: ThreadEntry, row: string): boolean {
  return [entry, ...insideOf(entry)].some(({ id }) => row === id || isInside(row, id));
}

function hasTheKeyboard({ id }: ThreadEntry): boolean {
  return document.getElementById(entryId(id))?.contains(document.activeElement) ?? false;
}

/** One entry. It paints again only when what it says changes, or what the person opened in it. */
const Entry = memo(function Entry({
  entry,
  rows,
  stays,
  arrives,
  marked,
}: {
  entry: ThreadEntry;
  rows: ReadonlyMap<string, boolean>;
  /** Whether it is over and stays open for who reads. */
  stays: boolean;
  arrives: boolean;
  /** The row of this entry to mark, which can be one that it holds. */
  marked: { readonly entry: string } | null;
}) {
  useLayoutEffect(() => {
    const current = marked && document.getElementById(entryId(marked.entry));
    if (!current) return;
    const done = () => current.classList.remove("run-marked");
    current.classList.add("run-marked");
    current.addEventListener("animationend", done, { once: true });
    return () => {
      current.removeEventListener("animationend", done);
      done();
    };
  }, [marked]);
  // The class stays with the entry it came with, or the entry would fade in twice.
  const [came] = useState(arrives);
  return (
    <div
      id={entryId(entry.id)}
      data-row={entry.id}
      tabIndex={-1}
      className={came ? "run-entry run-arrives" : "run-entry"}
    >
      <Body entry={entry} rows={rows} stays={stays} />
    </div>
  );
});

function Body({
  entry,
  rows,
  stays,
}: {
  entry: ThreadEntry;
  rows: ReadonlyMap<string, boolean>;
  stays: boolean;
}) {
  const { body } = entry;
  const open = rows.get(entry.id);
  switch (body.kind) {
    case "request":
      return <RequestBubble entry={entry} request={body} open={open ?? false} />;
    case "step":
      return <StepRow entry={entry} step={body} open={open ?? (stays || undefined)} />;
    case "message":
      return <MessageBubble message={body} />;
    case "plan":
      return <PlanCard entry={entry} plan={body} isOpen={open ?? stays} />;
    case "checks":
      return <Checks entry={entry} checks={body} open={open ?? (stays || undefined)} />;
    case "decision":
      return <DecisionEntry decision={body} />;
    case "changes":
      return <ChangesCard changes={body} />;
    case "fact":
      return <Fact mark={body.mark}>{body.text}</Fact>;
    case "outcome":
      return <OutcomeCard outcome={body} />;
    case "followed_by":
      return (
        <p className="run-after">
          <RunLink run={body.run}>Followed by {shortRunId(body.run)}</RunLink>
        </p>
      );
  }
}

/** `3 new`, while what came is under what the person reads. */
function FreshRows({
  pane,
  scroll,
}: {
  pane: RefObject<HTMLDivElement | null>;
  scroll: SteadyScroll;
}) {
  const fresh = useFresh(scroll);
  if (fresh === 0) return null;
  const goThere = () => {
    scroll.toTheEnd();
    // This goes away, and the thread is what the keyboard was on its way to.
    pane.current?.focus({ preventScroll: true });
  };
  return (
    <button type="button" className="run-fresh" onClick={goThere}>
      <ArrowDown aria-hidden />
      {fresh} new
    </button>
  );
}
