import { ArrowDown, ArrowUp, Bot, OctagonX } from "lucide-react";
import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { ErrorBanner } from "../../components/StateNotice";
import { Button } from "../../components/ui";
import { GrowingText, WritingBox } from "../../components/WritingBox";
import type { RunView, VoiceMessage } from "../../protocol/generated";
import { useRunMutations, useVoiceMessages } from "../../protocol/queries";
import { ModelInUse } from "../models/ModelInUse";
import { conversationOf, headOf, roleOf, type ThreadLine, threadOf } from "../models/relay";
import { MESSAGE_FIELD } from "./runPage";
import { nextAgent, onlyModel, onlyRunner } from "./runView";
import { callKey, conversationBlocks, ToolGroup } from "./ToolActivity";
import "./RunConversation.css";

/** The draft written before the run has a session to send it to. */
const FIRST_SESSION = "";

type Outgoing = {
  session: string;
  text: string;
  id: number;
  after?: number | undefined;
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
    <details className="text-label sm:ml-9">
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
  const [target, setTarget] = useState<string>();
  const [drafts, setDrafts] = useState<Record<string, string>>({});
  const [outgoing, setOutgoing] = useState<Outgoing[]>([]);
  const [interrupt, setInterrupt] = useState<string>();
  const [requested, setRequested] = useState<string>();
  const { steerSession, interruptSession } = useRunMutations();
  const scroller = useRef<HTMLDivElement>(null);
  const messageId = useRef(0);
  const tail = useRef(true);
  const [unread, setUnread] = useState(0);
  const previousBottom = useRef<number | undefined>(undefined);
  const previousSeq = useRef<number | undefined>(undefined);
  const sessionIds = [
    ...new Set([
      ...active.map((s) => s.id),
      ...(target ? [target] : []),
      ...messages.map((m) => m.session_id),
      ...Object.keys(drafts).filter((id) => id !== FIRST_SESSION),
      ...outgoing.map((m) => m.session),
    ]),
  ];
  const selected = target ?? sessionIds[0] ?? FIRST_SESSION;
  const awaited = selected === FIRST_SESSION ? nextAgent(run) : undefined;
  const session = run.sessions.find((s) => s.id === selected);
  const conversation = conversationOf(run.sessions, selected);
  const role = conversation ? roleOf(conversation) : awaited && onlyRunner(awaited);
  const model = conversation ? headOf(conversation) : awaited && onlyModel(run, awaited);
  const frames = messages.filter((m) => m.session_id === selected).sort((a, b) => a.seq - b.seq);
  // The view that has a session can come after the first frames of it.
  const lines: readonly ThreadLine<VoiceMessage>[] = conversation
    ? threadOf(conversation, frames).lines.filter(
        (line) => line.kind === "said" || line.session === selected,
      )
    : frames.map((frame) => ({ kind: "said", frame, author: null, along: false }));
  const latest = frames.at(-1);
  const canSend =
    !!session &&
    active.includes(session) &&
    canRun &&
    run.status !== "stopped" &&
    run.status !== "closed" &&
    run.status !== "finished";
  const text = drafts[selected] ?? drafts[FIRST_SESSION] ?? "";
  const writes = canSend || text !== "" || (awaited !== undefined && canRun);
  const pending = outgoing.some((m) => m.session === selected && m.state === "Sending");
  const thread = outgoing.filter((m) => m.session === selected);
  const last = thread.at(-1);
  const blocks = conversationBlocks(lines, new Set(thread.map((m) => m.after)));
  const latestKey = latest && `${latest.seq}:${latest.text.length}`;
  const bottom = () => {
    const box = scroller.current;
    if (box) {
      box.scrollTop = box.scrollHeight;
      previousBottom.current = box.scrollTop;
    }
    tail.current = true;
    setUnread(0);
  };
  // Keep a session pinned even if it disappears between updates. Never move a draft to a sibling:
  // only what was written before the first session goes to it, as it comes.
  useEffect(() => {
    if (!shown || !selected || target) return;
    setTarget(selected);
    setDrafts(({ [FIRST_SESSION]: early, ...prev }) =>
      early === undefined ? prev : { [selected]: early, ...prev },
    );
  }, [shown, selected, target]);
  // biome-ignore lint/correctness/useExhaustiveDependencies: a streaming turn grows without changing the number of rows
  useLayoutEffect(() => {
    if (!shown) return;
    const box = scroller.current;
    if (!box) return;
    // A frame may arrive between a wheel gesture and its scroll event.
    if (previousBottom.current !== undefined && box.scrollTop + 16 < previousBottom.current)
      tail.current = false;
    if (tail.current) {
      box.scrollTop = box.scrollHeight;
      previousBottom.current = box.scrollTop;
    } else if (latest && previousSeq.current !== latest.seq) {
      const seen = previousSeq.current;
      const count = frames.filter((m) => seen === undefined || m.seq > seen).length;
      setUnread((n) => n + count);
    }
    previousSeq.current = latest?.seq;
  }, [latestKey, last, selected, shown]);
  function changeSession(id: string) {
    setTarget(id);
    previousBottom.current = undefined;
    previousSeq.current = undefined;
    tail.current = true;
    setUnread(0);
    setRequested(undefined);
  }
  async function send(content: string, failed?: Outgoing) {
    if (!canSend || !content.trim() || !connected || pending || !session) return;
    const message: Outgoing = {
      id: ++messageId.current,
      session: session.id,
      text: content.trim(),
      state: "Sending",
      after: latest?.seq,
    };
    setTarget(session.id);
    setOutgoing((prev) => [...prev.filter((item) => item !== failed), message]);
    if (!failed) setDrafts((prev) => ({ ...prev, [session.id]: "" }));
    const settle = (result: Outgoing) =>
      setOutgoing((prev) => prev.map((item) => (item === message ? result : item)));
    try {
      const ack = await steerSession.mutateAsync({
        run_id: run.id,
        session_id: session.id,
        message: message.text,
      });
      if (!ack.ok) throw new Error(ack.detail ?? "The session did not accept the message.");
      settle({ ...message, state: "Accepted by Yunta" });
    } catch (error) {
      settle({ ...message, state: "Not sent", error });
    }
  }
  const own = (after?: number) =>
    thread
      .filter(
        (m) => m.after === after || (after === undefined && !frames.some((f) => f.seq === m.after)),
      )
      .map((m) => (
        <div className="ml-auto max-w-[90%] w-fit" key={m.id}>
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
      <div className="flex flex-col items-start gap-2 sm:flex-row sm:flex-wrap sm:items-center sm:justify-between">
        {selected ? (
          <select
            aria-label="Conversation and recipient"
            className="min-h-11 min-w-0 max-w-full rounded-md border border-border-default px-2 font-medium text-label bg-surface-base"
            value={selected}
            onChange={(e) => changeSession(e.target.value)}
          >
            {sessionIds.map((id) => {
              const s = run.sessions.find((item) => item.id === id);
              const of = conversationOf(run.sessions, id);
              return (
                <option key={id} value={id}>
                  {s && of ? `${roleOf(of)} · ${s.node} · visit ${s.visit} · ${id.slice(-6)}` : id}
                  {s?.active && !s.parked ? "" : " · history"}
                  {drafts[id] ? " · draft" : ""}
                </option>
              );
            })}
          </select>
        ) : (
          <p className="flex min-h-11 items-center gap-2 font-medium text-label text-ink-primary">
            <Bot aria-hidden className="size-4" />
            {role ? `${role} · ` : null}
            {awaited?.label}
          </p>
        )}
        {model ? (
          <p className="mr-auto text-label text-ink-muted">
            <ModelInUse of={model} />
          </p>
        ) : null}
        <span className="text-caption text-ink-muted">
          {active.length} live · Recent activity only
        </span>
      </div>
      <div className="relative flex flex-col" data-writes={writes}>
        <div
          ref={scroller}
          role="log"
          aria-label="Recent activity"
          onScroll={(e) => {
            const box = e.currentTarget;
            tail.current = box.scrollHeight - box.scrollTop - box.clientHeight < 16;
            if (tail.current) {
              previousBottom.current = box.scrollTop;
              setUnread(0);
            }
          }}
          className="conversation-log overflow-y-auto overscroll-contain text-body space-y-3 py-2 pr-2"
        >
          {!frames.length && !thread.length && (
            <p className="text-ink-muted">
              {session?.active || awaited
                ? "Waiting for the first update from this agent."
                : "No recent messages for this session."}
            </p>
          )}
          {own()}
          {blocks.map((block) => {
            if (block.kind === "outgoing") return own(block.seq);
            if (block.kind === "tools") {
              const first = block.calls[0];
              return first ? (
                <ToolGroup
                  key={callKey(first)}
                  calls={block.calls}
                  active={
                    !!session?.active &&
                    !session.parked &&
                    !["stopped", "finished", "closed"].includes(run.status)
                  }
                />
              ) : null;
            }
            if (block.kind === "relay") {
              const { after, relay } = block;
              return (
                <p key={`relay:${after}:${relay.sentence}`} className="text-label text-ink-muted">
                  {relay.sentence}
                </p>
              );
            }
            const { frame: m, author } = block;
            return (
              <div key={`${selected}:${m.seq}`} className="space-y-3">
                {m.kind.startsWith("tool") ? (
                  <LegacyTool message={m} />
                ) : m.kind === "voice" ? (
                  <div>
                    <div className="flex items-start gap-2 text-label leading-6">
                      <Bot className="size-6 shrink-0 rounded-md bg-surface-subtle p-1 text-tone-accent-fg" />
                      <div className="min-w-0 text-ink-muted">
                        <strong className="mr-2 text-ink-primary">{role ?? "Agent"}</strong>
                        {session?.node}
                        {author ? (
                          <>
                            {" · "}
                            <span className={author.isPick ? "" : "text-ink-primary"}>
                              {author.name}
                            </span>
                          </>
                        ) : null}
                      </div>
                    </div>
                    <p className="mt-1 sm:ml-8 max-w-[70ch] leading-relaxed whitespace-pre-wrap">
                      {m.text}
                    </p>
                  </div>
                ) : (
                  <p className="text-label text-ink-muted">
                    {m.kind} · {m.text}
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
              ? "You can read this session."
              : "This session is no longer live."}{" "}
          {text && "Your draft stays here while this run is open. Copy it before leaving."}
        </p>
      ) : null}
      <div className="flex flex-wrap gap-3 items-center justify-between text-caption text-ink-muted">
        <button type="button" className="min-h-10 hover:underline" onClick={showEvents}>
          View recorded events
        </button>
        {requested === selected ? <span role="status">Interruption requested</span> : null}
        {canSend && (
          <Button
            variant="ghost"
            disabled={!connected || interruptSession.isPending}
            onClick={() => {
              interruptSession.reset();
              setInterrupt(selected);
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
        disabled={!canSend || interrupt !== selected || !connected}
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
