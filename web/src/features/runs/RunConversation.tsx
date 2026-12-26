import { ArrowDown, ArrowUp, Bot, ChevronDown, OctagonX } from "lucide-react";
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { ErrorBanner } from "../../components/StateNotice";
import { Button } from "../../components/ui";
import { Words } from "../../components/Words";
import { GrowingText, WritingBox } from "../../components/WritingBox";
import type { RunView, SessionView, VoiceMessage } from "../../protocol/generated";
import { useRunMutations, useVoiceMessages } from "../../protocol/queries";
import { ModelFigure } from "../models/ModelFigure";
import {
  type Author,
  type Conversation,
  conversations,
  headOf,
  lastOf,
  nameOf,
  roleOf,
  type Thread,
  threadOf,
} from "../models/relay";
import { type Line, ModelRelay } from "./ModelRelay";
import { MESSAGE_FIELD } from "./runPage";
import { nextAgent, onlyModel, onlyRunner } from "./runView";
import { type Block, callKey, conversationBlocks, placed, ToolGroup } from "./ToolActivity";
import { useTalkPlace } from "./talkPlace";
import "./RunConversation.css";

/** The conversation of what is written before the run has a session to send it to. */
const FIRST_TALK = "";

/** How much of its end tells an ID from another in a label. */
const ID_END = 6;

type Outgoing = {
  /** The conversation it is of, whichever of its sessions took it. */
  talk: string;
  text: string;
  id: number;
  /** The last line there was as it was sent. */
  after: string | undefined;
  state: "Sending" | "Accepted by Yunta" | "Not sent";
  error?: unknown;
};
function LegacyTool({ message }: { message: VoiceMessage }) {
  const parts = /^(.+?) \((started|error|finished)\)(?:: ([\s\S]*))?$/.exec(message.text);
  const phase =
    message.kind === "tool_error"
      ? "error"
      : message.kind === "tool_finished"
        ? "finished"
        : message.kind === "tool_started"
          ? "started"
          : parts?.[2];
  return (
    <details className="text-label">
      <summary
        className={`py-2 cursor-pointer font-medium ${phase === "error" ? "text-tone-danger-fg" : "text-ink-body"}`}
      >
        {phase
          ? `${parts?.[1] ?? "Tool"} · ${phase === "error" ? "Failed" : phase}`
          : "Tool activity · status unknown"}
        {phase === "error" && parts?.[3] ? ` · ${parts[3].slice(0, 150)}` : ""}
      </summary>
      <pre className="whitespace-pre-wrap break-words rounded-md bg-surface-subtle p-3 text-code">
        {message.text}
      </pre>
    </details>
  );
}

/** The session at work in `conversation`, which takes what a person writes. */
function liveOf(conversation: Conversation<SessionView> | undefined): SessionView | undefined {
  return conversation?.findLast(({ session }) => session.active && !session.parked)?.session;
}

/** Which models each session of `conversation` ran, its own included. */
function modelsOf(conversation: Conversation<SessionView> | undefined): ReadonlySet<string> {
  const ran = (conversation ?? []).flatMap(({ session }) => {
    const { id, model_name, stand_in, earlier_stand_ins = [] } = session;
    const others = [...earlier_stand_ins, ...(stand_in ? [stand_in] : [])];
    return [model_name, ...others.map((other) => other.model_name)].map((name) => `${id} ${name}`);
  });
  return new Set(ran);
}

/** How near its end, in pixels, a log still counts as read to the end: a wheel stops short of it. */
const NEAR_THE_END = 16;

function isAtEnd({ scrollHeight, scrollTop, clientHeight }: HTMLElement): boolean {
  return scrollHeight - scrollTop - clientHeight < NEAR_THE_END;
}

/** How the dashed line goes beside the block at `at`. */
function lineAt(blocks: readonly Block[], at: number, goesOn: boolean): Line | undefined {
  if (!blocks[at]?.along) return undefined;
  const next = blocks[at + 1];
  if (next) return next.along ? "on" : "ends";
  return goesOn ? "fades" : "ends";
}

