// How many times the run came to a step, beside the name of the step: `↻ 4`. What came of the visits
// is one ask away. Nothing shows while the run did not have to come back.

import { IterationCcw } from "lucide-react";
import { sentenceOf } from "../../lib/breakdown";
import type { VisitsSign } from "../../protocol/generated";
import { CardButton, type HeldCard, WithCard } from "./CountCard";
import "./count.css";

type Sign = VisitsSign | null | undefined;

/** The drawing and the number alone. Whoever places it says the sentence. */
export function VisitsPill({ of }: { of: VisitsSign }) {
  return (
    <span className="visits-pill" aria-hidden>
      <IterationCcw strokeWidth={2.25} />
      {of.total}
    </span>
  );
}

/** Beside a name that stands by itself: a button, so the keyboard and a finger reach the card. */
export function Visits({ sign }: { sign: Sign }) {
  if (!sign) return null;
  return (
    <CardButton card={sign}>
      <VisitsPill of={sign} />
    </CardButton>
  );
}

/** Inside a control, whose name takes the sentence and which opens the card for the keyboard. */
export function VisitsWithin({ sign, held }: { sign: Sign; held: HeldCard }) {
  if (!sign) return null;
  return (
    <>
      <WithCard card={sign} held={held}>
        <span className="visits-within">
          <VisitsPill of={sign} />
        </span>
      </WithCard>
      <span className="sr-only">. {sentenceOf(sign)}.</span>
    </>
  );
}
