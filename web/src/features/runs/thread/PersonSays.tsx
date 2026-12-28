import { useRef } from "react";
import { markOf } from "../../../lib/marks";
import type { ThreadEntry, ThreadEntryBody } from "../../../protocol/generated";
import { useRunScreen } from "../runScreen";
import {
  decisionSays,
  followsSay,
  messageSays,
  type OutgoingMessage,
  SEND_AGAIN,
  TAKE_BACK,
} from "../runWindow";
import { RunLink } from "./RunLink";

/** A request longer than this opens on demand: it is a document, and the thread is about the run. */
const LONG_REQUEST = 1_200;
/** As above, for one with many short lines. */
const LONG_REQUEST_LINES = 16;

export function RequestBubble({
  entry,
  request,
  open,
}: {
  entry: ThreadEntry;
  request: Extract<ThreadEntryBody, { kind: "request" }>;
  open: boolean;
}) {
  const { fold } = useRunScreen();
  const bubble = useRef<HTMLDivElement>(null);
  const text = request.text.trim();
  const long = text.length > LONG_REQUEST || text.split("\n").length > LONG_REQUEST_LINES;
  const [follows, ...includes] = request.follows ? followsSay(request.follows) : [];
  return (
    <>
      <div ref={bubble} className="run-bubble" data-cut={long && !open}>
        {text}
      </div>
      {long ? (
        <p className="run-under">
          <button
            type="button"
            className="run-link"
            aria-expanded={open}
            onClick={() => bubble.current && fold(entry.id, bubble.current, !open)}
          >
            {open ? "Show less" : "Show the whole request"}
          </button>
        </p>
      ) : null}
      {request.follows ? (
        <p className="run-under">
          <RunLink run={request.follows.run}>{follows}</RunLink>
          {includes.map((line) => (
            <span key={line}> · {line}</span>
          ))}
        </p>
      ) : null}
    </>
  );
}

export function MessageBubble({
  message,
}: {
  message: Extract<ThreadEntryBody, { kind: "message" }>;
}) {
  return (
    <>
      {message.text ? <div className="run-bubble">{message.text}</div> : null}
      <p className="run-under">
        {message.by === "you" ? "" : `${message.by} · `}
        {messageSays(message.to, message.interrupts)}
      </p>
    </>
  );
}

/** What the person told an agent and the thread does not have yet. */
export function OutgoingBubble({ message }: { message: OutgoingMessage }) {
  const { live } = useRunScreen();
  const { ticket, state } = message;
  return (
    <div className="run-entry" data-row={`outgoing/${ticket}`}>
      <div className="run-bubble" data-state={state.kind}>
        {message.text}
      </div>
      <p
        className="run-under"
        data-mark={markOf("MessageState", state)}
        data-toned={state.kind === "not_sent"}
      >
        <span>{message.says}</span>
        {message.sendsAgain ? (
          <button
            type="button"
            className="run-link"
            onClick={() => live.act({ kind: "send_again", ticket })}
          >
            {SEND_AGAIN}
          </button>
        ) : null}
        {state.kind === "not_sent" ? (
          <button
            type="button"
            className="run-link"
            onClick={() => live.act({ kind: "take_back", ticket })}
          >
            {TAKE_BACK}
          </button>
        ) : null}
      </p>
    </div>
  );
}

/** An answer with words of its own: they are the person's, so they read as such. */
export function AnswerBubble({
  state,
}: {
  state: Extract<Extract<ThreadEntryBody, { kind: "decision" }>["state"], { kind: "answered" }>;
}) {
  return (
    <>
      {state.notes.map((note) => (
        <div key={`${note.place}:${note.text}`} className="run-bubble">
          <small>{note.place}</small>
          {note.text}
        </div>
      ))}
      {state.text ? <div className="run-bubble">{state.text}</div> : null}
      <p className="run-under">{decisionSays(state)}</p>
    </>
  );
}
