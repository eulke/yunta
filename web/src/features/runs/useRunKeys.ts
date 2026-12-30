import { useEffect, useRef } from "react";
import { isShown, isTypingOrDialogOpen } from "../../lib/ui-helpers";
import { writeInTheBox } from "./Box";
import { CONFIRMATION } from "./Confirming";
import type { Evidence } from "./evidence/evidence";
import { closeLeeway } from "./Leeway";
import type { LiveRun } from "./liveRun";
import { nextUnopened, placeBeside, placesOf, unreadPart } from "./places";
import type { RunScreen } from "./runScreen";
import { QUESTION_FIELD } from "./SideChat";

interface Keyed {
  readonly live: LiveRun;
  readonly screen: RunScreen;
  readonly evidence: Evidence | null;
  closeEvidence(): void;
  closeChat(): void;
  closeDraft(): boolean;
}

/**
 * The keys of the window. The ones of a single letter do nothing while a person writes, and none
 * does while they compose a character.
 */
export function useRunKeys(keyed: Keyed): void {
  const now = useRef(keyed);
  now.current = keyed;
  useEffect(() => {
    const press = (event: KeyboardEvent) => {
      if (event.isComposing || event.defaultPrevented) return;
      if (act(event, now.current)) event.preventDefault();
    };
    window.addEventListener("keydown", press);
    return () => window.removeEventListener("keydown", press);
  }, []);
}

/** Does what the key says. `false` when it says nothing here. */
function act(event: KeyboardEvent, keyed: Keyed): boolean {
  const { key, repeat } = event;
  const at = event.target instanceof Element ? event.target : null;
  if (key === "Enter" && (event.metaKey || event.ctrlKey)) {
    if (at?.closest(".run-chat") || !isInTheWindow(at)) return false;
    // A key held down is one press.
    if (!repeat) pressMain(keyed.live);
    return true;
  }
  if (event.metaKey || event.ctrlKey || event.altKey) return false;
  if (key === "Escape") return isInTheWindow(at) && goBack(at, keyed);
  if (isTypingOrDialogOpen(event.target)) return false;
  return letter(key, keyed);
}

/** Whether the key is for the window, and not for a menu or a dialog over it. */
function isInTheWindow(at: Element | null): boolean {
  return at === document.body || Boolean(at?.closest(".run-window"));
}

function pressMain(live: LiveRun): void {
  const foot = document.querySelector(".run-foot");
  // Nobody signs what is under the evidence of a narrow screen.
  if (!isShown(foot)) return;
  const main = foot?.querySelector<HTMLElement>("[data-main='true']");
  // The button has what a press of it does, and why it may not be pressed.
  if (main) main.click();
  else if (live.model.writingBox(Date.now()).kind === "writing") writeInTheBox();
}

/** Escape closes the innermost thing: the one the person is in, else what covers the thread. */
function goBack(
  at: Element | null,
  { live, evidence, closeEvidence, closeChat, closeDraft }: Keyed,
): boolean {
  const { sideChatIsOpen } = live.model;
  if (closeDraft()) return true;
  if (at?.closest(".run-chat") && sideChatIsOpen) closeChat();
  else if (document.getElementById(CONFIRMATION)?.contains(at)) live.act({ kind: "back" });
  else if (!at?.closest(".run-side") && closeLeeway(live)) return true;
  else if (evidence) closeEvidence();
  else if (document.getElementById(CONFIRMATION)) live.act({ kind: "back" });
  else if (sideChatIsOpen) closeChat();
  else return false;
  return true;
}

function letter(key: string, { live, screen, evidence, closeEvidence }: Keyed): boolean {
  const { model } = live;
  const open = (next: Evidence | null) => {
    if (next) screen.open(next);
  };
  switch (key) {
    case "[":
      if (evidence?.kind === "record") closeEvidence();
      else open({ kind: "record", section: "events" });
      return true;
    case "j":
      open(placeBeside(placesOf(model), evidence, 1));
      return true;
    case "k":
      open(placeBeside(placesOf(model), evidence, -1));
      return true;
    case "n": {
      const next = nextUnopened(placesOf(model), evidence);
      const part = next ? null : unreadPart(model);
      if (part) screen.goToPart(part.entry, part.block, null);
      else open(next);
      return true;
    }
    case "c":
      screen.goToTheBox();
      return true;
    case "a": {
      if (!model.sideChatIsOpen) screen.openChat();
      else document.getElementById(QUESTION_FIELD)?.focus({ preventScroll: true });
      return true;
    }
    default:
      return false;
  }
}
