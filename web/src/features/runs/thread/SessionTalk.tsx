import { ChevronDown, SquareTerminal } from "lucide-react";
import { memo, type ReactNode, useState } from "react";
import type { RunView } from "../../../protocol/generated";
import type { Along, Relay } from "../../models/relay";
import { ModelRelay } from "../ModelRelay";
import { PlainText } from "../PlainText";
import { useRunScreen } from "../runScreen";
import {
  callFacts,
  callSays,
  restsFolded,
  type Said,
  type TalkLine,
  type ToolRow,
  toolsSummary,
} from "../runWindow";
import { useClock, useListening, useTalk } from "../useLiveRun";
import { Mark } from "./Mark";

/**
 * What the sessions of a row said and did, one after the other. Where another model answers, a
 * dashed line goes along all of it, over the air between two sessions too.
 */
export function Talk({
  of,
  sessions,
  working,
}: {
  /** What shows it: an entry of the thread, or the evidence. */
  of: string;
  sessions: readonly string[];
  /** Whether the last of them is at work. */
  working: boolean;
}) {
  const { live } = useRunScreen();
  useTalk(live, sessions);
  const { model } = live;
  // What a person finds as they come is no news to them.
  const [found] = useState(() => whoAnswers(model.run));
  const talks = sessions.map((session) => ({ session, lines: model.talk(sessions, session) }));
  return talks.map(({ session, lines }, at) => (
    <SessionTalk
      key={session}
      of={of}
      session={session}
      lines={lines}
      goesInto={talks[at - 1]?.lines.at(-1)?.along === "through"}
      isNews={(relay) => !found.has(comesIn(relay))}
      working={working && at === sessions.length - 1}
    />
  ));
}

/** Each model that answers in each session of `run`. */
function whoAnswers(run: RunView | null): ReadonlySet<string> {
  return new Set(
    (run?.sessions ?? []).flatMap(({ id, model_name, stand_in, earlier_stand_ins = [] }) =>
      [{ model_name }, ...earlier_stand_ins, ...(stand_in ? [stand_in] : [])].map((it) =>
        answersIn(id, it.model_name),
      ),
    ),
  );
}

function comesIn({ session, figure }: Relay): string {
  return answersIn(session, (figure.parts.at(-1) ?? figure.parts[0]).name);
}

function answersIn(session: string, model: string): string {
  return JSON.stringify([session, model]);
}

/** What one session said and did, oldest first, and what it is at while it works. */
function SessionTalk({
  of,
  session,
  lines,
  goesInto,
  isNews,
  working,
}: {
  of: string;
  session: string;
  lines: readonly TalkLine[];
  /** Whether the line of the session before it comes down to this one. */
  goesInto: boolean;
  isNews: (relay: Relay) => boolean;
  working: boolean;
}) {
  const { live } = useRunScreen();
  useListening(live, session);
  const { model } = live;
  const goesFurtherBack = model.goesFurtherBack(session);
  const problem = model.voiceProblem(session);
  const last = lines.at(-1);
  return (
    <div className="run-talk">
      {goesFurtherBack || problem ? (
        <Beside along={goesInto ? "through" : null}>
          {goesFurtherBack ? (
            <button
              type="button"
              className="run-link"
              onClick={() => live.act({ kind: "read_further_back", session })}
            >
              Show what it said before
            </button>
          ) : null}
          {problem ? <p className="run-problem">{problem}</p> : null}
        </Beside>
      ) : null}
      {lines.map((line) =>
        line.kind === "relay" ? (
          <ModelRelay
            key={`relay:${line.nth}`}
            id={`${of}/${line.session}/${line.nth}`}
            relay={line}
            along={line.along}
            isNews={isNews(line)}
          />
        ) : (
          <Beside key={keyOf(line.said)} along={line.along}>
            <OneSaid said={line.said} by={line.by} writing={working && line === last} />
          </Beside>
        ),
      )}
      {working ? <LiveLine session={session} along={last?.along ?? null} /> : null}
    </div>
  );
}