/** What a model wrote, under who it wrote it as. */
function Answer({
  role,
  node,
  author,
  text,
}: {
  role: string | undefined;
  node: string | undefined;
  author: Author | null;
  text: string;
}) {
  return (
    <>
      <div className="talk-author">
        <span className="talk-mark">
          <Bot aria-hidden />
        </span>
        <p>
          <strong>{role ?? "Agent"}</strong> {[node, author?.name].filter(Boolean).join(" · ")}
        </p>
      </div>
      <p className="talk-said">
        <Words of={text} />
      </p>
    </>
  );
}

export function RunConversation({
  run,
  canRun,
  connected,
  shown,
  showEvents,
}: {
  run: RunView;
  canRun: boolean;
  connected: boolean;
  shown: boolean;
  showEvents: () => void;
}) {
  const messages = useVoiceMessages(run.id);
  const active = run.sessions.filter((s) => s.active && !s.parked);
  const { left, keep } = useTalkPlace();
  const [target, setTarget] = useState(left?.talk);
  const [drafts, setDrafts] = useState<Readonly<Record<string, string>>>(left?.drafts ?? {});
  const [opened, setOpened] = useState<ReadonlySet<string>>(() => new Set(left?.opened));
  const [outgoing, setOutgoing] = useState<Outgoing[]>([]);
  const [interrupt, setInterrupt] = useState<string>();
  const [requested, setRequested] = useState<string>();
  const { steerSession, interruptSession } = useRunMutations();
  const scroller = useRef<HTMLDivElement>(null);
  const messageId = useRef(0);
  const tail = useRef(true);
  /** Where the person left, until the page has it on screen again. */
  const returnsTo = useRef(left);
  const [unread, setUnread] = useState(0);
  const previousBottom = useRef<number | undefined>(undefined);
  const previousPlace = useRef<string | undefined>(undefined);
  // A conversation goes by the ID of its first session, which no takeover changes.
  const talkOf = useMemo(
    () =>
      new Map(
        conversations(run.sessions).flatMap((talk) =>
          talk.map(({ session }) => [session.id, talk]),
        ),
      ),
    [run.sessions],
  );
  const keyOf = (id: string) => talkOf.get(id)?.[0].session.id ?? id;
  // The view that has a session can come after its first frames. Until then nobody knows which
  // conversation they are of, and they are one of their own only where there is no other.
  const heard = [...new Set(messages.map((m) => m.session_id))].filter(
    (id) => talkOf.has(id) || talkOf.size === 0,
  );
  const talks = [
    ...new Set([
      ...active.map((s) => keyOf(s.id)),
      ...(target ? [target] : []),
      ...heard.map(keyOf),
      ...Object.keys(drafts).filter((id) => id !== FIRST_TALK),
      ...outgoing.map((m) => m.talk),
    ]),
  ];
  const nameOfTalk = (id: string) => {
    const talk = talkOf.get(id);
    return talk ? nameOf(talk) : id;
  };
  const names = talks.map(nameOfTalk);
  const selected = target ?? talks[0] ?? FIRST_TALK;
  const awaited = selected === FIRST_TALK ? nextAgent(run) : undefined;
  const conversation = talkOf.get(selected);
  const live = liveOf(conversation);
  const session = live ?? (conversation && lastOf(conversation));
  const role = conversation ? roleOf(conversation) : awaited && onlyRunner(awaited);
  const model = conversation ? headOf(conversation) : awaited && onlyModel(run, awaited);
  const { lines: said, goesOn }: Thread<VoiceMessage> = conversation
    ? threadOf(conversation, messages)
    : {
        lines: messages
          .filter((m) => m.session_id === selected)
          .sort((a, b) => a.seq - b.seq)
          .map((frame) => ({ kind: "said", frame, author: null, along: false })),
        goesOn: false,
      };
  const lines = placed(said);
  const frames = lines.filter((line) => line.kind === "said");
  const latest = frames.at(-1);
  // What the person finds as they come is no news to them.
  // biome-ignore lint/correctness/useExhaustiveDependencies: a session that changes is the news
  const found = useMemo(() => modelsOf(conversation), [selected, shown]);
  const canSend =
    !!live &&
    canRun &&
    run.status !== "stopped" &&
    run.status !== "closed" &&
    run.status !== "finished";
  const text = drafts[selected] ?? drafts[FIRST_TALK] ?? "";
  const writes = canSend || text !== "" || (awaited !== undefined && canRun);
  const sent = outgoing.filter((m) => m.talk === selected);
  const pending = sent.some((m) => m.state === "Sending");
  const last = sent.at(-1);
  const blocks = conversationBlocks(lines, new Set(sent.map((m) => m.after)));
  // The line of a change that has no answer yet makes the log longer too.
  const length = `${lines.length}:${latest?.place}:${latest?.frame.text.length}:${goesOn}`;
  const bottom = () => {
    const box = scroller.current;
    if (box) {
      box.scrollTop = box.scrollHeight;
      previousBottom.current = box.scrollTop;
    }
    tail.current = true;
    setUnread(0);
  };
  // Keep a conversation pinned even if it disappears between updates. Never move a draft to a
  // sibling: only what was written before the first session goes to it, as it comes.
  useEffect(() => {
    if (!shown || !selected || target) return;
    setTarget(selected);
    setDrafts(({ [FIRST_TALK]: early, ...prev }) =>
      early === undefined ? prev : { [selected]: early, ...prev },
    );
  }, [shown, selected, target]);
  // biome-ignore lint/correctness/useExhaustiveDependencies: a streaming turn grows without changing the number of rows
  useLayoutEffect(() => {
    if (!shown) return;
    const box = scroller.current;
    if (!box) return;
    const back = returnsTo.current;
    const link = box.querySelector<HTMLElement>(`[data-relay=${JSON.stringify(back?.relay)}] a`);
    if (back && link) {
      returnsTo.current = undefined;
      box.scrollTop +=
        link.getBoundingClientRect().top - box.getBoundingClientRect().top - back.top;
      link.focus({ preventScroll: true });
      link.scrollIntoView?.({ block: "nearest" });
      tail.current = isAtEnd(box);
      previousBottom.current = undefined;
      previousPlace.current = latest?.place;
      return;
    }
    // A frame may arrive between a wheel gesture and its scroll event.
    if (
      previousBottom.current !== undefined &&
      box.scrollTop + NEAR_THE_END < previousBottom.current
    )
      tail.current = false;
    if (tail.current) {
      box.scrollTop = box.scrollHeight;
      previousBottom.current = box.scrollTop;
    } else if (latest && previousPlace.current !== latest.place) {
      const seen = frames.findIndex(({ place }) => place === previousPlace.current);
      setUnread((n) => n + frames.length - 1 - seen);
    }
    previousPlace.current = latest?.place;
  }, [length, last, selected, shown]);
  function changeTalk(id: string) {
    setTarget(id);
    previousBottom.current = undefined;
    previousPlace.current = undefined;
    tail.current = true;
    setUnread(0);
    setRequested(undefined);
  }
  const toggle = (place: string) =>
    setOpened((prev) => {
      const next = new Set(prev);
      if (!next.delete(place)) next.add(place);
      return next;
    });
  const leave = (relay: string, top: number) => {
    const { top: edge = 0 } = scroller.current?.getBoundingClientRect() ?? {};
    keep({ talk: selected, drafts, opened: [...opened], relay, top: top - edge });
  };
  async function send(content: string, failed?: Outgoing) {
    if (!canSend || !content.trim() || !connected || pending) return;
    const message: Outgoing = {
      id: ++messageId.current,
      talk: selected,
      text: content.trim(),
      state: "Sending",
      after: lines.at(-1)?.place,
    };
    setTarget(selected);
    setOutgoing((prev) => [...prev.filter((item) => item !== failed), message]);
    if (!failed) setDrafts((prev) => ({ ...prev, [selected]: "" }));
    const settle = (result: Outgoing) =>
      setOutgoing((prev) => prev.map((item) => (item === message ? result : item)));
    try {
      const ack = await steerSession.mutateAsync({
        run_id: run.id,
        session_id: live.id,
        message: message.text,
      });
      if (!ack.ok) throw new Error(ack.detail ?? "The session did not accept the message.");
      settle({ ...message, state: "Accepted by Yunta" });
    } catch (error) {
      settle({ ...message, state: "Not sent", error });
    }
  }
  const inPlace = new Set(blocks.flatMap((block) => (block.kind === "sent" ? [block.place] : [])));
  /** What the person sent once the line `after` was there, or once a line that is gone was. */
  const own = (after?: string) =>
    sent
      .filter((m) =>
        after === undefined ? m.after === undefined || !inPlace.has(m.after) : m.after === after,
      )
      .map((m) => (
        <div className="talk-own" key={m.id}>
          <p className="whitespace-pre-wrap rounded-xl rounded-br-sm bg-tone-accent-bg text-ink-primary px-4 py-2.5">
            {m.text}
          </p>
          <p className="mt-1 text-right text-caption text-ink-muted">You · {m.state}</p>
          {m.state === "Not sent" && (
            <>
              <ErrorBanner error={m.error} />
              {canSend ? (
                <Button disabled={pending || !connected} onClick={() => void send(m.text, m)}>
                  Retry message
                </Button>
              ) : null}
            </>
          )}
        </div>
      ));
  const empty =
    run.status === "finished" || run.status === "closed"
      ? "This run has ended."
      : run.status === "stopped"
        ? "This run is stopped."
        : "No agent is live on this run.";
  if (!selected && !awaited)
    return (
      <div className="py-6">
        <p className="font-semibold">{empty}</p>
        <p className="text-label text-ink-muted">
          Live shows recent agent activity. Open events for recorded steps and decisions.
        </p>
        <Button className="mt-3" onClick={showEvents}>
          View events
        </Button>
      </div>
    );
  return (
    <section
      aria-label="Conversation"
      className="mx-auto flex w-full max-w-3xl flex-1 flex-col gap-3"
    >
      {/* The same rows before and after the first session, so it moves nothing as it comes. */}
      <div className="talk-head">
        {selected ? (
          <span className="talk-choice">
            <select
              aria-label="Conversation and recipient"
              value={selected}
              onChange={(e) => changeTalk(e.target.value)}
            >
              {talks.map((id) => {
                const name = nameOfTalk(id);
                const isTwice = names.indexOf(name) !== names.lastIndexOf(name);
                return (
                  <option key={id} value={id}>
                    {name}
                    {isTwice ? ` · ${id.slice(-ID_END)}` : ""}
                    {liveOf(talkOf.get(id)) ? "" : " · history"}
                    {drafts[id] ? " · draft" : ""}
                  </option>
                );
              })}
            </select>
            <ChevronDown aria-hidden />
          </span>
        ) : (
          <p className="talk-awaited">
            <Bot aria-hidden />
            {role ? `${role} · ` : null}
            {awaited?.label}
          </p>
        )}
        {model ? <ModelFigure of={model} /> : null}
        <span className="talk-live">{active.length} live · Recent activity only</span>
      </div>
      <div className="relative flex flex-col" data-writes={writes}>
        <div
          ref={scroller}
          role="log"
          aria-label="Recent activity"
          onScroll={(e) => {
            const box = e.currentTarget;
            tail.current = isAtEnd(box);
            if (tail.current) {
              previousBottom.current = box.scrollTop;
              setUnread(0);
            }
          }}
          className="conversation-log"
        >
          {!frames.length && !sent.length && (
            <p className="talk-item text-ink-muted">
              {session?.active || awaited
                ? "Waiting for the first update from this agent."
                : "No recent messages in this conversation."}
            </p>
          )}
          {own()}
          {blocks.map((block, at) => {
            const line = lineAt(blocks, at, goesOn);
            const { place } = block;
            if (block.kind === "relay") {
              const { relay } = block;
              const comesIn = relay.figure.parts.at(-1)?.name;
              return (
                <ModelRelay
                  key={place}
                  place={place}
                  relay={relay}
                  line={line ?? "ends"}
                  isNews={shown && !found.has(`${relay.session} ${comesIn}`)}
                  open={opened.has(place)}
                  onToggle={() => toggle(place)}
                  run={run}
                  role={conversation?.[0].session.runner ?? ""}
                  onLeave={(top) => leave(place, top)}
                />
              );
            }
            if (block.kind === "sent") {
              return (
                <div className="talk-item" key={`sent ${place}`} data-line={line}>
                  {own(place)}
                </div>
              );
            }
            if (block.kind === "tools") {
              const [first] = block.calls;
              if (!first) return null;
              const its = talkOf
                .get(first.session_id)
                ?.find((t) => t.session.id === first.session_id);
              return (
                <div className="talk-item" key={callKey(first)} data-line={line}>
                  <ToolGroup
                    calls={block.calls}
                    active={
                      !!its?.session.active &&
                      !its.session.parked &&
                      !["stopped", "finished", "closed"].includes(run.status)
                    }
                  />
                </div>
              );
            }
            const { frame, author } = block;
            return (
              <div
                className="talk-item"
                key={place}
                data-line={line}
                data-answer={frame.kind === "voice"}
              >
                {frame.kind.startsWith("tool") ? (
                  <LegacyTool message={frame} />
                ) : frame.kind === "voice" ? (
                  <Answer
                    role={role}
                    node={run.sessions.find((s) => s.id === frame.session_id)?.node}
                    author={author}
                    text={frame.text}
                  />
                ) : (
                  <p className="text-label text-ink-muted">
                    {frame.kind} · {frame.text}
                  </p>
                )}
              </div>
            );
          })}
        </div>
        {unread > 0 && (
          <Button className="absolute bottom-1 right-2" onClick={bottom}>
            <ArrowDown className="size-4" />
            {unread} new {unread === 1 ? "message" : "messages"}
          </Button>
        )}
      </div>
      {writes ? (
        <WritingBox label="Message">
          <form
            className="message-form"
            onSubmit={(e) => {
              e.preventDefault();
              void send(text);
            }}
          >
            <GrowingText
              id={MESSAGE_FIELD}
              aria-label="Message to agent"
              placeholder={`Message ${role ?? "agent"}…`}
              value={text}
              onKeyDown={(e) => {
                if ((e.metaKey || e.ctrlKey) && e.key === "Enter" && !e.nativeEvent.isComposing)
                  e.currentTarget.form?.requestSubmit();
              }}
              onChange={(e) => {
                const value = e.target.value;
                if (selected) setTarget(selected);
                setDrafts((prev) => ({ ...prev, [selected]: value }));
              }}
            />
            <div className="message-foot">
              <span>
                To {session?.node ?? awaited?.label ?? selected}
                {role ? ` · ${role}` : null}
              </span>
              <Button
                variant="primary"
                type="submit"
                disabled={!canSend || pending || !connected || !text.trim()}
              >
                {pending ? "Sending…" : "Send"}
                <ArrowUp className="size-4" />
              </Button>
            </div>
          </form>
        </WritingBox>
      ) : null}
      {(!canSend && !(awaited && canRun)) || !connected ? (
        <p role="status" className="text-label text-ink-muted">
          {!connected
            ? "Disconnected. Wait for reconnection before sending."
            : !canRun
              ? "You can read this conversation."
              : "This conversation is no longer live."}{" "}
          {text && "Your draft stays here while this run is open. Copy it before leaving."}
        </p>
      ) : null}
      <div className="flex flex-wrap gap-3 items-center justify-between text-caption text-ink-muted">
        <button type="button" className="min-h-10 hover:underline" onClick={showEvents}>
          View recorded events
        </button>
        {live && requested === live.id ? <span role="status">Interruption requested</span> : null}
        {canSend && (
          <Button
            variant="ghost"
            disabled={!connected || interruptSession.isPending}
            onClick={() => {
              interruptSession.reset();
              setInterrupt(live.id);
            }}
          >
            <OctagonX className="size-4" />
            Interrupt turn…
          </Button>
        )}
      </div>
      <ConfirmModal
        open={!!interrupt}
        onOpenChange={(v) => {
          if (!v) setInterrupt(undefined);
        }}
        title="Interrupt this turn?"
        description="Ask the agent to end its current turn. The run stays open and your draft stays here."
        confirmLabel="Interrupt turn"
        confirmTone="danger"
        disabled={!canSend || interrupt !== live.id || !connected}
        busy={interruptSession.isPending}
        onConfirm={() => {
          if (interrupt)
            interruptSession.mutate(
              { run_id: run.id, session_id: interrupt },
              {
                onSuccess: () => {
                  setRequested(interrupt);
                  setInterrupt(undefined);
                },
              },
            );
        }}
      >
        <p>
          {role} · {session?.node} · {interrupt}
        </p>
        {interruptSession.isError ? <ErrorBanner error={interruptSession.error} /> : null}
      </ConfirmModal>
    </section>
  );
}
