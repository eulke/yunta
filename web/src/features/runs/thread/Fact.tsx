import type { ReactNode } from "react";
import { Sign } from "../../../components/count/Sign";
import type { Mark } from "../../../protocol/generated";

/** Something that happened, in one line. Its words say all of it, so nobody hears its sign: a dash
 *  in muted ink when it is no state of anything. */
export function Fact({ mark, children }: { mark: Mark | null | undefined; children: ReactNode }) {
  return (
    <p className="run-fact">
      <span className="run-mark">
        <Sign of={mark ?? "not_needed"} />
      </span>
      <span>{children}</span>
    </p>
  );
}
