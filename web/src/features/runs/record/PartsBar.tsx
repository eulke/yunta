import { type KeyboardEvent, useEffect, useState } from "react";
import type { Bar } from "../usageWords";

const KEYS: Readonly<Record<string, (at: number, count: number) => number>> = {
  ArrowRight: (at, count) => Math.min(at + 1, count - 1),
  ArrowLeft: (at) => Math.max(at - 1, 0),
  Home: () => 0,
  End: (_, count) => count - 1,
};

/**
 * An amount as a length, in its parts. Tab comes to the bar once and the arrows walk its parts: each
 * says what it is to who points at it, and to who is on it.
 *
 * Not a meter: its full length is what everything of the run came to, and no limit.
 */
export function PartsBar({ of: { parts, of, reader }, name }: { of: Bar; name: string }) {
  const [entry, setEntry] = useState(0);
  const [told, setTold] = useState<number | null>(null);
  useCloseByEscape(told !== null, setTold);
  const share = (amount: number) => (100 * amount) / of;
  const walk = (event: KeyboardEvent<HTMLElement>) => {
    const to = KEYS[event.key]?.(entry, parts.length);
    const part = to === undefined ? null : event.currentTarget.children[to];
    if (!(part instanceof HTMLElement)) return;
    event.preventDefault();
    part.focus({ preventScroll: true });
  };
  const leaves = (index: number) => setTold((shown) => (shown === index ? null : shown));
  const middle = (index: number) =>
    share(parts.slice(0, index).reduce((sum, { amount }) => sum + amount, 0)) +
    share(parts[index]?.amount ?? 0) / 2;
  if (parts.length === 0) return <span className="sr-only">{reader}</span>;
  return (
    // biome-ignore lint/a11y/useSemanticElements: a fieldset groups controls, and these are parts of a picture
    <span role="group" aria-label={`${name}: ${reader}`} className="parts-bar" onKeyDown={walk}>
      {parts.map(({ kind, amount, says }, index) => (
        <span
          key={says}
          role="img"
          aria-label={says}
          tabIndex={index === Math.min(entry, parts.length - 1) ? 0 : -1}
          data-kind={kind ?? undefined}
          style={{ flexBasis: `${share(amount).toFixed(2)}%` }}
          onFocus={() => {
            setEntry(index);
            setTold(index);
          }}
          onBlur={() => leaves(index)}
          onPointerEnter={() => setTold(index)}
          onPointerLeave={() => leaves(index)}
        />
      ))}
      {told !== null && parts[told] ? (
        <PartSays at={middle(told)}>{parts[told].says}</PartSays>
      ) : null}
    </span>
  );
}

/** The words of a part over its middle, and never past an end of the bar. */
function PartSays({ at, children }: { at: number; children: string }) {
  const place = `${at.toFixed(2)}%`;
  return (
    <span aria-hidden="true" className="part-says" style={{ left: place, translate: `-${place}` }}>
      {children}
    </span>
  );
}

/** Escape takes the words away first, and closes the evidence when none shows. */
function useCloseByEscape(shows: boolean, setTold: (told: null) => void): void {
  useEffect(() => {
    if (!shows) return;
    const press = (event: globalThis.KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      event.stopImmediatePropagation();
      setTold(null);
    };
    window.addEventListener("keydown", press, { capture: true });
    return () => window.removeEventListener("keydown", press, { capture: true });
  }, [shows, setTold]);
}
