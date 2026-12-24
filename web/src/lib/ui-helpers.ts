import type { SemanticTone } from "../components/ui";
import type { RunStatus } from "../protocol/generated";

/** Minimum hold time (ms) before Step 2 confirmation buttons arm. */
export const CONFIRM_ARM_DELAY_MS = 400;

/**
 * Returns true when keyboard focus is inside a text input/editable control or
 * when a modal dialog/drawer is currently open so background single-key shortcuts stay quiet.
 */
export function isTypingOrDialogOpen(target: EventTarget | null): boolean {
  if (typeof document !== "undefined" && document.querySelector('[role="dialog"]')) {
    return true;
  }
  if (!(target instanceof HTMLElement)) {
    return false;
  }
  const tag = target.tagName;
  return tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || target.isContentEditable;
}

export function runStatusTone(status: RunStatus): SemanticTone {
  switch (status) {
    case "waiting":
      return "warning";
    case "running":
      return "info";
    case "stopped":
      return "danger";
    case "finished":
      return "success";
    case "closed":
      return "neutral";
  }
}

/** Whether a person asked for less motion, here or in their system. */
export function isMotionReduced(): boolean {
  return (
    document.documentElement.dataset.reducedMotion === "true" ||
    (window.matchMedia?.("(prefers-reduced-motion: reduce)").matches ?? false)
  );
}
