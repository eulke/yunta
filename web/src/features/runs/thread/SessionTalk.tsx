import { ChevronDown, SquareTerminal } from "lucide-react";
import { memo, useState } from "react";
import { PlainText } from "../PlainText";
import { useRunScreen } from "../runScreen";
import { restsFolded, type Said, type ToolRow, toolsSummary } from "../runWindow";
import { useClock, useSaid } from "../useLiveRun";
import { Mark } from "./Mark";

/** What one session said and did, oldest first, and what it is at while it works. */
export function SessionTalk({ session, working }: { session: string; working: boolean }) {
  const { live } = useRunScreen();
  useSaid(live, session);
  const { model } = live;
  const said = model.said(session);
  const problem = model.voiceProblem(session);
  const last = said.at(-1);
  return (
    <>
      {model.goesFurtherBack(session) ? (
        <button
          type="button"
          className="run-link"
          onClick={() => live.act({ kind: "read_further_back", session })}
        >
          Show what it said before
        </button>
      ) : null}
      {problem ? <p className="run-problem">{problem}</p> : null}
      {said.map((one) => (
        <OneSaid key={keyOf(one)} said={one} writing={working && one === last} />
      ))}
      {working ? <LiveLine session={session} /> : null}
    </>
  );
}

function keyOf(said: Said): string {
  return said.kind === "tools" ? `tools:${said.calls[0]?.frame.seq}` : `${said.kind}:${said.seq}`;
}

/** Something it said. A frame paints only the last one, since the others stay as they were. */
const OneSaid = memo(
  function OneSaid({ said, writing }: { said: Said; writing: boolean }) {
    switch (said.kind) {
      case "prose":
        return (
          <p data-row className={writing ? "run-prose run-writes" : "run-prose"}>
            <PlainText text={said.text.trim()} />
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
    (before.said === after.said || JSON.stringify(before.said) === JSON.stringify(after.said)),
);

/** What the session is at, and how long ago it was heard. */
function LiveLine({ session }: { session: string }) {
  const { live } = useRunScreen();
  const now = useClock(live);
  const line = live.model.liveLine(session, now);
  if (!line) return null;
  return (
    <p className="run-tool-line">
      <SquareTerminal aria-hidden />
      <span title={line.does}>{line.does || "Working"}</span>
      <span className="run-beat">{line.beat}</span>
    </p>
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

const CALL_WORDS: Record<ToolRow["status"], string> = {
  running: "running",
  finished: "finished",
  failed: "failed",
  incomplete: "no final status",
};
const CALL_MARKS = {
  running: "working",
  finished: "done",
  failed: "failed",
  incomplete: "stopped",
} as const;

function OneCall({ call: { call, status, about, took } }: { call: ToolRow }) {
  const failed = status === "failed";
  const hint = failed ? call.result?.trim().split("\n")[0] : null;
  const facts: readonly (readonly [string, string | null | undefined])[] = [
    ["Tool", call.name],
    ["Command", call.command],
    ["Arguments", call.arguments],
    ["Exit code", call.exit_code == null ? null : String(call.exit_code)],
    [failed ? "Error" : "Result", call.result || resultMissing(status)],
  ];
  return (
    <details className="run-call" data-status={status}>
      <summary>
        <Mark state={CALL_MARKS[status]} />
        <span className="run-call-about">
          {call.name}
          {about ? <code>{about}</code> : null}
        </span>
        <span className="run-time">
          {[status === "finished" ? null : CALL_WORDS[status], took].filter(Boolean).join(" · ")}
        </span>
        {hint ? <span className="run-call-hint">{hint}</span> : null}
      </summary>
      <dl>
        {facts.map(([name, value]) =>
          value ? (
            <div key={name}>
              <dt>{name}</dt>
              <dd>
                <pre>{value}</pre>
              </dd>
            </div>
          ) : null,
        )}
      </dl>
    </details>
  );
}

function resultMissing(status: ToolRow["status"]): string {
  switch (status) {
    case "running":
      return "Waiting for the tool…";
    case "incomplete":
      return "No final status received.";
    default:
      return "It printed nothing.";
  }
}
