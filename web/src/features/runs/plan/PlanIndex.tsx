import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { PlanBlock } from "../../../protocol/generated";
import { useRunScreen } from "../runScreen";
import { blockId } from "./card";
import { useMoreAside } from "./useMoreAside";

/** How far under the header a block counts as the one that is read, in pixels: a line of text. */
const A_LINE = 24;

/** What a person moves the thread with: the wheel, a finger, its scroll bar and these keys. */
const BY_HAND = ["wheel", "touchmove", "pointerdown", "keydown"] as const;
const KEYS: ReadonlySet<string> = new Set([
  "ArrowUp",
  "ArrowDown",
  "PageUp",
  "PageDown",
  "Home",
  "End",
]);

/** The names of the parts of a card, with the one a person is reading marked. */
export function PlanIndex({
  entry,
  title,
  blocks,
}: {
  entry: string;
  title: string;
  blocks: readonly PlanBlock[];
}) {
  const { goToPart } = useRunScreen();
  const nav = useRef<HTMLElement>(null);
  const names = blocks.flatMap(({ id, index }) => (index ? [{ id, name: index }] : []));
  const ids = names.map(({ id }) => id).join();
  const [read, setRead] = useState<string | null>(names[0]?.id ?? null);
  /**
   * The part the person asked for, which may be too near the end of the thread to reach the top. It
   * counts until they move the thread by hand.
   */
  const asked = useRef<string | null>(null);

  const look = useCallback(() => {
    const pane = nav.current?.closest(".run-scroll");
    const header = nav.current?.closest("header");
    if (!pane || !header) return;
    const { bottom } = pane.getBoundingClientRect();
    const line = header.getBoundingClientRect().bottom + A_LINE;
    const parts = ids.split(",").flatMap((id) => {
      const top = document.getElementById(blockId(entry, id))?.getBoundingClientRect().top;
      return top === undefined ? [] : [{ id, top }];
    });
    const isAtTheEnd = pane.scrollHeight - pane.scrollTop - pane.clientHeight < 2;
    const wanted = parts.find(({ id }) => id === asked.current);
    const at =
      isAtTheEnd && wanted && wanted.top >= line && wanted.top < bottom
        ? wanted
        : parts.findLast(({ top }) => top <= line);
    setRead(at?.id ?? parts[0]?.id ?? null);
  }, [entry, ids]);

  useEffect(() => {
    const pane = nav.current?.closest(".run-scroll");
    if (!pane) return;
    const moves = (event: Event) => {
      if (event instanceof KeyboardEvent && !KEYS.has(event.key)) return;
      // A press on the bar is on the pane itself. Any other one is on something in it.
      if (event.type === "pointerdown" && event.target !== pane) return;
      asked.current = null;
    };
    look();
    pane.addEventListener("scroll", look, { passive: true });
    for (const hand of BY_HAND) pane.addEventListener(hand, moves, { passive: true });
    return () => {
      pane.removeEventListener("scroll", look);
      for (const hand of BY_HAND) pane.removeEventListener(hand, moves);
    };
  }, [look]);

  useMoreAside(nav, ids);

  // The marked name stays in sight in a row with more names than room.
  // biome-ignore lint/correctness/useExhaustiveDependencies: another name marked is what moves it
  useLayoutEffect(() => {
    const row = nav.current;
    const name = row?.querySelector<HTMLElement>("[aria-current]");
    if (!row || !name) return;
    const start = name.offsetLeft;
    // The end of the row fades out.
    const inSight = row.scrollLeft + row.clientWidth - A_LINE;
    const isWhole = start >= row.scrollLeft && start + name.offsetWidth <= inSight;
    if (!isWhole) row.scrollLeft = Math.max(0, start - A_LINE);
  }, [read]);

  if (names.length === 0) return null;
  return (
    <nav ref={nav} className="plan-index" aria-label={title}>
      {names.map(({ id, name }) => (
        <button
          key={id}
          type="button"
          aria-current={id === read ? "true" : undefined}
          onClick={() => {
            asked.current = id;
            goToPart(entry, id, null);
          }}
        >
          {name}
        </button>
      ))}
    </nav>
  );
}
