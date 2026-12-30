import { ChevronDown, SquareTerminal } from "lucide-react";
import { Fragment, memo, type ReactNode, useContext, useState } from "react";
import { AgentFace } from "../../../components/AgentFace";
import { Part } from "../../../components/count/Total";
import { exceptionsOf, totalOf } from "../../../lib/breakdown";
import { marked } from "../../../lib/marks";
import { counted } from "../../../lib/words";
import type { RunView, SessionView } from "../../../protocol/generated";
import { AgentName } from "../../models/AgentName";
import type { Along, Relay } from "../../models/relay";
import { sessionSeat } from "../../models/roleBinding";
import type { Step } from "../evidenceWords";
import { ModelRelay } from "../ModelRelay";
import { PlainText } from "../PlainText";
import { OpenRows, useRunScreen } from "../runScreen";
import {
  callFacts,
  callSays,
  callsOf,
  restsFolded,
  type Said,
  type TalkLine,
  TOOLS,
  type ToolRow,
} from "../runWindow";
import { useClock, useListening, useRun, useTalk } from "../useLiveRun";
import { Mark } from "./Mark";

/** The heading names the original role. A handoff or a separate review role needs its own byline. */
function namedInHeading(run: RunView | null, sessions: readonly string[]): SessionView | undefined {
  if (sessions.length !== 1) return;
  const author = run?.sessions.find(({ id }) => id === sessions[0]);
  const role = author?.accounting?.review_role;
  if (!author?.agent_profile || author.took_over || author.goes_on_from) return;
  if (role && role !== author.agent_profile) return;
  return author;
}

export function StepBy({ step }: { step: Step }) {
  const { live } = useRunScreen();
  const run = useRun(live);
  const author = namedInHeading(run, step.sessions);
  const seat = author && sessionSeat(run, author);
  const icon = author?.icon;
  return (
    <span className="run-step-by">
      {seat?.binding && author?.agent_profile === seat.agent_profile ? (
        <AgentName name={seat.agent_profile} icon={icon} binding={seat.binding}>
          {step.by}
        </AgentName>
      ) : (
        <>
          {icon && <AgentFace icon={icon} size={18} className="mr-1.5" />}
          {step.by}
        </>
      )}
    </span>
  );
}

/**
 * What the sessions of a row said and did, one after the other. Where another model answers, a
 * dashed line goes along all of it, over the air between two sessions too.
 */
export function Talk({
  of,
  sessions,
  working,
  hasBy = false,
}: {
  /** What shows it: an entry of the thread, or the evidence. */
  of: string;
  sessions: readonly string[];
  /** Whether the last of them is at work. */
  working: boolean;
  /** A step in the thread names its worker in the heading. Evidence has no such heading. */
  hasBy?: boolean;
}) {
  const { live } = useRunScreen();
  useTalk(live, sessions);
  const { model } = live;
  // What a person finds as they come is no news to them.
  const [found] = useState(() => whoAnswers(model.run));
  const named = hasBy && namedInHeading(model.run, sessions);
  const talks = sessions.map((session) => ({ session, lines: model.talk(sessions, session) }));
  return talks.map(({ session, lines }, at) => (
    <SessionTalk
      key={session}
      of={of}
      session={session}
      author={named ? undefined : model.run?.sessions.find(({ id }) => id === session)}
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
  author,
  lines,
  goesInto,
  isNews,
  working,
}: {
  of: string;
  session: string;
  author: SessionView | undefined;
  lines: readonly TalkLine[];
  /** Whether the line of the session before it comes down to this one. */
  goesInto: boolean;
  isNews: (relay: Relay) => boolean;
  working: boolean;
}) {
  const { live } = useRunScreen();
  useListening(live, session);
  const { model } = live;
  const lastSaid = model.lastSaid(session);
  // What it had said is no news to a person, however long it takes to come.
  const [found, setFound] = useState(lastSaid);
  if (found === null && lastSaid !== null) setFound(lastSaid);
  const goesFurtherBack = model.goesFurtherBack(session);
  const problem = model.voiceProblem(session);
  const last = lines.at(-1);
  const first = lines[0];
  const seat = author && sessionSeat(model.run, author);
  const namedByRelay =
    first?.kind === "relay" &&
    first.agent_profile === author?.agent_profile &&
    first.icon === (author?.icon ?? null);
  return (
    <article
      className="run-talk"
      data-live={working || undefined}
      aria-label={author?.agent_profile}
    >
      {author?.agent_profile && (first || working) && !namedByRelay ? (
        <small className="run-author">
          <AgentName
            name={author.agent_profile}
            icon={author.icon}
            binding={seat?.agent_profile === author.agent_profile ? seat.binding : null}
          />
        </small>
      ) : null}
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
          <Beside
            key={keyOf(line.said)}
            along={line.along}
            isNews={found !== null && seqOf(line.said) > found}
          >
            <OneSaid
              row={`${of}/${session}/${keyOf(line.said)}`}
              said={line.said}
              by={line.by}
              writing={working && line === last}
            />
          </Beside>
        ),
      )}
      {working ? <LiveLine session={session} along={last?.along ?? null} /> : null}
    </article>
  );
}

