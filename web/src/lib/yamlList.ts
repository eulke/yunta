/** What YAML reads as something else than text. */
const WORDS = /^(true|false|null|yes|no|on|off|y|n)$/i;
const BARE = /^\.?[a-z_][\w./*-]*$/i;

/** A flow list for a workflow edit. A name like `false` must stay a string. */
export function yamlList(names: readonly string[]): string {
  const text = (name: string) =>
    BARE.test(name) && !WORDS.test(name) ? name : JSON.stringify(name);
  return `[${names.map(text).join(", ")}]`;
}
