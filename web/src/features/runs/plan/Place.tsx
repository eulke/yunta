import { MessageCircleQuestion, Quote } from "lucide-react";
import type { KeyboardEvent, ReactNode } from "react";
import type { PlanPlace, StepRef } from "../../../protocol/generated";
import { useRunScreen } from "../runScreen";
import type { Quoted } from "../runWindow";
import { useOfWindow } from "../useLiveRun";
import { aboutSteps, placeKey, useCardOnScreen } from "./card";

/** A part of the card a person can write on: they point at it, or bring the keyboard to it. */
export function Place({
  place,
  words,
  steps = [],
  className = "",
  children,
}: {
  place: PlanPlace;
  /** What it says, which a note on it quotes. */
  words: string;
  steps?: readonly StepRef[];
  className?: string;
  children: ReactNode;
}) {
  return (
    <div
      className={`plan-place ${className}`.trim()}
      data-place={placeKey(place)}
      data-steps={aboutSteps(steps)}
    >
      {children}
      <PlaceActs place={place} words={words} />
    </div>
  );
}

/**
 * What a person does with a place: takes it to the box, or asks about it. The tab key stops once at
 * each place, and an arrow goes from one act to the other.
 */
export function PlaceActs({ place: { part, passage = null }, words }: PlaceProps) {
  const { live, quote, askAbout } = useRunScreen();
  const { document } = useCardOnScreen();
  const says = useOfWindow(live, (model) => model.quoteWords({ part, passage, document }));
  const place = (acts: Element): Quoted => ({
    part,
    passage,
    document,
    removed: false,
    words: selectedIn(acts.closest("[data-place]")) ?? words,
  });
  return (
    <div
      role="toolbar"
      aria-label={words}
      className="plan-acts"
      onKeyDown={goBeside}
      // The words a person selected stay selected while they press.
      onMouseDown={(event) => event.preventDefault()}
    >
      {says ? (
        <button
          type="button"
          title={says}
          aria-label={says}
          onClick={({ currentTarget }) => quote(place(currentTarget))}
        >
          <Quote aria-hidden />
        </button>
      ) : null}
      <button
        type="button"
        title="Ask about this"
        aria-label="Ask about this"
        tabIndex={says ? -1 : 0}
        onClick={({ currentTarget }) => askAbout(place(currentTarget))}
      >
        <MessageCircleQuestion aria-hidden />
      </button>
    </div>
  );
}

interface PlaceProps {
  readonly place: PlanPlace;
  readonly words: string;
}

function goBeside(event: KeyboardEvent<HTMLElement>): void {
  const step = event.key === "ArrowRight" ? 1 : event.key === "ArrowLeft" ? -1 : 0;
  const acts = [...event.currentTarget.children];
  const next = acts[acts.indexOf(event.target as Element) + step];
  if (step === 0 || !(next instanceof HTMLElement)) return;
  event.preventDefault();
  next.focus();
}

/** The words of `place` a person selected. `null` when they selected none of it. */
function selectedIn(place: Element | null): string | null {
  const selection = document.getSelection();
  if (!place || !selection || selection.isCollapsed) return null;
  if (!place.contains(selection.anchorNode) || !place.contains(selection.focusNode)) return null;
  return selection.toString().trim() || null;
}
