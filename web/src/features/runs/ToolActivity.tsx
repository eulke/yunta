import { Check, ChevronRight, CircleAlert, CircleDashed, Terminal, Wrench } from "lucide-react";
import { useId, useState } from "react";
import type { ToolCallView, VoiceMessage } from "../../protocol/generated";
import type { Author, Relay, ThreadLine } from "../models/relay";

type Call = VoiceMessage & { tool_call: ToolCallView };
type Block =
  | { kind: "message"; frame: VoiceMessage; author: Author | null }
  /** Another model comes in after the frame `after`, or before the first one. */
  | { kind: "relay"; relay: Relay; after: number | undefined }
  | { kind: "tools"; calls: Call[] }
  | { kind: "outgoing"; seq: number };

function isCall(frame: VoiceMessage): frame is Call {
  return !!frame.tool_call && frame.kind.startsWith("tool_");
}

// Keep the start's place, including messages sent while a call is running. A snapshot
// can replay the outcome without its start, or interleave it with another call.
export function conversationBlocks(
  lines: readonly ThreadLine<VoiceMessage>[],
  sent: Set<number | undefined>,
): Block[] {
  const blocks: Block[] = [];
  const seen = new Map<string, { group: Call[]; index: number }>();
  let after: number | undefined;
  for (const line of lines) {
    if (line.kind === "relay") {
      blocks.push({ kind: "relay", relay: line, after });
      continue;
    }
    const { frame, author } = line;
    after = frame.seq;
    if (!isCall(frame)) {
      blocks.push({ kind: "message", frame, author });
    } else {
      const key = callKey(frame);
      const original = seen.get(key);
      if (original) {
        if ((original.group[original.index]?.seq ?? 0) < frame.seq)
          original.group[original.index] = frame;
      } else {
        const last = blocks.at(-1);
        const group =
          last?.kind === "tools" && last.calls[0]?.turn === frame.turn ? last.calls : [];
        if (!group.length) blocks.push({ kind: "tools", calls: group });
        seen.set(key, { group, index: group.length });
        group.push(frame);
      }
    }
    if (sent.has(frame.seq)) blocks.push({ kind: "outgoing", seq: frame.seq });
  }
  return blocks;
}

export function callKey({ session_id, turn, tool_call }: Call) {
  return [session_id, turn, tool_call.id].join(":");
}

function duration(ms: number) {
  if (ms < 1000) return `${ms} ms`;
  return `${(ms / 1000).toFixed(1)} s`;
}

function outcome(frame: Call, active: boolean) {
  switch (frame.kind) {
    case "tool_started":
      return active ? "Running" : "Incomplete";
    case "tool_finished":
      return "Finished";
    case "tool_error":
      return "Failed";
    default:
      return "Incomplete";
  }
}

function Detail({ title, value }: { title: string; value: string }) {
  return (
    <div>
      <dt className="text-caption font-medium text-ink-muted mb-1">{title}</dt>
      <dd>
        <pre className="text-code text-ink-body whitespace-pre-wrap [overflow-wrap:anywhere]">
          {value}
        </pre>
      </dd>
    </div>
  );
}

