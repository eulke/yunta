import { useId, useState } from "react";
import { UsageBar } from "../../components/UsageMeter";
import { useRunScreen } from "./runScreen";
import type { AmountField, Granted } from "./runWindow";

const ANOTHER = "Another amount";

/**
 * The amount that raises a limit: the ones to tap, which sign nothing, and a text for another one.
 * What is tapped stays out of the text, which a person finds empty to write in.
 */
export function AmountToAdd({
  field: { label, text, choices, granted },
  example,
}: {
  field: AmountField;
  /** How an amount is written, where there is none to tap. */
  example: string;
}) {
  const { live } = useRunScreen();
  const id = useId();
  // While a person writes, an amount to tap can be on the way to theirs: `$2` before `$25`.
  const [writes, setWrites] = useState(false);
  const set = (amount: string) => live.act({ kind: "set_amount", amount });
  const write = (amount: string) => {
    setWrites(true);
    set(amount);
  };
  if (choices.length === 0) {
    return (
      <div className="run-amount">
        <label htmlFor={id}>{label}</label>
        <input
          id={id}
          type="text"
          autoComplete="off"
          placeholder={example}
          value={text}
          onChange={({ target }) => set(target.value)}
        />
      </div>
    );
  }
  const isTapped = !writes && choices.some(({ chosen }) => chosen);
  return (
    <>
      <GrantedLimit granted={granted} />
      <div className="run-amount">
        <span id={id}>{label}</span>
        <div role="radiogroup" aria-labelledby={id} className="run-values">
          {choices.map(({ amount, chosen }) => (
            <label key={amount}>
              <input
                type="radio"
                name={`${id}-amount`}
                checked={chosen}
                onChange={() => {
                  setWrites(false);
                  set(amount);
                }}
              />
              <span>{amount}</span>
            </label>
          ))}
        </div>
        <input
          type="text"
          autoComplete="off"
          aria-label={ANOTHER}
          placeholder={ANOTHER}
          value={isTapped ? "" : text}
          onChange={({ target }) => write(target.value)}
          onBlur={() => setWrites(false)}
        />
      </div>
    </>
  );
}

/** Where a grant leaves the limit. It takes the same room while the daemon has not said it. */
export function GrantedLimit({ granted }: { granted: Granted | null }) {
  // No meter shows a limit of every session, and then there is no bar to wait for.
  const [hasBar, setHasBar] = useState(true);
  if (granted && (granted.meter !== null) !== hasBar) setHasBar(granted.meter !== null);
  return (
    <div className="run-granted" data-bar={hasBar}>
      <UsageBar of={granted?.meter} was={granted?.was} size="block" name="Used after it" />
      <p className="run-line" aria-live="polite">
        {granted?.line}
      </p>
    </div>
  );
}
