import { memo, useState } from "react";
import type { Event, RunView } from "../../../protocol/generated";
import { useRunEvents } from "../../../protocol/queries";
import { Reading } from "../evidence/Reading";

/** How many events show at once: more than a screen, and few enough to paint in a frame. */
const PAGE = 200;

/** Every event of the run, the last ones first in sight and in the order they happened. */
export const Events = memo(function Events({ run }: { run: RunView }) {
  const query = useRunEvents(run.id);
  const [step, setStep] = useState("");
  const [kind, setKind] = useState("");
  const [shown, setShown] = useState(PAGE);
  return (
    <Reading query={query} what="the events">
      {({ items }) => {
        const chosen = items.filter(
          (event) => (!step || nodeOf(event, run) === step) && (!kind || event.body.kind === kind),
        );
        const earlier = Math.max(0, chosen.length - shown);
        return (
          <>
            <div className="run-filters">
              <select
                aria-label="Step"
                value={step}
                onChange={({ target }) => setStep(target.value)}
              >
                <option value="">All steps</option>
                {run.route.nodes.map(({ path }) => (
                  <option key={path}>{path}</option>
                ))}
              </select>
              <select
                aria-label="Event type"
                value={kind}
                onChange={({ target }) => setKind(target.value)}
              >
                <option value="">All events</option>
                {[...new Set(items.map(({ body }) => body.kind))].sort().map((one) => (
                  <option key={one} value={one}>
                    {one.replaceAll("_", " ")}
                  </option>
                ))}
              </select>
            </div>
            {chosen.length === 0 ? (
              <p className="run-quiet">No events match these filters.</p>
            ) : null}
            {earlier > 0 ? (
              <button type="button" className="run-link" onClick={() => setShown(shown + PAGE)}>
                Show {Math.min(earlier, PAGE)} earlier events
              </button>
            ) : null}
            <ol className="run-events">
              {chosen.slice(earlier).map((event) => (
                <OneEvent key={event.seq} event={event} run={run} />
              ))}
            </ol>
          </>
        );
      }}
    </Reading>
  );
});

/** One event, with its raw JSON inside. An event never changes, so it paints once. */
const OneEvent = memo(
  function OneEvent({ event, run }: { event: Event; run: RunView }) {
    const [open, setOpen] = useState(false);
    const node = nodeOf(event, run);
    return (
      <li>
        <details open={open} onToggle={({ currentTarget }) => setOpen(currentTarget.open)}>
          <summary>
            <i>{event.seq}</i>
            <span>
              <code>{titleOf(event)}</code>
              {node ? <code className="run-event-step">{node}</code> : null}
              <small>
                {event.actor.id} ·{" "}
                <time dateTime={new Date(event.at).toISOString()}>
                  {new Date(event.at).toLocaleString()}
                </time>
              </small>
            </span>
          </summary>
          {open ? <pre className="run-output">{JSON.stringify(event, null, 2)}</pre> : null}
        </details>
      </li>
    );
  },
  (before, after) => before.event.seq === after.event.seq,
);

/** The step an event is about, by its own word or by the decision or the session it names. */
function nodeOf({ body }: Event, run: RunView): string | undefined {
  if ("node" in body && typeof body.node === "string") return body.node;
  if ("decision" in body) return run.decisions.find(({ id }) => id === body.decision)?.node;
  if ("session" in body) return run.sessions.find(({ id }) => id === body.session)?.node;
  return undefined;
}

/** Its kind, with what tells one from another of the same kind. */
function titleOf({ body }: Event): string {
  switch (body.kind) {
    case "decision_resolved":
      return `${body.kind} ${body.option}`;
    case "node_routed":
      return `${body.kind} ${body.from} → ${body.to}`;
    case "run_finished":
      return `${body.kind} ${body.outcome}`;
    default:
      return "visit" in body && typeof body.visit === "number" && body.visit > 1
        ? `${body.kind} visit ${body.visit}`
        : body.kind;
  }
}
