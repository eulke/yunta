import type { KnownBridge } from "../protocol/generated";
import { isKebabId } from "./names";

/** The `source` of what somebody writes in Yunta. Any other source is the name of a bridge. */
export const WRITTEN_IN_YUNTA = "workspace";

/** What a picker holds while the person writes the name of a bridge. No bridge is called so. */
export const NAMED_BY_HAND = "?";

/** Whether a bridge can go by `name`, which is the name of its token. */
export function isBridgeName(name: string): boolean {
  return name !== WRITTEN_IN_YUNTA && isKebabId(name);
}

/** Where a request comes from, by the title of its bridge, or by its name when nothing says one. */
export function sourceTitle(source: string, bridges: readonly KnownBridge[]): string {
  if (source === WRITTEN_IN_YUNTA) return "Yunta";
  return bridges.find(({ name }) => name === source)?.title ?? source;
}

/** What to call `bridge` where a person picks one: two of them can serve the same tool. */
export function bridgeChoice(
  bridge: Pick<KnownBridge, "name" | "title">,
  bridges: readonly Pick<KnownBridge, "name" | "title">[],
): string {
  const namesakes = bridges.filter(({ title }) => title === bridge.title);
  return namesakes.length > 1 ? `${bridge.title} (${bridge.name})` : bridge.title;
}
