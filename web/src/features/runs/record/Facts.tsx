import type { ReactNode } from "react";
import { Filled } from "../../../components/count/Total";
import type { RecordFact } from "../recordWords";

export function Facts({ facts }: { facts: readonly RecordFact[] }): ReactNode {
  return (
    <dl className="run-facts">
      {facts.map((fact) => (
        <div key={fact.name}>
          <dt>{fact.name}</dt>
          <dd>
            <Value of={fact} />
          </dd>
        </div>
      ))}
    </dl>
  );
}

function Value({ of: fact }: { of: RecordFact }) {
  if ("words" in fact) return fact.words;
  if ("code" in fact) return <code>{fact.code}</code>;
  return <Filled counts={fact.filled} noun={fact.noun} />;
}
