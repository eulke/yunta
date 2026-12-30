import { X } from "lucide-react";
import type { ReactNode } from "react";
import { Button } from "../../components/ui";
import type { WasmGraphNode, WorkflowEditOp } from "../../lib/domainWasm";
import type { WorkflowUsageView } from "../../protocol/generated";
import { hasRunner } from "./RunnerFields";
import { LIMIT_KEYS, type LimitDraft, StudioLimit } from "./StudioLimit";

const labels: Record<string, string> = {
  run: "Command",
  mcp: "MCP servers",
  plan: "Plan source",
  spec: "Specification",
  when: "Run when",
  knowledge_rag: "Knowledge sources",
  outside_plan: "Outside the plan",
  set: "Pull request settings",
};

const choices: Record<string, string[]> = {
  permissions: ["read", "edit"],
  ask: ["always", "when_needed"],
  loads: ["run", "person"],
  independence: ["session", "provider", "model"],
  external: ["pull_request"],
  if_missing: ["fail", "skip"],
};

const lists = new Set([
  "shows",
  "context",
  "skills",
  "criteria",
  "secrets",
  "mcp",
  "knowledge_rag",
  "allows_protected_proposal",
  "approvers",
]);
const RUNNER_KEYS = new Set(["runner", "runners"]);
const mappings = new Set(["attributes", "outputs", "inputs", "gates", "defaults", "set"]);
const flags = new Set(["standby", "invariant", "draft", "repeatable"]);
const mainFields: Record<string, string[]> = {
  agent: ["prompt"],
  tasks: ["plan", "concurrency", "prompt"],
  gate: ["message"],
  command: ["run", "script"],
  pull_request: ["set", "title", "base", "draft"],
  call: ["workflow", "inputs"],
};

export function propertyName(key: string) {
  return labels[key] ?? key.charAt(0).toUpperCase() + key.slice(1).replaceAll("_", " ");
}

export type PropertyDraft = { kind: "property"; key: string; value: string };
export type ApplyEdit = (edit: WorkflowEditOp, then?: WorkflowEditOp) => boolean;

