import { useSyncExternalStore } from "react";

/** The width under which a screen lays out for a hand: what opens rises from the bottom edge. */
const NARROW = "(width < 560px)";

function subscribe(paint: () => void): () => void {
  const query = window.matchMedia?.(NARROW);
  query?.addEventListener("change", paint);
  return () => query?.removeEventListener("change", paint);
}

export function useNarrowScreen(): boolean {
  return useSyncExternalStore(subscribe, () => window.matchMedia?.(NARROW).matches ?? false);
}
