import type { FactTone } from "../../../protocol/generated";
import { Mark } from "./Mark";

/** Something that happened, in one line. `name` is the part of it that names what it is about. */
export function Fact({ text, tone, name }: { text: string; tone: FactTone; name?: string }) {
  const rest = name && text.startsWith(name) ? text.slice(name.length) : null;
  return (
    <p className="run-fact">
      <Mark state={tone} />
      {rest === null ? (
        <span>{text}</span>
      ) : (
        <span>
          <b>{name}</b>
          {rest}
        </span>
      )}
    </p>
  );
}
