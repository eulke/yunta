import type { ThreadEntryBody } from "../../../protocol/generated";
import { failureSays, printedSays } from "../runWindow";

export type ChecksBody = Extract<ThreadEntryBody, { kind: "checks" }>;

/** What each check that failed printed, under its name unless the title over it says it. */
export function PrintedByEach({
  checks: { failures },
  titled,
}: {
  checks: ChecksBody;
  titled?: boolean;
}) {
  return failures.map((failure) => (
    <div key={failure.name}>
      {titled ? null : (
        <h3>
          {failure.name} <span>{failureSays(failure)}</span>
        </h3>
      )}
      <pre className="run-output">{printedSays(failure.output)}</pre>
    </div>
  ));
}
