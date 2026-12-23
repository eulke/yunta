import { useState } from "react";
import type { Event, RunView } from "../../protocol/generated";
import { eventNode, eventTitle } from "./runView";
export function RunActivity({
  events,
  run,
  initial,
}: {
  events: Event[];
  run: RunView;
  initial?: string | undefined;
}) {
  const [step, setStep] = useState(initial ?? "");
  const [kind, setKind] = useState("");
  const visible = events.filter(
    (e) => (!step || eventNode(e, run) === step) && (!kind || e.body.kind === kind),
  );
  return (
    <div className="space-y-4">
      <div className="flex gap-2 flex-wrap text-label">
        <select
          aria-label="Step"
          value={step}
          className="min-w-0 max-w-full rounded-md px-2 min-h-11 border border-border-default bg-surface-base"
          onChange={(e) => setStep(e.target.value)}
        >
          <option value="">All steps</option>
          {run.route.nodes.map((n) => (
            <option key={n.path}>{n.path}</option>
          ))}
        </select>
        <select
          aria-label="Event type"
          value={kind}
          className="min-w-0 max-w-full rounded-md px-2 min-h-11 border border-border-default bg-surface-base"
          onChange={(e) => setKind(e.target.value)}
        >
          <option value="">All events</option>
          {[...new Set(events.map((e) => e.body.kind))].sort().map((k) => (
            <option key={k} value={k}>
              {k.replaceAll("_", " ")}
            </option>
          ))}
        </select>
      </div>
      {visible.length === 0 ? <p>No events match these filters.</p> : null}
      <ol className="divide-y divide-border-subtle">
        {visible.map((ev) => (
          <li key={ev.seq}>
            <details>
              <summary className="py-3 cursor-pointer text-body font-medium">
                {eventTitle(ev, run)}
                <span className="block text-caption text-ink-muted pl-4">
                  #{ev.seq} · {ev.actor.id} · {new Date(ev.at).toISOString()}
                </span>
              </summary>
              <pre className="max-w-full overflow-x-auto text-code p-3 bg-surface-subtle rounded-md">
                {JSON.stringify(ev, null, 2)}
              </pre>
            </details>
          </li>
        ))}
      </ol>
    </div>
  );
}
