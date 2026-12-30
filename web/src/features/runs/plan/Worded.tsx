import type { Worded as Words } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { SIGNS } from "./card";

/** This round changed it. */
export function Changed() {
  return <em className="plan-changed">{SIGNS.changed}</em>;
}

/** A text that may have been another one the round before, which stands struck through before it. */
export function Worded({ worded: { text, was, changed } }: { worded: Words }) {
  return (
    <>
      {was ? (
        <>
          <s>
            <PlainText text={was} />
          </s>{" "}
        </>
      ) : null}
      <PlainText text={text} />
      {changed && !was ? <Changed /> : null}
    </>
  );
}
