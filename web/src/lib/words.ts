// A count as a person reads it. `counted` in `crates/domain/src/breakdown.rs` is the twin that the
// other screens read.

/** `1 file`, `1,200 files`. Every count a person reads goes through here, so none says `1 files`. */
export function counted(count: number, one: string, many: string): string {
  return `${grouped(count)} ${count === 1 ? one : many}`;
}

/** A count with its thousands apart: `1,234`. */
export function grouped(count: number): string {
  return count.toLocaleString("en-US");
}
