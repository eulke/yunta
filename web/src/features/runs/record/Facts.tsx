import type { ReactNode } from "react";
import type { RecordFact } from "../recordWords";

/** Names with what stands beside each. */
export function Facts({ facts }: { facts: readonly RecordFact[] }): ReactNode {
  return (
    <dl className="run-facts">
      {facts.map(({ name, value, code }) => (
        <div key={name}>
          <dt>{name}</dt>
          <dd>{code ? <code>{value}</code> : value}</dd>
        </div>
      ))}
    </dl>
  );
}
