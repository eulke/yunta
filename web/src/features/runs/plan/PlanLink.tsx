import { Check, Plus } from "lucide-react";
import type { PlanLink as Link, PlanTarget } from "../../../protocol/generated";
import { useRunScreen } from "../runScreen";
import { useOfWindow } from "../useLiveRun";
import { SIGNS, useCardOnScreen } from "./card";
import { useFollow } from "./useFollow";

/** Words that lead somewhere, among other words. `about` is what the row they are in is about. */
export function PlanLink({ link: { label, to }, about }: { link: Link; about: string }) {
  const follow = useFollow();
  if (to.kind === "note") return <NoteLink label={label} to={to} about={about} />;
  return (
    <button type="button" className="plan-link" onClick={() => follow(to)}>
      {label}
    </button>
  );
}

/**
 * Words that go to the box as a note, and come out of it with a second press. Nothing where nobody
 * can take a note.
 */
export function NoteLink({
  label,
  to,
  about,
  adds = false,
}: {
  label: string;
  to: Extract<PlanTarget, { kind: "note" }>;
  /** What it adds or prefers. Several rows have the same label, and who hears it alone needs it. */
  about: string;
  /** It puts something in the plan, which its sign says. */
  adds?: boolean;
}) {
  const { live } = useRunScreen();
  const { document } = useCardOnScreen();
  const follow = useFollow();
  const { part, passage = null } = to.place;
  const stands = useOfWindow(live, (model) => model.noteOn({ part, passage, document }, to.text));
  if (stands === null) return null;
  const Sign = stands === "held" ? Check : adds ? Plus : null;
  const says = stands === "held" ? SIGNS.in_the_box : label;
  return (
    <button
      type="button"
      className="plan-note-link"
      aria-label={`${says}: ${about.replaceAll("`", "")}`}
      onClick={() => follow(to)}
    >
      {Sign ? <Sign aria-hidden /> : null}
      {says}
    </button>
  );
}
