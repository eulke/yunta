import { type ReactNode, useId, useRef } from "react";
import "./outside-plan.css";

export interface Way<Key extends string = string> {
  readonly key: Key;
  readonly name: string;
  readonly says: string;
  readonly tag?: string | null | undefined;
  readonly picked: boolean;
  /** Why nobody can pick it here. */
  readonly blocked?: string | null | undefined;
  /** What it opens under it. */
  readonly more?: ReactNode;
}

/**
 * How far a run can go by itself: one group, of which one is picked. The arrows pick as they walk,
 * as in any group of the browser. One nobody can pick is walked too, so that whoever cannot see it
 * grey hears why, and whoever is on it reads it.
 */
export function Ways<Key extends string>({
  labelledBy,
  ways,
  onPick,
}: {
  labelledBy: string;
  ways: readonly Way<Key>[];
  onPick: (key: Key, byPointer: boolean) => void;
}) {
  const id = useId();
  const byPointer = useRef(false);
  return (
    <div
      role="radiogroup"
      aria-labelledby={labelledBy}
      className="ways"
      onPointerDown={() => {
        byPointer.current = true;
      }}
      onKeyDown={() => {
        byPointer.current = false;
      }}
    >
      {ways.map(({ key, name, says, tag, picked, blocked, more }) => {
        const at = `${id}-${key}`;
        return (
          <div key={key} className="way" data-picked={picked} data-blocked={Boolean(blocked)}>
            <label title={blocked ?? undefined}>
              <input
                type="radio"
                name={id}
                value={key}
                checked={picked}
                aria-disabled={Boolean(blocked)}
                aria-labelledby={`${at}-name`}
                aria-describedby={`${at}-says`}
                onChange={({ currentTarget }) => {
                  // Safari does not put a person on what they click.
                  if (blocked) currentTarget.focus({ preventScroll: true });
                  else onPick(key, byPointer.current);
                  byPointer.current = false;
                }}
              />
              <span>
                <b id={`${at}-name`}>{name}</b>
                <span id={`${at}-says`}>
                  {tag ? <em>{tag}</em> : null}
                  <small>{says}</small>
                  {blocked ? <small className="way-why">{blocked}</small> : null}
                </span>
              </span>
            </label>
            {more}
          </div>
        );
      })}
    </div>
  );
}
