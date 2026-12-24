// What every suite that renders a screen needs to stand in for: the width of the screen, and the
// turns a render takes to settle. For tests alone.

import { act } from "@testing-library/react";
import { vi } from "vitest";

/** Turns of the event loop a step waits for: the screen's queries, renders and effects chain. */
const SETTLE_TURNS = 12;

export async function settle() {
  for (let turn = 0; turn < SETTLE_TURNS; turn += 1) {
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
  }
}

/** Shows the app on a screen `width` pixels wide, or on one no query matches when it names none. */
export function onScreenOf(width: number) {
  vi.stubGlobal("matchMedia", (query: string) => {
    const [, below] = /width < (\d+)px/.exec(query) ?? [];
    return {
      matches: below !== undefined && width < Number(below),
      media: query,
      addEventListener: () => {},
      removeEventListener: () => {},
    };
  });
}
