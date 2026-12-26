// The small words every page and screen writes the same way: counts, lists, sentences and how
// long ago something was. `crates/render/src/words.rs` is the twin the terminal and the desktop
// read.

const MINUTE_MS = 60 * 1000;
export const HOUR_MS = 60 * MINUTE_MS;
const DAY_MS = 24 * HOUR_MS;

/**
 * How long before `now` the moment `then` was: `just now`, `2 min ago`, `2 hours ago`,
 * `yesterday`, `3 days ago`. One the clocks put after `now` is now.
 */
export function timeAgo(then: number, now: number): string {
  const passed = now - then;
  if (passed < MINUTE_MS) {
    return "just now";
  }
  if (passed < HOUR_MS) {
    return `${Math.floor(passed / MINUTE_MS)} min ago`;
  }
  if (passed < DAY_MS) {
    const hours = Math.floor(passed / HOUR_MS);
    return hours === 1 ? "1 hour ago" : `${hours} hours ago`;
  }
  const days = Math.floor(passed / DAY_MS);
  return days === 1 ? "yesterday" : `${days} days ago`;
}

/** `1 file`, `1,200 files`. */
export function counted(count: number, one: string, many: string): string {
  return `${grouped(count)} ${count === 1 ? one : many}`;
}

/** A count with its thousands apart: `1,234`. */
export function grouped(count: number): string {
  return count.toLocaleString("en-US");
}

/** `a`, `a and b`, `a, b and c`. */
export function listed(names: ReadonlyArray<string>): string {
  return names.length < 2 ? names.join("") : `${names.slice(0, -1).join(", ")} and ${names.at(-1)}`;
}

/**
 * `text` with a capital first. One that opens with a name of the code keeps its case, which is
 * part of the name.
 */
export function capital(text: string): string {
  const [word = ""] = text.trimStart().split(/\s/);
  if (/[_./:]/.test(word.replace(/[:.]+$/, ""))) {
    return text;
  }
  const [first = "", ...rest] = text;
  return first.toUpperCase() + rest.join("");
}

/** The engine's words as a sentence: a capital to open it and a period to close it. */
export function sentence(words: string): string {
  const opened = capital(words.trim());
  return opened === "" || /[.!?]$/.test(opened) ? opened : `${opened}.`;
}
