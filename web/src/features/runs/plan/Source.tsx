import type { PlanLink } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { useFollow } from "./useFollow";

/** The last line: what its author read and what they could not, which opens all of it. */
export function Source({
  says,
  missed,
  link: { label, to },
}: {
  says: string;
  missed?: string | null | undefined;
  link: PlanLink;
}) {
  const follow = useFollow();
  return (
    <button type="button" className="plan-source" onClick={() => follow(to)}>
      <span>
        <PlainText text={says} />
        {missed ? (
          <>
            {". "}
            <b>
              <PlainText text={missed} />
            </b>
          </>
        ) : null}
      </span>{" "}
      <span>{label}</span>
    </button>
  );
}
