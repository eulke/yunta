// A total and what it is made of. One that fills up says how many are done, `✓ 2/3`, and one that
// stays open says how many there are. Beside either go only its exceptions, `✕ 1 failed`.

import type { ReactNode } from "react";
import {
  type Breakdown,
  type BreakdownPart,
  cardOf,
  doneOf,
  exceptionsOf,
  type Noun,
  partSays,
  totalOf,
} from "../../lib/breakdown";
import { grouped } from "../../lib/words";
import { MARK_WORDS, type Mark } from "../../protocol/generated";
import { useCardOnPress, WithCard } from "./CountCard";
import { Sign } from "./Sign";

/** A sign and what goes with it, in the color of the sign unless `plain`. */
export function Signed({
  mark,
  plain = false,
  className = "",
  children,
  ...heard
}: {
  mark: Mark;
  plain?: boolean;
  className?: string;
  children: ReactNode;
  "aria-hidden"?: boolean;
}) {
  return (
    <span className={`count-signed ${className}`} data-mark={mark} data-toned={!plain} {...heard}>
      <Sign of={mark} plain />
      <span>{children}</span>
    </span>
  );
}

/** A part of a total: `✕ 1 failed`. */
export function Part({
  of,
  plain = false,
}: {
  of: BreakdownPart;
  /** For what is over: nobody has to do anything about it. */
  plain?: boolean;
}) {
  return (
    <Signed mark={of.mark} plain={plain} className="count-part">
      {partSays(of)}
    </Signed>
  );
}

/**
 * A total that fills up: `✓ 2/3  ✕ 1`. The fraction is a button whose name begins with what a person
 * reads on it and goes on with the parts of its card: `2/3 tasks done, 1 failed`.
 */
export function Filled({
  counts,
  noun,
  done = MARK_WORDS.done,
  named = false,
  alone = false,
}: {
  counts: Breakdown;
  noun: Noun;
  /** What the fraction counts, where its things do not end in `done`. */
  done?: string;
  /** Writes the noun, where nothing beside the total has it. */
  named?: boolean;
  /** Leaves out the exceptions, where the fraction already says them. */
  alone?: boolean;
}) {
  const { held, onClick } = useCardOnPress();
  const [full, total] = [doneOf(counts), totalOf(counts)];
  const things = total === 1 ? noun[0] : noun[1];
  const rest = counts.filter(({ mark }) => mark !== "done").map((part) => `, ${partSays(part)}`);
  return (
    <WithCard card={cardOf(counts, noun)} held={held}>
      <span className="count-filled">
        <button
          type="button"
          className="count-signed count-part count-alone"
          data-full={full === total}
          onClick={onClick}
        >
          <Sign of="done" plain={full !== total} />
          <span>
            {grouped(full)}/{grouped(total)}
            {named ? ` ${things}` : null}{" "}
            <span className="sr-only">
              {named ? done : `${things} ${done}`}
              {rest}
            </span>
          </span>
        </button>
        {alone
          ? null
          : exceptionsOf(counts).map(({ mark, count }) => (
              // The name of the fraction has it with its word.
              <Signed key={mark} mark={mark} className="count-part" aria-hidden>
                {grouped(count)}
              </Signed>
            ))}
      </span>
    </WithCard>
  );
}
