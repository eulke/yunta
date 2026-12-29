import type { Page } from "@playwright/test";

/**
 * What a person could not read whole of what stands in `selector`: a text cut by the box it is in or
 * by the edge of the screen, and two texts one over the other. What scrolls sideways by itself, as a
 * piece of code does, is not cut.
 */
export function unreadable(page: Page, selector: string): Promise<string[]> {
  return page.evaluate((selector) => {
    /** How much of a text may stand outside its box or over another, for the round of a pixel. */
    const SLACK = 1.5;
    const root = document.querySelector(selector);
    if (!root) return [`nothing is \`${selector}\``];
    type Box = { left: number; right: number; top: number; bottom: number };
    const said: { words: string; boxes: Box[]; stays: Element | null }[] = [];
    const wrong = new Set<string>();

    interface Limits {
      /** The part of the screen that shows it. */
      limit: Box;
      /** A person can move what is in it to read the rest. */
      moves: boolean;
      hidden: boolean;
      /** What stays in sight while the rest passes under it, when it is in one. */
      stays: Element | null;
    }
    const limitsOf = (element: Element): Limits => {
      const limit = { left: 0, right: window.innerWidth, top: -Infinity, bottom: Infinity };
      let moves = false;
      let hidden = false;
      let stays: Element | null = null;
      for (let at: Element | null = element; at; at = at.parentElement) {
        const style = getComputedStyle(at);
        const box = at.getBoundingClientRect();
        // What is there only for who cannot see the page is a pixel wide.
        if (style.position === "absolute" && box.width <= 1 && box.height <= 1) hidden = true;
        if (style.visibility === "hidden" || style.opacity === "0") hidden = true;
        if (style.position === "sticky") stays ??= at;
        if (/auto|scroll/.test(style.overflowX) && at.scrollWidth > at.clientWidth) moves = true;
        if (/hidden|clip/.test(style.overflowX)) {
          limit.left = Math.max(limit.left, box.left);
          limit.right = Math.min(limit.right, box.right);
        }
        if (/hidden|clip/.test(style.overflowY)) {
          limit.top = Math.max(limit.top, box.top);
          limit.bottom = Math.min(limit.bottom, box.bottom);
        }
      }
      return { limit, moves, hidden, stays };
    };

    const walk = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
    for (let node = walk.nextNode(); node; node = walk.nextNode()) {
      const words = node.textContent?.trim() ?? "";
      const element = node.parentElement;
      if (!words || !element) continue;
      const range = document.createRange();
      range.selectNodeContents(node);
      const boxes = [...range.getClientRects()].filter(
        ({ width, height }) => width > 0 && height > 0,
      );
      const { limit, moves, hidden, stays } = limitsOf(element);
      if (boxes.length === 0 || hidden || moves) continue;
      for (const { left, right, top, bottom } of boxes) {
        // A line is taller than its letters, so half of what is over them may be cut.
        const air = (bottom - top) / 4;
        if (left < limit.left - SLACK || right > limit.right + SLACK) wrong.add(`cut: ${words}`);
        if (top < limit.top - air || bottom > limit.bottom + air) wrong.add(`cut: ${words}`);
      }
      said.push({ words, boxes, stays });
    }
    for (const [at, one] of said.entries()) {
      for (const other of said.slice(at + 1)) {
        if (one.stays !== other.stays) continue;
        const over = one.boxes.some((a) =>
          other.boxes.some((b) => {
            const wide = Math.min(a.right, b.right) - Math.max(a.left, b.left);
            const tall = Math.min(a.bottom, b.bottom) - Math.max(a.top, b.top);
            // Two lines that touch share the air between them, not a letter.
            const air = Math.min(a.bottom - a.top, b.bottom - b.top) / 3;
            return wide > SLACK && tall > air;
          }),
        );
        if (over) wrong.add(`one over the other: ${one.words} | ${other.words}`);
      }
    }
    return [...wrong];
  }, selector);
}

/**
 * What of `selector` is drawn with a background, has no words in it, and leaves nothing to see with
 * the colors of the system, which take every background off. The browser does not say so of a style
 * it is asked about, so this looks at the dots. A cell of a table is no drawing: its row and its
 * column say what it is.
 */
export async function lostToSystemColors(page: Page, selector: string): Promise<string[]> {
  const card = page.locator(selector);
  const drawn = await card.evaluateHandle((card) =>
    [...card.querySelectorAll("*:not(svg, svg *, td, th)")].filter((element) => {
      const { backgroundColor, backgroundImage } = getComputedStyle(element);
      const { width, height } = element.getBoundingClientRect();
      const isPainted = backgroundColor !== "rgba(0, 0, 0, 0)" || backgroundImage !== "none";
      const isEmpty = !element.textContent?.trim() && !element.querySelector("svg, img");
      return isPainted && isEmpty && width * height > 0;
    }),
  );
  const { width, height } = page.viewportSize() ?? { width: 1440, height: 900 };
  const tall = (await card.boundingBox())?.height ?? 0;
  // The browser draws what does not fit on the page again, without the colors of the system.
  await page.setViewportSize({ width, height: height + Math.ceil(tall) });
  await page.emulateMedia({ forcedColors: "active" });
  const picture = (await card.screenshot({ animations: "disabled", scale: "css" })).toString(
    "base64",
  );
  const lost = await card.evaluate(
    async (card, { drawn, picture }) => {
      const bytes = Uint8Array.from(atob(picture), (byte) => byte.charCodeAt(0));
      const image = await createImageBitmap(new Blob([bytes]));
      const paper = new OffscreenCanvas(image.width, image.height).getContext("2d");
      if (!paper) return ["nothing can be read of the picture"];
      paper.drawImage(image, 0, 0);
      const corner = card.getBoundingClientRect();
      const scale = image.width / corner.width;
      const isOneColor = (element: Element): boolean => {
        const { left, top, width, height } = element.getBoundingClientRect();
        // One point more on each side has what is around it, so one color alone is nothing drawn.
        const { data } = paper.getImageData(
          Math.floor((left - corner.left - 1) * scale),
          Math.floor((top - corner.top - 1) * scale),
          Math.ceil((width + 2) * scale),
          Math.ceil((height + 2) * scale),
        );
        const dots = new Uint32Array(data.buffer);
        return dots.every((dot) => dot === dots[0]);
      };
      return drawn.filter(isOneColor).map((element) => {
        const mark = element.getAttribute("data-mark") ?? "";
        return `${element.parentElement?.className} > ${element.localName}.${element.className} ${mark}`;
      });
    },
    { drawn, picture },
  );
  await page.emulateMedia({ forcedColors: null });
  await page.setViewportSize({ width, height });
  return lost;
}
