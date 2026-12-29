import type { LeewayChoice, OutsidePlan } from "../../protocol/generated";

/** The cases of an option as a person has them on screen: a line can be blank, a count missing. */
export interface WrittenCases {
  readonly places: readonly string[];
  readonly files: string;
}

/** The option a person is on, with its cases. Not a value until `valueFrom` finds one in it. */
export interface WrittenWay extends WrittenCases {
  readonly key: string;
}

const isMap = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value);

/** The option `value` picks: its name when it is one word, else the one whose cases it holds. */
export function wayOf(options: readonly LeewayChoice[], value: unknown): LeewayChoice | undefined {
  if (!isMap(value)) return options.find(({ key }) => key === value);
  return options.find(({ places, files }) =>
    [places?.key, files?.key].some((key) => key !== undefined && Object.hasOwn(value, key)),
  );
}

/** The cases `value` holds for `way`, and none when it picks another one. */
export function casesOf({ places, files }: LeewayChoice, value: unknown): WrittenCases {
  const held = isMap(value) ? value : {};
  const named = places ? held[places.key] : undefined;
  const count = files ? held[files.key] : undefined;
  return {
    places: Array.isArray(named) ? named.map(String) : [],
    files: count === undefined ? "" : String(count),
  };
}

/** What `written` says for `way`. `undefined` while it lacks the case it needs. */
export function valueFrom(way: LeewayChoice, written: WrittenCases): OutsidePlan | undefined {
  const { places, files, needs, value } = way;
  const named = written.places.map((place) => place.trim()).filter(Boolean);
  const cases = {
    ...(places && named.length > 0 ? { [places.key]: named } : {}),
    ...(files && written.files !== "" ? { [files.key]: Number(written.files) } : {}),
  };
  if (Object.keys(cases).length > 0) return cases;
  if (needs) return undefined;
  // `value` can hold the places this one no longer has.
  if (isMap(value) && places) return { [places.key]: [] };
  return value ?? undefined;
}

/** Whether both say the same, whatever lines of theirs are blank. */
export function saysTheSame(way: LeewayChoice, one: WrittenCases, other: WrittenCases): boolean {
  return JSON.stringify(valueFrom(way, one)) === JSON.stringify(valueFrom(way, other));
}

/** What YAML reads as something else than text. */
const WORDS = /^(true|false|null|yes|no|on|off|y|n)$/i;
const BARE = /^\.?[a-z_][\w./*-]*$/i;

/** `value` as a person writes it in a workflow. */
export function textOf(value: OutsidePlan): string {
  if (typeof value === "string") return value;
  const text = (place: string) =>
    BARE.test(place) && !WORDS.test(place) ? place : JSON.stringify(place);
  const cases = Object.entries(value).map(
    ([key, held]) => `${key}: ${Array.isArray(held) ? `[${held.map(text).join(", ")}]` : held}`,
  );
  return `{ ${cases.join(", ")} }`;
}
