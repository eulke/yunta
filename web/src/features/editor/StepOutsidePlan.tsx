import { useId } from "react";
import { Button } from "../../components/ui";
import type { WasmGraphNode } from "../../lib/domainWasm";
import type { LeewaySetting } from "../../protocol/generated";
import { Cases } from "../outside-plan/Cases";
import { casesOf, textOf, valueFrom, type WrittenWay, wayOf } from "../outside-plan/written";
import { hasRunner } from "./RunnerFields";
import { type ApplyEdit, propertyName } from "./StudioProperties";

export const OUTSIDE_PLAN = "outside_plan";

/** What the step says, as the inspector gets it: one word, or its cases as JSON. */
function saidBy(node: WasmGraphNode): unknown {
  const text = node.properties?.find(([key]) => key === OUTSIDE_PLAN)?.[1];
  try {
    return text?.startsWith("{") ? JSON.parse(text) : (text ?? undefined);
  } catch {
    return text;
  }
}

/** Whether `ways` can show what the step says. What it cannot stays in a field of text. */
export function showsOutsidePlan(node: WasmGraphNode, ways: LeewaySetting): boolean {
  if (!hasRunner(node)) return false;
  const said = saidBy(node);
  return said === undefined || wayOf(ways.options, said) !== undefined;
}

/**
 * How far this step goes by itself. An option that says it all is written as it is picked. Its cases
 * wait for `Apply`, as every other text of the inspector does.
 */
export function StepOutsidePlan({
  node,
  ways: { options },
  draft,
  setDraft,
  disabled,
  apply,
}: {
  node: WasmGraphNode;
  ways: LeewaySetting;
  draft: WrittenWay | null;
  setDraft: (draft: WrittenWay | null) => void;
  disabled: boolean;
  apply: ApplyEdit;
}) {
  const needs = useId();
  const name = propertyName(OUTSIDE_PLAN);
  const said = saidBy(node);
  const held = wayOf(options, said);
  const shown = draft ? options.find(({ key }) => key === draft.key) : held;
  const next = draft && shown ? valueFrom(shown, draft) : undefined;
  const write = (value: NonNullable<typeof next>) => {
    const edit = { op: "set_key", node: node.id, key: OUTSIDE_PLAN, value: textOf(value) } as const;
    if (apply(edit)) setDraft(null);
  };
  const pick = (key: string) => {
    const way = options.find((option) => option.key === key);
    if (way === held) return setDraft(null);
    if (!way) {
      if (apply({ op: "remove_key", node: node.id, key: OUTSIDE_PLAN })) setDraft(null);
      return;
    }
    const cases = casesOf(way, way.value);
    const value = valueFrom(way, cases);
    if (value === undefined) setDraft({ ...cases, key });
    else write(value);
  };
  return (
    <form
      data-pending={draft !== null}
      className="studio-outside space-y-1"
      onKeyDown={(event) => {
        if (draft && event.key === "Escape") setDraft(null);
      }}
      onSubmit={(event) => {
        event.preventDefault();
        if (next !== undefined) write(next);
      }}
    >
      <span className="font-medium text-ink-primary">{name}</span>
      <select
        aria-label={name}
        disabled={disabled}
        value={shown?.key ?? ""}
        onChange={({ target }) => pick(target.value)}
      >
        <option value="">As in Settings</option>
        {options.map((way) => (
          <option key={way.key} value={way.key}>
            {way.name}
          </option>
        ))}
      </select>
      {shown ? (
        <Cases
          way={shown}
          written={draft ?? casesOf(shown, said)}
          disabled={disabled}
          problem={draft && next === undefined ? needs : undefined}
          onChange={(cases) => setDraft({ ...cases, key: shown.key })}
        />
      ) : null}
      {draft ? (
        <>
          {next === undefined ? (
            <p id={needs} className="text-caption text-ink-muted">
              {shown?.needs}
            </p>
          ) : null}
          <div className="flex justify-end gap-1">
            <Button size="sm" variant="ghost" onClick={() => setDraft(null)}>
              Cancel
            </Button>
            <Button type="submit" variant="primary" size="sm" disabled={next === undefined}>
              Apply
            </Button>
          </div>
        </>
      ) : null}
    </form>
  );
}