export function StudioProperties({
  runners,
  outsidePlan,
  connections,
  node,
  properties,
  past,
  peers,
  readOnly,
  draft: open,
  setDraft,
  apply,
}: {
  /** Who runs it, which is chosen among the runners of the project. */
  runners: ReactNode;
  /** How far it goes by itself, in a control of its own. `null` leaves it a field of text. */
  outsidePlan: ReactNode;
  connections: ReactNode;
  node: WasmGraphNode | null;
  properties: [string, string | null][];
  /** What its last runs used. `null` for a workflow that did not run, or while nobody knows. */
  past: WorkflowUsageView | null;
  peers: string[];
  readOnly: boolean;
  draft: PropertyDraft | LimitDraft | null;
  setDraft: (draft: PropertyDraft | LimitDraft | null) => void;
  apply: ApplyEdit;
}) {
  const id = node?.id ?? null;
  const draft = open?.kind === "property" ? open : null;
  const limitDraft = open?.kind === "limit" ? open : null;
  const values = new Map(properties);
  const fields = properties.filter(
    ([key]) =>
      !LIMIT_KEYS.includes(key) &&
      (!node || !hasRunner(node) || !RUNNER_KEYS.has(key)) &&
      (outsidePlan === null || key !== "outside_plan"),
  );
  const keys = new Map(fields);
  const first = mainFields[node?.kind ?? ""] ?? [];
  const existing = fields.filter(([, value]) => value !== null).map(([key]) => key);
  const primary = first.filter((key) => existing.includes(key));
  const remaining = existing.filter((key) => !primary.includes(key));
  const absent = fields.filter(([, value]) => value === null).map(([key]) => key);
  const adding = draft && absent.includes(draft.key) ? draft.key : null;
  const field = (key: string) => {
    const name = propertyName(key);
    const saved = keys.get(key) ?? "";
    const pending = draft?.key === key;
    const value = pending ? draft.value : saved;
    const other =
      node?.kind === "command" && (key === "script" || key === "run")
        ? key === "run"
          ? "script"
          : "run"
        : null;
    const replace = other && existing.includes(other) ? other : null;
    const required = Boolean(other) || key === "plan" || key === "workflow";
    const format = lists.has(key) ? "YAML list" : mappings.has(key) ? "YAML map" : null;
    const options =
      key === "on_expiry"
        ? node?.options.map((o) => o.id)
        : key === "recommended_by"
          ? peers
          : flags.has(key)
            ? ["true", "false"]
            : choices[key];
    const multiline =
      format ||
      ["prompt", "message", "script", "description", "when"].includes(key) ||
      value.includes("\n");
    const attrs = {
      "aria-label": name,
      value,
      disabled: readOnly || (!!open && !pending),
      onChange: (
        event: React.ChangeEvent<HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement>,
      ) => {
        const text = event.target.value;
        setDraft(text === saved && key !== adding ? null : { kind: "property", key, value: text });
      },
    };
    return (
      <form
        key={key}
        data-pending={pending}
        className="space-y-1"
        onKeyDown={(event) => {
          if (!pending) return;
          if (event.key === "Escape") setDraft(null);
          if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) {
            event.preventDefault();
            event.currentTarget.requestSubmit();
          }
        }}
        onSubmit={(event) => {
          event.preventDefault();
          if (!pending || !value.trim()) return;
          if (
            apply(
              { op: "set_key", node: id, key, value },
              replace ? { op: "remove_key", node: id, key: replace } : undefined,
            )
          )
            setDraft(null);
        }}
      >
        <div className="flex items-center justify-between gap-1">
          <span className="font-medium text-ink-primary">{name}</span>
          {format && <span className="text-caption text-ink-muted">{format}</span>}
          {!readOnly && !required && key !== adding && !open && (
            <Button
              size="sm"
              variant="ghost"
              aria-label={`Remove ${name}`}
              onClick={() => apply({ op: "remove_key", node: id, key })}
            >
              <X size={15} />
            </Button>
          )}
        </div>
        {options ? (
          <select {...attrs}>
            <option value="">Choose…</option>
            {options.map((o) => (
              <option key={o} value={o}>
                {o}
              </option>
            ))}
          </select>
        ) : multiline ? (
          <textarea
            {...attrs}
            rows={Math.min(7, Math.max(2, value.split("\n").length, Math.ceil(value.length / 42)))}
            placeholder={
              key === "set"
                ? "{draft: false, wip: false}"
                : lists.has(key)
                  ? "[item, item]"
                  : mappings.has(key)
                    ? "{key: value}"
                    : name
            }
          />
        ) : (
          <input {...attrs} type={key === "attempts" ? "number" : "text"} min={0} />
        )}
        {replace && (
          <p className="text-caption text-ink-muted">
            Applying this value replaces {propertyName(replace)}.
          </p>
        )}
        {pending && (
          <div className="flex justify-end gap-1">
            <Button size="sm" variant="ghost" onClick={() => setDraft(null)}>
              Cancel
            </Button>
            <Button type="submit" variant="primary" size="sm" disabled={!value.trim()}>
              {key === adding ? "Add property" : "Apply"}
            </Button>
          </div>
        )}
      </form>
    );
  };

  return (
    <>
      {(runners || primary.length > 0) && (
        <section className="studio-primary space-y-3">
          {runners}
          {primary.map(field)}
        </section>
      )}
      {connections}
      {LIMIT_KEYS.every((key) => values.has(key)) ? (
        <StudioLimit
          node={node}
          saved={{
            max_cost: values.get("max_cost") ?? "",
            max_tokens: values.get("max_tokens") ?? "",
          }}
          past={past}
          disabled={readOnly || draft !== null}
          draft={limitDraft}
          setDraft={setDraft}
          apply={apply}
        />
      ) : null}
      <section className="space-y-3">
        {outsidePlan}
        {remaining.map(field)}
        {!readOnly && absent.length > 0 && (
          <select
            aria-label="Add property"
            disabled={!!open}
            value={adding ?? ""}
            onChange={(event) => {
              const key = event.target.value;
              setDraft(key ? { kind: "property", key, value: "" } : null);
            }}
          >
            <option value="">Add property…</option>
            {absent.map((key) => (
              <option key={key} value={key}>
                {propertyName(key)}
              </option>
            ))}
          </select>
        )}
        {adding && field(adding)}
      </section>
    </>
  );
}
