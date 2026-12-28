// How a visit is told: the time a run entered a step, a stage or a check. `visits.rs` in
// `crates/domain/src` is the twin that the other screens read.

/** `1st`, `2nd`, `11th`, `22nd`. */
export function ordinal(n: number): string {
  const isTeen = n % 100 >= 11 && n % 100 <= 13;
  const ending = isTeen ? undefined : { 1: "st", 2: "nd", 3: "rd" }[n % 10];
  return `${n}${ending ?? "th"}`;
}

/** `2nd visit`, said after the name of what is visited again. `null` the first time, when it says
 *  nothing. */
export function visitedAgain(visit: number): string | null {
  return visit > 1 ? `${ordinal(visit)} visit` : null;
}

/** `Visited 4 times`, or `Visit 4` while the last one goes on. */
export function visited(total: number, goesOn: boolean): string {
  if (goesOn) return `Visit ${total}`;
  return total === 1 ? "Visited once" : `Visited ${total} times`;
}
