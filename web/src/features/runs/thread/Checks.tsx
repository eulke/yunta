import type { ThreadEntry, ThreadEntryBody } from "../../../protocol/generated";
import { checksSay, failureSays, printedSays } from "../runWindow";
import { Fact } from "./Fact";
import { Mark } from "./Mark";
import { Elapsed } from "./StepRow";

/** The run's own checks over a commit: a line while they go well, a card for each that failed. */
export function Checks({
  entry,
  checks,
}: {
  entry: ThreadEntry;
  checks: Extract<ThreadEntryBody, { kind: "checks" }>;
}) {
  const { label, state, passed, attempt, failures } = checks;
  const says = checksSay(label, state, passed);
  switch (state) {
    case "working":
      return (
        <p className="run-fact">
          <Mark state="working" />
          <span>
            <b>{label}</b>
            {says.slice(label.length)}
          </span>
          <span className="run-time">
            <Elapsed since={entry.at} />
          </span>
        </p>
      );
    case "passed":
      return <Fact text={says} tone="good" name={label} />;
    case "failed": {
      const [only] = failures.length === 1 ? failures : [];
      const named = only && only.name !== label;
      return (
        <section className="run-card" aria-label={says}>
          <header>
            <h2>{says}</h2>
            {only ? (
              <span>
                {named ? `${only.name} ` : ""}
                {failureSays(only, attempt)}
              </span>
            ) : null}
          </header>
          {failures.map((failure) => (
            <div key={failure.name}>
              {only ? null : (
                <h3>
                  {failure.name} <span>{failureSays(failure, attempt)}</span>
                </h3>
              )}
              <pre className="run-output">{printedSays(failure.output)}</pre>
            </div>
          ))}
        </section>
      );
    }
  }
}