/** Something of a session, with the line of another model at its side as far as that one goes. */
function Beside({ along, children }: { along: Along | null; children: ReactNode }) {
  return (
    <div className="run-said" data-along={along ?? undefined}>
      {children}
    </div>
  );
}

function keyOf(said: Said): string {
  return said.kind === "tools" ? `tools:${said.calls[0]?.frame.seq}` : `${said.kind}:${said.seq}`;
}

/** Something it said. A frame paints only the last one, since the others stay as they were. */
const OneSaid = memo(
  function OneSaid({ said, by, writing }: { said: Said; by: string | null; writing: boolean }) {
    switch (said.kind) {
      case "prose":
        return (
          <p data-row className={writing ? "run-prose run-writes" : "run-prose"}>
            <PlainText text={said.text.trim()} />
            {by === null ? null : <small className="run-by">{by}</small>}
          </p>
        );
      case "output":
        return (
          <pre data-row className="run-output">
            {said.text}
          </pre>
        );
      case "tools":
        return <Tools calls={said.calls} working={writing} />;
    }
  },
  (before, after) =>
    before.writing === after.writing &&
    before.by === after.by &&
    (before.said === after.said || JSON.stringify(before.said) === JSON.stringify(after.said)),
);

/**
 * What the session is at, and how long ago it was heard. The line of another model at work ends
 * beside it.
 */
function LiveLine({ session, along }: { session: string; along: Along | null }) {
  const { live } = useRunScreen();
  const now = useClock(live);
  const line = live.model.liveLine(session, now);
  if (!line) return null;
  return (
    <Beside along={along === "goes_on" ? along : null}>
      <p className="run-tool-line">
        <SquareTerminal aria-hidden />
        <span title={line.does}>{line.does || "Working"}</span>
        <span className="run-beat">{line.beat}</span>
      </p>
    </Beside>
  );
}

/** The calls between two things it said. A failed one always shows. */
function Tools({ calls, working }: { calls: readonly ToolRow[]; working: boolean }) {
  const [open, setOpen] = useState<boolean>();
  const summary = toolsSummary(calls);
  const shows = open ?? !restsFolded(calls);
  // The line of a session at work says what it runs.
  const shown = working && !open ? calls.filter(({ status }) => status !== "running") : calls;
  const rows = shown.map((call) => <OneCall key={callKey(call)} call={call} />);
  if (summary === null) return <div data-row>{rows}</div>;
  return (
    <div data-row className="run-tools">
      <button type="button" aria-expanded={shows} onClick={() => setOpen(!shows)}>
        <SquareTerminal aria-hidden />
        <span>{summary}</span>
        <ChevronDown aria-hidden className="run-chevron" />
      </button>
      {shows ? rows : null}
    </div>
  );
}

function callKey({ frame, call }: ToolRow): string {
  return [frame.turn, call.id].join(":");
}

const CALL_MARKS = {
  running: "working",
  finished: "done",
  failed: "failed",
  incomplete: "stopped",
} as const;

function OneCall({ call: row }: { call: ToolRow }) {
  const { call, status, about } = row;
  const hint = status === "failed" ? call.result?.trim().split("\n")[0] : null;
  return (
    <details className="run-call" data-status={status}>
      <summary>
        <Mark state={CALL_MARKS[status]} />
        <span className="run-call-about">
          {call.name}
          {about ? <code>{about}</code> : null}
        </span>
        <span className="run-time">{callSays(row)}</span>
        {hint ? <span className="run-call-hint">{hint}</span> : null}
      </summary>
      <dl>
        {callFacts(row).map(([name, value]) => (
          <div key={name}>
            <dt>{name}</dt>
            <dd>
              <pre>{value}</pre>
            </dd>
          </div>
        ))}
      </dl>
    </details>
  );
}
