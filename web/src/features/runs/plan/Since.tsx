import type { SinceRow } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { useFollow } from "./useFollow";

/** What the round before moved, one line each: a press goes to where it is in the card. */
export function Since({ rows }: { rows: readonly SinceRow[] }) {
  const follow = useFollow();
  return (
    <ul className="plan-since">
      {rows.map(({ what, says, to }) => {
        const line = (
          <>
            <b>{what}</b>{" "}
            <span>
              <PlainText text={says} />
            </span>
          </>
        );
        return (
          <li key={`${what}:${says}`}>
            {to ? (
              <button type="button" onClick={() => follow(to)}>
                {line}
              </button>
            ) : (
              <p>{line}</p>
            )}
          </li>
        );
      })}
    </ul>
  );
}