/** Something of a session, with the line of another model at its side as far as that one goes. */
function Beside({
  along,
  isNews = false,
  children,
}: {
  along: Along | null;
  /** Whether it is said while the person has the session on screen. */
  isNews?: boolean;
  children: ReactNode;
}) {
  return (
    <div className="run-said" data-along={along ?? undefined} data-news={isNews || undefined}>
      {children}
    </div>
  );
}

/** What tells it from all else that its session said, the same while it goes on. */
function keyOf(said: Said): string {
  return `${said.kind}:${seqOf(said)}`;
}

/** The first frame of it. */
function seqOf(said: Said): number {
  return said.kind === "tools" ? (said.calls[0]?.seq ?? 0) : said.seq;
}

/** Something it said. A frame paints only the last one, since the others stay as they were. */
const OneSaid = memo(
  function OneSaid({
    row,
    said,
    by,
    writing,
  }: {
    /** What tells it from every other row of the thread. */
    row: string;
    said: Said;
    by: string | null;
    writing: boolean;
  }) {
    switch (said.kind) {
      case "prose":
        return (
          <p data-row={row} className={writing ? "run-prose run-writes" : "run-prose"}>
            <PlainText text={said.text.trim()} />
            {by === null ? null : <small className="run-by">{by}</small>}
          </p>
        );
      case "output":
        return (
          <pre data-row={row} className="run-output">
            {said.text}
          </pre>
        );
      case "tools":
        return <Tools row={row} calls={said.calls} working={writing} />;
    }
  },
  (before, after) =>
    before.row === after.row &&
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
function Tools({
  row,
  calls,
  working,
}: {
  row: string;
  calls: readonly ToolRow[];
  working: boolean;
}) {
  const { fold } = useRunScreen();
  const open = useContext(OpenRows).get(row);
  const all = callsOf(calls);
  const shows = open ?? !restsFolded(calls);
  // The line of a session at work says what it runs.
  const shown = working && !open ? calls.filter(({ status }) => status !== "running") : calls;
  const rows = shown.map((call) => {
    const key = callKey(call);
    return <OneCall key={key} row={`${row}/${key}`} call={call} />;
  });
  if (all === null) return <div data-row={row}>{rows}</div>;
  return (
    <div data-row={row} className="run-tools">
      <button
        type="button"
        aria-expanded={shows}
        onClick={({ currentTarget }) => fold(row, currentTarget, !shows)}
      >
        <SquareTerminal aria-hidden />
        <span>
          {counted(totalOf(all), ...TOOLS)}
          {exceptionsOf(all).map((part) => (
            <Fragment key={part.mark}>
              {" · "}
              <Part of={part} plain />
            </Fragment>
          ))}
        </span>
        <ChevronDown aria-hidden className="run-chevron" />
      </button>
      {shows ? <div>{rows}</div> : null}
    </div>
  );
}

function callKey({ frame, call }: ToolRow): string {
  return [frame.turn, call.id].join(":");
}

function OneCall({ row, call: made }: { row: string; call: ToolRow }) {
  const { fold } = useRunScreen();
  const open = useContext(OpenRows).get(row) ?? false;
  const { call, status, about } = made;
  const hint = status === "failed" ? call.result?.trim().split("\n")[0] : null;
  return (
    <details
      className="run-call"
      data-status={status}
      open={open}
      onToggle={({ currentTarget }) => {
        // The browser opens the one that has the words it searches for.
        const { open: shows, firstElementChild: line } = currentTarget;
        if (line && shows !== open) fold(row, line, shows);
      }}
    >
      {/* biome-ignore lint/a11y/noStaticElementInteractions: a summary is a button */}
      <summary
        onClick={(press) => {
          press.preventDefault();
          fold(row, press.currentTarget, !open);
        }}
      >
        <Mark of={marked("CallStatus", status)} />
        <span className="run-call-about">
          {call.name}
          {about ? <code>{about}</code> : null}
        </span>
        <span className="run-time">{callSays(made)}</span>
        {hint ? <span className="run-call-hint">{hint}</span> : null}
      </summary>
      <dl>
        {callFacts(made).map(([name, value]) => (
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
