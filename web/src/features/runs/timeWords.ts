// How long something took and when something comes, in the words of the run's window.

/** How long something took, in its two largest units: `14 s`, `1 m 12 s`, `1 h 5 m`. */
export function span(ms: number): string {
  const secs = Math.floor(ms / 1_000);
  const two = (large: number, small: number, unit: string, smaller: string) =>
    small === 0 ? `${large} ${unit}` : `${large} ${unit} ${small} ${smaller}`;
  if (secs < 60) return `${secs} s`;
  const minutes = Math.floor(secs / 60);
  if (minutes < 60) return two(minutes, secs % 60, "m", "s");
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return two(hours, minutes % 60, "h", "m");
  return two(Math.floor(hours / 24), hours % 24, "d", "h");
}

/** `span` in its largest unit alone: `40 s`, `12 m`, `3 h`. */
export function about(ms: number): string {
  const secs = Math.floor(ms / 1_000);
  if (secs < 60) return `${secs} s`;
  if (secs < 3_600) return `${Math.floor(secs / 60)} m`;
  if (secs < 86_400) return `${Math.floor(secs / 3_600)} h`;
  return `${Math.floor(secs / 86_400)} d`;
}

/** When something that is to come comes: `in 3 h`, or `any moment` once its time is past. */
export function due(at: number, now: number): string {
  return at > now ? `in ${about(at - now)}` : "any moment";
}
