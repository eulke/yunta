import { ArrowRight } from "lucide-react";
import { PlainText } from "../../PlainText";

/** Words of a screen that change, as they are and as they will be. */
export function Words({ was, now }: { was: string; now: string }) {
  return (
    <div className="plan-words">
      <s>
        <PlainText text={was} />
      </s>
      <ArrowRight aria-hidden />{" "}
      <b>
        <PlainText text={now} />
      </b>
    </div>
  );
}
