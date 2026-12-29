// The limit of a workflow or of a step: a cost and tokens, beside what the last ones used.

import { AmountInput } from "../../components/AmountRow";
import { PastUsage } from "../../components/PastUsage";
import { Button } from "../../components/ui";
import { amountError, writeAmount } from "../../lib/amounts";
import type { WasmGraphNode, WorkflowEditOp } from "../../lib/domainWasm";
import type { WorkflowUsageView } from "../../protocol/generated";
import type { ApplyEdit } from "./StudioProperties";

const FIELDS = [
  { key: "max_cost", kind: "money", label: "Cost limit" },
  { key: "max_tokens", kind: "tokens", label: "Tokens limit" },
] as const;

type LimitKey = (typeof FIELDS)[number]["key"];
export const LIMIT_KEYS: readonly string[] = FIELDS.map(({ key }) => key);
/** Both measures of one limit, as a person writes them. */
export type LimitDraft = { kind: "limit" } & Record<LimitKey, string>;

export function StudioLimit({
  node,
  saved,
  past,
  disabled,
  draft,
  setDraft,
  apply,
}: {
  /** The step it limits. `null` for the workflow. */
  node: WasmGraphNode | null;
  saved: Record<LimitKey, string>;
  past: WorkflowUsageView | null;
  disabled: boolean;
  draft: LimitDraft | null;
  setDraft: (draft: LimitDraft | null) => void;
  apply: ApplyEdit;
}) {
  const id = node?.id ?? null;
  const name = id ?? "this workflow";
  const written = draft ?? saved;
  const errors = FIELDS.map(({ key, kind }) =>
    written[key].trim() ? amountError(written[key], kind) : undefined,
  );
  const meters = node
    ? past?.steps.find((step) => step.node === id)?.sessions.map(({ meter }) => meter)
    : past?.runs.map(({ meter }) => meter);
  const write = (key: LimitKey, text: string) => {
    const next = { kind: "limit" as const, ...saved, ...draft, [key]: text };
    setDraft(FIELDS.every((field) => next[field.key] === saved[field.key]) ? null : next);
  };
  const submit = () => {
    const [first, then] = FIELDS.flatMap(({ key, kind }): WorkflowEditOp[] => {
      const text = written[key].trim();
      if (text === saved[key]) return [];
      return [
        text
          ? { op: "set_key", node: id, key, value: writeAmount(text, kind) }
          : { op: "remove_key", node: id, key },
      ];
    });
    if (!first || apply(first, then)) setDraft(null);
  };
  return (
    <form
      data-pending={draft !== null}
      className="space-y-2"
      onKeyDown={(event) => {
        if (draft && event.key === "Escape") setDraft(null);
      }}
      onSubmit={(event) => {
        event.preventDefault();
        if (draft && errors.every((error) => !error)) submit();
      }}
    >
      <p className="text-caption text-ink-muted">
        {node
          ? "What each session of this step may use. Empty is no limit."
          : "What one run of this workflow may use. Empty is no limit."}
      </p>
      <div className="grid grid-cols-2 items-start gap-2">
        {FIELDS.map(({ key, kind, label }, index) => (
          <AmountInput
            key={key}
            row={name}
            label={label}
            kind={kind}
            value={written[key]}
            placeholder="No limit"
            disabled={disabled}
            error={errors[index]}
            onChange={(text) => write(key, text)}
          />
        ))}
      </div>
      {meters ? (
        <PastUsage
          of={name}
          meters={meters}
          limit={{ money: written.max_cost, tokens: written.max_tokens }}
        />
      ) : null}
      {draft ? (
        <div className="flex justify-end gap-1">
          <Button size="sm" variant="ghost" onClick={() => setDraft(null)}>
            Cancel
          </Button>
          <Button type="submit" variant="primary" size="sm" disabled={errors.some(Boolean)}>
            Apply
          </Button>
        </div>
      ) : null}
    </form>
  );
}
