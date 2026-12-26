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

/** Whether a person can see `element`. What covers it on a narrow screen takes it out of sight. */
export function isShown(element: Element | null): boolean {
  return element?.checkVisibility?.({ visibilityProperty: true }) ?? true;
}

/** Whether a person asked for less motion, here or in their system. */
export function isMotionReduced(): boolean {
  return (
    document.documentElement.dataset.reducedMotion === "true" ||
    (window.matchMedia?.("(prefers-reduced-motion: reduce)").matches ?? false)
  );
}

/**
 * Copies `text`. `false` when the browser refuses, or has nothing to copy with: a page that is
 * neither on https nor on this machine.
 */
export async function copyText(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    return false;
  }
}
