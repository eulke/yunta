import { createContext, useContext } from "react";
import type { PlanPlace } from "../../protocol/generated";
import type { Chosen, Evidence } from "./evidence/evidence";
import type { LiveRun } from "./liveRun";
import type { Quoted } from "./runWindow";

/** What the parts of the run's window do to the screen around them. */
export interface RunScreen {
  readonly live: LiveRun;
  /** Opens a piece of evidence beside the thread. Closing it gives the focus back. */
  open(evidence: Evidence, chosen?: Chosen | null): void;
  /** Points at lines, or at an item, of the evidence that is open. */
  choose(chosen: Chosen | null): void;
  /** Puts the person in what the box holds, which comes into sight. */
  goToTheBox(): void;
  /** Takes `place` to the box, which comes into sight. */
  quote(place: Quoted): void;
  openChat(): void;
  /** Takes `place` to the side chat, which opens. */
  askAbout(place: Quoted): void;
  /** Brings an entry of the thread to the reader, and marks it for a moment. */
  goTo(entry: string): void;
  /**
   * Brings a part of a plan's card to the reader, with the focus: the block named `block`, or
   * `place` in it.
   */
  goToPart(entry: string, block: string, place: PlanPlace | null): void;
  /** Opens or closes a row of the thread, or a relay, under the hand of whoever did it. */
  fold(id: string, row: Element, open: boolean): void;
  /** The link of `relay` takes the person elsewhere: the way back comes to where they are. */
  leavesBy(relay: string): void;
}

/** What the person opened or closed, by the id it has for `fold`. */
export const OpenRows = createContext<ReadonlyMap<string, boolean>>(new Map());

/** What stands beside the thread, for a plan's card to light the step that is open. */
export const ShownEvidence = createContext<Evidence | null>(null);

export const RunScreenContext = createContext<RunScreen | null>(null);

export function useRunScreen(): RunScreen {
  const screen = useContext(RunScreenContext);
  if (!screen) throw new Error("a part of the run's window is outside of it");
  return screen;
}
