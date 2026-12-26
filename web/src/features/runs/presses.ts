import type { KeyboardEvent } from "react";

/**
 * Pressing a button of the box leaves the focus in its text: on a phone the keyboard would close
 * under the finger, move the button, and the press would end on nothing.
 */
export function keepFocus(event: { preventDefault(): void }): void {
  event.preventDefault();
}

/** A key held down is one press, or it would sign what it just opened. */
export function oncePerPress(event: KeyboardEvent): void {
  if (event.repeat && (event.key === "Enter" || event.key === " ")) event.preventDefault();
}
