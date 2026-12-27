// What the daemon takes as a name, said by a form before a save. `crates/domain/src/id.rs` and
// `crates/domain/src/organizations.rs` are the ones that decide.

const KEBAB_ID = /^[a-z][a-z0-9-]{0,47}$/;
const SLUG = /^[a-z0-9_-]{1,64}$/;
const CONTROL_CHARACTER = /\p{Cc}/u;

/** The name of an input, an output, a bridge or a fact. */
export function isKebabId(text: string): boolean {
  return KEBAB_ID.test(text);
}

/** The id of a workspace, an operation or a rule. Not `isKebabId`: it can start with a digit. */
export function isSlug(text: string): boolean {
  return SLUG.test(text);
}

/** A text of one line that says something, with no space around it. */
export function isOneLine(text: string): boolean {
  return text !== "" && text.trim() === text && !CONTROL_CHARACTER.test(text);
}

/** The bytes `text` takes on the wire, which is what the daemon limits. */
export function byteLength(text: string): number {
  return new TextEncoder().encode(text).length;
}
