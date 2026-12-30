import { Plus, X } from "lucide-react";
import { useId, useLayoutEffect, useRef } from "react";
import { Button } from "../../components/ui";
import type { LeewayChoice } from "../../protocol/generated";
import type { WrittenCases } from "./written";
import "./outside-plan.css";

/** The cases one option carries: its places, one a line, and how many files. */
export function Cases({
  way: { places, files },
  written,
  disabled = false,
  problem,
  onChange,
}: {
  way: LeewayChoice;
  written: WrittenCases;
  disabled?: boolean;
  /** The id of what says why these are not saved. */
  problem?: string | undefined;
  onChange: (next: WrittenCases) => void;
}) {
  const title = useId();
  const box = useRef<HTMLDivElement>(null);
  /** The line to put the person on once it is painted. */
  const goTo = useRef<number | null>(null);
  useLayoutEffect(() => {
    if (goTo.current === null) return;
    const lines = box.current?.querySelectorAll<HTMLElement>("li input");
    const line = lines?.[goTo.current] ?? box.current?.querySelector<HTMLElement>("[data-add]");
    line?.focus();
    goTo.current = null;
  });
  if (!places && !files) return null;
  // A list that is always there has a line to write in.
  const lines = written.places.length > 0 || places?.opens ? written.places : [""];
  const write = (next: readonly string[]) => onChange({ ...written, places: next });
  const add = () => {
    const blank = lines.findIndex((place) => !place.trim());
    if (blank >= 0) {
      box.current?.querySelectorAll<HTMLElement>("li input")[blank]?.focus();
      return;
    }
    goTo.current = lines.length;
    write([...lines, ""]);
  };
  const invalid = { "aria-invalid": problem !== undefined, "aria-describedby": problem };
  return (
    <div ref={box} className="cases">
      {places && lines.length > 0 ? (
        <>
          <p id={title}>{places.title}</p>
          <ul aria-labelledby={title}>
            {lines.map((place, at) => (
              // biome-ignore lint/suspicious/noArrayIndexKey: a line is its place in the list
              <li key={at}>
                <input
                  {...invalid}
                  type="text"
                  aria-label={`${places.title} ${at + 1}`}
                  placeholder={places.example}
                  spellCheck={false}
                  autoCapitalize="off"
                  autoComplete="off"
                  disabled={disabled}
                  value={place}
                  onChange={({ target }) => write(lines.with(at, target.value))}
                />
                {disabled || (lines.length === 1 && !place && !places.opens) ? null : (
                  <button
                    type="button"
                    aria-label={`${places.remove} ${place.trim() || at + 1}`}
                    onClick={() => {
                      goTo.current = Math.min(at, lines.length - 2);
                      write(lines.toSpliced(at, 1));
                    }}
                  >
                    <X aria-hidden />
                  </button>
                )}
              </li>
            ))}
          </ul>
        </>
      ) : null}
      {places && !disabled ? (
        <Button size="sm" variant={lines.length > 0 ? "secondary" : "ghost"} data-add onClick={add}>
          <Plus aria-hidden />
          {lines.length > 0 ? places.add : places.opens}
        </Button>
      ) : null}
      {files ? (
        <label className="case-files">
          <span>{files.before}</span>
          <input
            {...invalid}
            type="text"
            inputMode="numeric"
            placeholder="–"
            autoComplete="off"
            disabled={disabled}
            value={written.files}
            onChange={({ target }) =>
              onChange({ ...written, files: target.value.replace(/\D/g, "") })
            }
          />
          <span>{files.after}</span>
        </label>
      ) : null}
    </div>
  );
}
