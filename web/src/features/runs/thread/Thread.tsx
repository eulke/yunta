import { ArrowDown } from "lucide-react";
import { memo, type RefObject, useLayoutEffect, useRef, useState } from "react";
import { shortRunId } from "../../../lib/format";
import type { ThreadEntry, ThreadEntryBody } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { isReplaced } from "../plan/card";
import { PlanCard } from "../plan/PlanCard";
import { useRunScreen } from "../runScreen";
import type { RunWindow } from "../runWindow";
import { useWindow } from "../useLiveRun";
import { type SteadyScroll, useFresh } from "../useSteadyScroll";
import { ChangesCard } from "./ChangesCard";
import { Checks } from "./Checks";
import { DecisionEntry } from "./DecisionEntry";
import { Fact } from "./Fact";
import { OutcomeCard } from "./OutcomeCard";
import { MessageBubble, OutgoingBubble, RequestBubble } from "./PersonSays";
import { RunLink } from "./RunLink";
import { opensByItself, StepRow } from "./StepRow";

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

  // What stands open while a person reads stays open until they go back to the end, though it would
  // close by itself: they may be reading it.
  const standing = useRef<ReadonlySet<string>>(new Set());
  const stays = ({ id, body }: ThreadEntry) =>
    !isOpen(body) && scroll.isHeld && standing.current.has(id);
  const stand = (entries ?? []).filter((entry) => isOpen(entry.body) || stays(entry));
  useLayoutEffect(() => {
    standing.current = new Set(stand.map(({ id }) => id));
  });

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
              stays={stays(entry)}
              arrives={arriving.has(entry.id)}
              marked={marked?.entry === entry.id ? marked : null}
            />
          ))}
          {model.outgoing().map((message) => (
            <OutgoingBubble key={message.ticket} message={message} />
          ))}
        </div>
        {model.untold ? (
          <p className="run-col run-line run-untold" data-tone={model.untold.tone}>
            <PlainText text={model.untold.text} />
          </p>
        ) : null}
      </section>
      <FreshRows scroll={scroll} />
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

export function entryId(entry: string): string {
  return `entry-${entry}`;
}

const NOTHING_OPENED: ReadonlyMap<string, boolean> = new Map();

/** Whether the person opened something of `entry`, so that an entry they did not touch keeps. */
function rowsOf({ id }: ThreadEntry, rows: ReadonlyMap<string, boolean>) {
  for (const row of rows.keys()) if (row === id || row.startsWith(`${id}/`)) return rows;
  return NOTHING_OPENED;
}

/** Whether `body` shows by itself what a line stands for once it is over. */
function isOpen(body: ThreadEntryBody): boolean {
  return body.kind === "step"
    ? opensByItself(body)
    : body.kind === "plan" && !isReplaced(body.card);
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
  /** Whether it is over and stands open for who reads. */
  stays: boolean;
  arrives: boolean;
  marked: object | null;
}) {
  const element = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const { current } = element;
    if (!marked || !current) return;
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
      ref={element}
      id={entryId(entry.id)}
      data-row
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
      return <Checks entry={entry} checks={body} />;
    case "decision":
      return <DecisionEntry decision={body} />;
    case "changes":
      return <ChangesCard changes={body} />;
    case "fact":
      return <Fact text={body.text} tone={body.tone} />;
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
function FreshRows({ scroll }: { scroll: SteadyScroll }) {
  const fresh = useFresh(scroll);
  if (fresh === 0) return null;
  return (
    <button type="button" className="run-fresh" onClick={() => scroll.toTheEnd()}>
      <ArrowDown aria-hidden />
      {fresh} new
    </button>
  );
}