// A path or search term distinguishes adjacent calls. The disclosure retains the
// actual preview even when truncation leaves an incomplete JSON document.
function target(args?: string | null) {
  if (!args || !/^[[{]/.test(args)) return args;
  try {
    const input = JSON.parse(args);
    if (Array.isArray(input)) return input.filter((v) => typeof v === "string").join(", ");
    for (const key of ["file_path", "filePath", "pattern", "query", "path", "url"]) {
      if (typeof input[key] === "string") return input[key];
    }
  } catch {
    return undefined;
  }
  return undefined;
}

function ToolRow({
  frame,
  active,
  keepOpen,
}: {
  frame: Call;
  active: boolean;
  keepOpen: () => void;
}) {
  const { name, command, arguments: args, result, duration_ms, exit_code } = frame.tool_call;
  const subject = command || target(args);
  const status = outcome(frame, active);
  const failed = status === "Failed";
  const Icon = failed ? CircleAlert : status === "Finished" ? Check : CircleDashed;
  const Type = command ? Terminal : Wrench;
  const color = failed
    ? "text-tone-danger-fg"
    : status === "Finished"
      ? "text-tone-success-fg"
      : status === "Running"
        ? "text-tone-accent-fg"
        : "text-ink-muted";
  const hint = failed ? result?.trim().split("\n")[0] : undefined;
  return (
    <details
      className="group/call min-w-0"
      onToggle={(e) => {
        if (e.currentTarget.open) keepOpen();
      }}
    >
      <summary className="block list-none cursor-pointer rounded-md hover:bg-surface-subtle focus-visible:outline-2 focus-visible:outline-border-focus px-2 py-2 [&::-webkit-details-marker]:hidden">
        <span className="flex flex-wrap items-center gap-x-2 gap-y-1 min-h-6">
          <ChevronRight
            aria-hidden
            className="size-3.5 shrink-0 text-ink-muted group-open/call:rotate-90"
          />
          <Type aria-hidden className="size-4 text-ink-muted shrink-0" />
          <span className="font-medium truncate max-w-[55%]">{name}</span>
          <span className={`inline-flex items-center shrink-0 gap-1 ml-auto text-caption ${color}`}>
            <Icon aria-hidden className="size-3.5" />
            {status}
          </span>
          {duration_ms != null && (
            <span className="tabular-nums text-caption text-ink-muted">
              {duration(duration_ms)}
            </span>
          )}
        </span>
        {subject && <code className="block truncate text-code text-ink-muted ml-6">{subject}</code>}
        {hint && (
          <span className="block text-tone-danger-fg ml-6 mt-1 line-clamp-2 [overflow-wrap:anywhere] group-open/call:hidden">
            {hint}
          </span>
        )}
      </summary>
      <dl className="p-3 ml-3 mb-2 rounded-md bg-surface-subtle space-y-3">
        {name.length > 18 && <Detail title="Tool" value={name} />}
        {command && <Detail title="Command" value={command} />}
        {args && <Detail title="Arguments" value={args} />}
        {exit_code != null && <Detail title="Exit code" value={String(exit_code)} />}
        <Detail
          title={failed ? "Error" : "Result"}
          value={
            result ||
            (status === "Running"
              ? "Waiting for the tool…"
              : status === "Incomplete"
                ? "No final status received."
                : "No output provided.")
          }
        />
      </dl>
    </details>
  );
}

export function ToolGroup({ calls, active }: { calls: Call[]; active: boolean }) {
  const id = useId();
  const [expanded, setExpanded] = useState<boolean>();
  const counts = new Map<string, number>();
  for (const call of calls) {
    const label = outcome(call, active);
    counts.set(label, (counts.get(label) ?? 0) + 1);
  }
  const open =
    calls.length === 1 ||
    (expanded ?? (calls.length < 3 || counts.get("Finished") !== calls.length));
  return (
    <div className="sm:ml-8 text-label border-l border-border-subtle pl-1 min-w-0">
      {calls.length > 1 && (
        <button
          type="button"
          aria-expanded={open}
          aria-controls={id}
          onClick={() => setExpanded(!open)}
          className="flex items-center gap-x-2 flex-wrap w-full rounded-md hover:bg-surface-subtle min-h-10 px-2 text-ink-muted"
        >
          <ChevronRight aria-hidden className={`size-3.5 ${open ? "rotate-90" : ""}`} />
          <span className="text-ink-primary font-medium">{calls.length} tools</span>
          {["Failed", "Running", "Incomplete", "Finished"].map(
            (label) =>
              counts.has(label) && (
                <span
                  key={label}
                  className={label === "Failed" ? "text-tone-danger-fg font-medium" : ""}
                >
                  {counts.get(label)} {label.toLowerCase()}
                </span>
              ),
          )}
        </button>
      )}
      <div hidden={!open} id={id} className="min-w-0">
        {calls.map((frame) => (
          <ToolRow
            key={callKey(frame)}
            frame={frame}
            active={active}
            keepOpen={() => setExpanded(true)}
          />
        ))}
      </div>
    </div>
  );
}
