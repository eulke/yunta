import { shortCommit } from "../../../lib/format";
import type { ThreadEntryBody } from "../../../protocol/generated";
import { useRunScreen } from "../runScreen";
import { outcomeRows } from "../runWindow";

/** How the run ended. */
export function OutcomeCard({
  outcome,
}: {
  outcome: Extract<ThreadEntryBody, { kind: "outcome" }>;
}) {
  const { open } = useRunScreen();
  const { headline, pull_request: pullRequest, receipt } = outcome;
  return (
    <section className="run-card" aria-label={headline}>
      <header>
        <h2>{headline}</h2>
        {pullRequest ? <span>pull request #{pullRequest.number}</span> : null}
        {receipt ? (
          <button
            type="button"
            className="run-link"
            onClick={() => open({ kind: "record", section: "receipt" })}
          >
            Receipt
          </button>
        ) : null}
      </header>
      <dl className="run-facts">
        {outcomeRows(outcome).map(([name, value]) => (
          <div key={name}>
            <dt>{name}</dt>
            <dd>
              {name === "Pull request" && pullRequest ? (
                <a className="run-link" href={pullRequest.url} target="_blank" rel="noreferrer">
                  {value}
                </a>
              ) : name === "Commit" ? (
                <code title={value}>{shortCommit(value)}</code>
              ) : name === "Branch" ? (
                <code>{value}</code>
              ) : (
                value
              )}
            </dd>
          </div>
        ))}
      </dl>
    </section>
  );
}
