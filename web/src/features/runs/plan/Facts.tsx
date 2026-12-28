import type { PlanFact } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { UndoSign } from "./UndoSign";
import { useFollow } from "./useFollow";
import { Changed } from "./Worded";

/** What it takes, what it costs, what it touches and how far it goes back. */
export function Facts({ facts }: { facts: readonly PlanFact[] }) {
  const follow = useFollow();
  return (
    <dl className="plan-facts">
      {facts.map(({ name, value, small, undo, changed, evidence }) => (
        <div key={name}>
          <dt>
            {undo ? <UndoSign undo={undo} /> : null}
            {name}
            {changed ? <Changed /> : null}
          </dt>
          <dd>
            {evidence ? (
              <button
                type="button"
                // Who hears it alone needs what it is the value of.
                aria-label={`${name}: ${value.replaceAll("`", "")}`}
                onClick={() => follow({ kind: "evidence", evidence })}
              >
                <PlainText text={value} />
              </button>
            ) : (
              <b>
                <PlainText text={value} />
              </b>
            )}{" "}
            {small ? (
              <small>
                <PlainText text={small} />
              </small>
            ) : null}
          </dd>
        </div>
      ))}
    </dl>
  );
}
