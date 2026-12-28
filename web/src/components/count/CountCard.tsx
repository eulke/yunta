// What a count is made of, for who asks: with a pointer, with the keyboard or with a finger.

import { Tooltip } from "radix-ui";
import { type FocusEvent, type ReactElement, type ReactNode, useEffect, useState } from "react";
import { type CountCard, sentenceOf } from "../../lib/breakdown";
import { Sign } from "./Sign";

/** How long a pointer rests on a count before its card opens, in milliseconds: enough to pass over
 *  it on the way to something else. */
const RESTS_MS = 250;

/** Whether the card is open, when more than a pointer over it says so. */
export interface HeldCard {
  readonly open: boolean;
  readonly onOpenChange: (open: boolean) => void;
}

/**
 * Opens the card under what it wraps, on hover and on focus. Whatever it wraps says the same words
 * in its name, so a screen reader is not told of the card. While `card` is absent nothing opens, and
 * what it wraps keeps its place and the focus when one comes.
 */
export function WithCard({
  card,
  held,
  className = "",
  children,
}: {
  card: CountCard | null | undefined;
  held?: HeldCard | undefined;
  className?: string;
  children: ReactElement;
}) {
  const [asked, setAsked] = useState(false);
  const { open, onOpenChange } = held ?? { open: asked, onOpenChange: setAsked };
  const isGone = card == null;
  useEffect(() => {
    // Nobody asked for the card that comes next.
    if (isGone) onOpenChange(false);
  }, [isGone, onOpenChange]);
  return (
    <Tooltip.Provider delayDuration={RESTS_MS}>
      <Tooltip.Root open={open && !isGone} onOpenChange={(opens) => onOpenChange(opens && !isGone)}>
        <Tooltip.Trigger asChild>{children}</Tooltip.Trigger>
        {card ? (
          <Tooltip.Portal>
            <Tooltip.Content
              className={`count-card ${className}`}
              // What it describes has these words in its name, so a screen reader is told of no card.
              role="presentation"
              side="bottom"
              sideOffset={8}
              collisionPadding={12}
            >
              <div aria-hidden>
                <b>{card.title}</b>
                {card.parts.map(({ mark, said }) => (
                  <span key={said}>
                    <Sign of={mark} plain />
                    {said}
                  </span>
                ))}
              </div>
            </Tooltip.Content>
          </Tooltip.Portal>
        ) : null}
      </Tooltip.Root>
    </Tooltip.Provider>
  );
}

/** What a button needs to open its card on a press, which is how a finger asks. */
export function useCardOnPress() {
  const [open, onOpenChange] = useState(false);
  return {
    held: { open, onOpenChange },
    onClick: (event: { preventDefault(): void }) => {
      // By itself a press closes the card.
      event.preventDefault();
      onOpenChange(true);
    },
  };
}

/** What a control with a count inside needs, to open its card while the keyboard is on the control. A
 *  press closes the card, which would cover what the control shows. */
export function useCardOnFocus() {
  const [open, onOpenChange] = useState(false);
  return {
    held: { open, onOpenChange },
    control: {
      onFocus: ({ currentTarget }: FocusEvent) =>
        onOpenChange(currentTarget.matches(":focus-visible")),
      onBlur: () => onOpenChange(false),
      onClickCapture: () => onOpenChange(false),
    },
  };
}

/** A count that stands by itself: a button whose name is the whole sentence. */
export function CardButton({ card, children }: { card: CountCard; children: ReactNode }) {
  const { held, onClick } = useCardOnPress();
  return (
    <WithCard card={card} held={held}>
      <button type="button" className="count-alone" aria-label={sentenceOf(card)} onClick={onClick}>
        {children}
      </button>
    </WithCard>
  );
}
