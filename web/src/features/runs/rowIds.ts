// The rows of the thread that a person opens, and the place each has on the page. A row keeps its id
// when a later visit takes it inside its own, so what the person did with it goes with it.

/** The id on the page of an entry of the thread, also of one that another holds. */
export function entryId(entry: string): string {
  return `entry-${entry}`;
}

/** The words of the visits before the one of `entry`, which open the rows it holds. */
export function visitsId(entry: string): string {
  return `${entry}/visits`;
}

/** Whether `row` is something that a person opens inside `entry`, such as a command that ran. */
export function isInside(row: string, entry: string): boolean {
  return row.startsWith(`${entry}/`);
}
