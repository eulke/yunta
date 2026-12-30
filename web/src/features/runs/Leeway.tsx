import { ChevronDown } from "lucide-react";
import { useId, useLayoutEffect, useRef } from "react";
import { isShown } from "../../lib/ui-helpers";
import type { HowFar } from "../../protocol/generated";
import { Ways } from "../outside-plan/Ways";
import type { LiveRun } from "./liveRun";
import { keepFocus } from "./presses";
import { useRunScreen } from "./runScreen";
import type { LeewayField } from "./runWindow";

/** The words that open the ways a run can go, and what they open. */
const OPENS = "run-leeway-opens";
const WAYS = "run-leeway-ways";

/** Opens the ways or closes them, with the person on the words that did it. */
function show(live: LiveRun, open: boolean, byPointer = false): void {
  live.act({ kind: "leeway", act: { kind: "show", open } });
  // A person with a pointer sees where they are without the ring that keys need.
  const ring = byPointer ? { focusVisible: false } : {};
  document.getElementById(OPENS)?.focus({ preventScroll: true, ...ring });
}

/** Closes the ways a run can go. `false` when none is in sight. */
export function closeLeeway(live: LiveRun): boolean {
  const box = live.model.writingBox(Date.now());
  const isOpen = box.kind === "writing" && Boolean(box.leeway?.options);
  if (!isOpen || !isShown(document.getElementById(OPENS))) return false;
  show(live, false);
  return true;
}

/** How far the run goes by itself after the yes, whose words open the other ways. */
export function LeewayLine({ line, open }: { line: HowFar; open: boolean }) {
  const { live } = useRunScreen();
  const id = useId();
  const { before, opens, after, only_here: onlyHere } = line;
  // The sign goes with the last word, or a line could start with it.
  const last = opens.lastIndexOf(" ") + 1;
  return (
    <p id={id} className="run-leeway">
      {before}
      {/* biome-ignore lint/a11y/useSemanticElements: a button does not break over two lines */}
      <span
        id={OPENS}
        role="button"
        tabIndex={0}
        aria-expanded={open}
        aria-controls={open ? WAYS : undefined}
        aria-describedby={id}
        onMouseDown={keepFocus}
        onClick={({ detail }) => show(live, !open, detail > 0)}
        onKeyDown={(event) => {
          const { key, repeat, metaKey, ctrlKey } = event;
          if ((key !== "Enter" && key !== " ") || metaKey || ctrlKey) return;
          event.preventDefault();
          if (!repeat) show(live, !open);
        }}
      >
        <span>
          {opens.slice(0, last)}
          <span>
            {opens.slice(last)}
            <ChevronDown aria-hidden className="run-chevron" />
          </span>
        </span>
      </span>
      {after}
      {onlyHere}
    </p>
  );
}

/** The ways the run can go for this plan alone. A pick with the pointer closes them. */
export function LeewayWays({ options }: { options: NonNullable<LeewayField["options"]> }) {
  const { live } = useRunScreen();
  const title = useId();
  const box = useRef<HTMLDivElement>(null);
  // They open under what the box asks, which can be under the edge of what scrolls.
  useLayoutEffect(() => {
    box.current?.scrollIntoView?.({ block: "nearest" });
  }, []);
  return (
    <div ref={box} id={WAYS} className="run-ways">
      <p id={title}>{options.title}</p>
      <Ways
        labelledBy={title}
        ways={options.rows.map(({ choice, ...row }) => ({ ...row, key: choice }))}
        onPick={(choice, byPointer) => {
          live.act({ kind: "leeway", act: { kind: "pick", choice } });
          if (byPointer) show(live, false, true);
        }}
      />
    </div>
  );
}
