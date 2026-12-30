import { ArrowDown, ArrowUp, Link2, Plus, Trash2, X } from "lucide-react";
import { useId, useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { Button, TonePill } from "../../components/ui";
import type {
  FailureAction,
  WasmDiagnostic,
  WasmFailureRoute,
  WasmGateOption,
  WasmGraphEdge,
  WasmGraphNode,
} from "../../lib/domainWasm";
import {
  type LeewaySetting,
  PULL_REQUEST_SIGNALS,
  type WorkflowUsageView,
} from "../../protocol/generated";
import type { WrittenWay } from "../outside-plan/written";
import { DefaultRole, hasRole, type RoleChoices, StepRoles } from "./RoleFields";
import { OUTSIDE_PLAN, StepOutsidePlan, showsOutsidePlan } from "./StepOutsidePlan";
import type { LimitDraft } from "./StudioLimit";
import {
  type ApplyEdit,
  type PropertyDraft,
  propertyName,
  StudioProperties,
} from "./StudioProperties";
import { dependencyCycle } from "./studioLayout";
import { type RoleDraft, WorkflowRoles } from "./WorkflowRoles";

type OpenEdit =
  | RoleDraft
  | PropertyDraft
  | LimitDraft
  | { kind: "outside_plan"; way: WrittenWay }
  | { kind: "option"; original: WasmGateOption | null }
  | { kind: "failure"; original: WasmFailureRoute | null };

export interface InspectorDraft {
  rename: string | null;
  edit: OpenEdit | null;
}

export function pendingName(draft: InspectorDraft) {
  switch (draft.edit?.kind) {
    case "role":
      return "the workflow role";
    case "property":
      return propertyName(draft.edit.key);
    case "limit":
      return "the limit";
    case "outside_plan":
      return propertyName(OUTSIDE_PLAN);
    case "option":
      return "the gate option";
    case "failure":
      return "the failure route";
    default:
      return draft.rename !== null ? "the node ID" : null;
  }
}

export interface NodeInspectorProps {
  node: WasmGraphNode | null;
  allNodeIds: readonly string[];
  edges: readonly WasmGraphEdge[];
  rootProperties: [string, string | null][];
  /** The role choices for this workflow and project. */
  roleChoices: RoleChoices;
  /** The ways a step can go outside its plan. `null` until they are read. */
  ways: LeewaySetting | null;
  past: WorkflowUsageView | null;
  faults: readonly WasmDiagnostic[];
  readOnly: boolean;
  draft: InspectorDraft;
  onDraft: (draft: InspectorDraft) => void;
  onApplyEdit: ApplyEdit;
  onSelect: (id: string) => void;
  onBlocked: () => void;
}

function nodeOptions(peers: string[], placeholder: string) {
  return (
    <>
      <option value="">{placeholder}</option>
      {peers.map((id) => (
        <option key={id} value={id}>
          {id}
        </option>
      ))}
    </>
  );
}

function EditChoice({
  title,
  label,
  detail,
  disabled,
  edit,
}: {
  title: string;
  label: string;
  detail: string;
  disabled: boolean;
  edit: () => void;
}) {
  const description = useId();
  return (
    <div className="relative min-w-0 grow p-2">
      <button
        className="block font-mono text-caption after:absolute after:inset-0"
        disabled={disabled}
        type="button"
        aria-label={title}
        aria-describedby={description}
        onClick={edit}
      >
        {label}
        <span id={description} className="sr-only">
          {detail}
        </span>
      </button>
      <span aria-hidden="true" className="block text-ink-muted">
        {detail}
      </span>
    </div>
  );
}

function Connections({
  node,
  peers,
  edges,
  readOnly,
  apply,
  onSelect,
}: {
  node: WasmGraphNode;
  peers: string[];
  edges: readonly WasmGraphEdge[];
  readOnly: boolean;
  apply: ApplyEdit;
  onSelect: (id: string) => void;
}) {
  const [before, setBefore] = useState(false);
  const [target, setTarget] = useState("");
  const links = edges.filter((e) => (before ? e.from === node.id : e.to === node.id));
  const other = (edge: WasmGraphEdge) => (before ? edge.to : edge.from);
  const after = links.filter((e) => e.kind === "after");
  const reads = links.filter((e) => e.kind === "read");
  const candidates = peers.filter((id) => !after.some((edge) => other(edge) === id));
  const from = before ? node.id : target;
  const to = before ? target : node.id;
  const cycle = target && dependencyCycle(edges, from, to);

  return (
    <section className="studio-deps space-y-2">
      <div className="studio-direction">
        {[false, true].map((direction) => (
          <Button
            key={String(direction)}
            variant={before === direction ? "secondary" : "ghost"}
            size="sm"
            aria-label={direction ? "Runs before" : "Runs after"}
            aria-pressed={before === direction}
            onClick={() => {
              setBefore(direction);
              setTarget("");
            }}
          >
            {direction ? "Runs before" : "Runs after"}{" "}
            <span
              aria-hidden="true"
              data-count={
                edges.filter((e) => e.kind === "after" && (direction ? e.from : e.to) === node.id)
                  .length
              }
            />
          </Button>
        ))}
      </div>
      {after.length > 0 && (
        <div className="studio-pills">
          {after.map((edge) => (
            <div key={edge.id}>
              <Button size="sm" variant="ghost" onClick={() => onSelect(other(edge))}>
                {other(edge)}
              </Button>
              {!readOnly && (
                <Button
                  size="sm"
                  variant="ghost"
                  aria-label={`Disconnect ${other(edge)}`}
                  onClick={() => apply({ op: "disconnect", from: edge.from, to: edge.to })}
                >
                  <X size={16} />
                </Button>
              )}
            </div>
          ))}
        </div>
      )}
      {!readOnly && candidates.length > 0 && (
        <div className="flex gap-2">
          <select
            aria-label={before ? "Add downstream node" : "Add upstream node"}
            value={target}
            onChange={(e) => setTarget(e.target.value)}
          >
            {nodeOptions(candidates, before ? "Downstream node…" : "Upstream node…")}
          </select>
          <Button
            disabled={!candidates.includes(target) || Boolean(cycle)}
            onClick={() => {
              if (apply({ op: "connect", from, to })) setTarget("");
            }}
          >
            <Link2 size={15} />
            Connect
          </Button>
        </div>
      )}
      {cycle && (
        <p className="text-tone-danger-fg" role="alert">
          Dependency cycle. {cycle.join(" → ")}. Choose a node outside this path.
        </p>
      )}
      {reads.length > 0 && (
        <div className="studio-reads flex flex-wrap items-center gap-1">
          <span className="text-ink-muted">{before ? "Read by" : "Reads"}</span>
          {reads.map((edge) => (
            <Button size="sm" variant="ghost" key={edge.id} onClick={() => onSelect(other(edge))}>
              {other(edge)}
              {!before && `.${edge.label}`}
            </Button>
          ))}
        </div>
      )}
    </section>
  );
}

function conditionLabel(key: string) {
  return PULL_REQUEST_SIGNALS.find(([id]) => id === key)?.[1] ?? key;
}

function optionDetail(option: WasmGateOption) {
  const when = option.on?.map(conditionLabel).join(" and ");
  const route = option.to ? ` → ${option.to}` : " · Continue";
  const maximum = option.max === undefined ? "" : ` · max ${option.max}`;
  return `${option.label}${when ? ` · ${when}` : ""}${route}${maximum}`;
}

function OptionForm({
  node,
  original,
  peers,
  apply,
  cancel,
}: {
  node: WasmGraphNode;
  original: WasmGateOption | null;
  peers: string[];
  apply: ApplyEdit;
  cancel: () => void;
}) {
  const [to, setTo] = useState(original?.to ?? "");
  const [conditions, setConditions] = useState(original?.on ?? []);
  const watches = node.properties?.some(
    ([key, value]) => key === "external" && value === "pull_request",
  );
  return (
    <form
      data-pending="true"
      className="space-y-2"
      onSubmit={(e) => {
        e.preventDefault();
        const form = new FormData(e.currentTarget);
        const text = (key: string) => String(form.get(key) ?? "").trim();
        const id = text("id");
        const fields = {
          gate: node.id,
          id,
          label: text("label"),
          to: to || null,
          max: to && text("max") ? Number(text("max")) : null,
        };
        const update = {
          op: "update_option" as const,
          ...fields,
          from: original?.id ?? id,
          requires: text("requires") || null,
          fits: text("fits") || null,
        };
        const changed = conditions.join() !== (original?.on ?? []).join();
        const signals = changed
          ? { op: "set_option_signals" as const, gate: node.id, id, on: conditions }
          : undefined;
        const ok = original
          ? apply(update, signals)
          : apply(
              { op: "add_option", ...fields },
              signals ?? (update.requires || update.fits ? update : undefined),
            );
        if (ok) cancel();
      }}
    >
      <div className="grid grid-cols-2 gap-2">
        <label>
          Option ID
          <input required name="id" defaultValue={original?.id ?? ""} />
        </label>
        <label>
          Label
          <input required name="label" defaultValue={original?.label ?? ""} />
        </label>
        <label>
          Destination
          <select value={to} onChange={(e) => setTo(e.target.value)}>
            {nodeOptions(peers, "Continue")}
          </select>
        </label>
        <label>
          Max rounds
          <input
            type="number"
            name="max"
            min="0"
            max={0xffffffff}
            disabled={!to}
            defaultValue={original?.max}
          />
        </label>
      </div>
      {watches && (
        <fieldset className="space-y-1">
          <legend className="font-medium">Pull request conditions</legend>
          {conditions.map((key) => (
            <div key={key} className="flex items-center justify-between gap-2">
              <span>{conditionLabel(key)}</span>
              <Button
                size="sm"
                variant="ghost"
                type="button"
                aria-label={`Remove condition ${conditionLabel(key)}`}
                onClick={() => setConditions(conditions.filter((s) => s !== key))}
              >
                <X size={15} />
              </Button>
            </div>
          ))}
          <select
            aria-label="Add condition"
            value=""
            onChange={(event) => setConditions([...conditions, event.target.value])}
          >
            <option value="" disabled>
              Add condition…
            </option>
            {PULL_REQUEST_SIGNALS.filter(([key]) => !conditions.includes(key)).map(
              ([key, title]) => (
                <option key={key} value={key}>
                  {title}
                </option>
              ),
            )}
          </select>
          <p className="text-caption text-ink-muted">
            All conditions must hold on the same commit.
          </p>
        </fieldset>
      )}
      {!conditions.length && (
        <>
          <label>
            Requires
            <input
              name="requires"
              defaultValue={original?.requires}
              placeholder="Optional expression"
            />
          </label>
          <label>
            Fits
            <input name="fits" defaultValue={original?.fits} placeholder="Optional expression" />
          </label>
        </>
      )}
      <div className="flex justify-end gap-2">
        <Button variant="ghost" onClick={cancel}>
          Cancel
        </Button>
        <Button variant="primary" type="submit">
          {original ? "Apply" : "Add option"}
        </Button>
      </div>
    </form>
  );
}

function FailureForm({
  node,
  original,
  peers,
  apply,
  cancel,
}: {
  node: WasmGraphNode;
  original: WasmFailureRoute | null;
  peers: string[];
  apply: ApplyEdit;
  cancel: () => void;
}) {
  const [action, setAction] = useState(original?.action ?? "to");
  return (
    <form
      data-pending="true"
      className="space-y-2"
      onSubmit={(e) => {
        e.preventDefault();
        const form = new FormData(e.currentTarget);
        const pattern = String(form.get("key")).trim();
        const max = Number(form.get("max"));
        const route: FailureAction =
          action === "ask"
            ? { action: "ask" }
            : action === "retry"
              ? { action: "retry", max }
              : { action: "to", target: String(form.get("target")), max };
        if (
          apply({
            op: "edit_failure_route",
            node: node.id,
            from: original?.pattern ?? null,
            pattern,
            route,
          })
        )
          cancel();
      }}
    >
      <div className="grid grid-cols-2 gap-2">
        <label>
          Failure key
          <input name="key" required defaultValue={original?.pattern} placeholder="criteria or *" />
        </label>
        <label>
          Failure action
          <select value={action} onChange={(e) => setAction(e.target.value)}>
            <option value="to">Route to node</option>
            <option value="ask">Ask</option>
            <option value="retry">Retry</option>
          </select>
        </label>
        {action === "to" && (
          <label>
            Destination
            <select
              aria-label="Failure destination"
              name="target"
              required
              defaultValue={original?.target}
            >
              {nodeOptions(peers, "Choose node…")}
            </select>
          </label>
        )}
        {action !== "ask" && (
          <label>
            Limit
            <input
              type="number"
              name="max"
              required
              min="1"
              max={0xffffffff}
              defaultValue={original?.max ?? 1}
            />
          </label>
        )}
      </div>
      <div className="flex justify-end gap-2">
        <Button variant="ghost" onClick={cancel}>
          Cancel
        </Button>
        <Button variant="primary" type="submit">
          {original ? "Replace route" : "Apply route"}
        </Button>
      </div>
    </form>
  );
}

export function NodeInspector({
  node,
  allNodeIds,
  edges,
  rootProperties,
  roleChoices,
  ways,
  past,
  faults,
  readOnly,
  draft,
  onDraft,
  onApplyEdit: apply,
  onSelect,
  onBlocked,
}: NodeInspectorProps) {
  const [deleting, setDeleting] = useState(false);
  const { rename, edit } = draft;
  const peers = allNodeIds.filter((id) => id !== node?.id);
  const setEdit = (next: OpenEdit | null) => onDraft({ ...draft, edit: next });
  const cancel = () => setEdit(null);
  const blocked = !!pendingName(draft);
  const open = edit?.kind === "property" || edit?.kind === "limit" ? edit : null;
  const properties = (
    <StudioProperties
      roleChoices={
        node ? (
          hasRole(node) && (
            <StepRoles
              node={node}
              workflow={rootProperties}
              roleChoices={roleChoices}
              disabled={readOnly || blocked}
              apply={apply}
            />
          )
        ) : rootProperties.length > 0 ? (
          <>
            <DefaultRole
              workflow={rootProperties}
              roleChoices={roleChoices}
              disabled={readOnly || blocked}
              apply={apply}
            />
            <WorkflowRoles
              roleChoices={roleChoices}
              readOnly={readOnly}
              disabled={blocked && edit?.kind !== "role"}
              draft={edit?.kind === "role" ? edit : null}
              setDraft={setEdit}
              apply={apply}
            />
          </>
        ) : null
      }
      outsidePlan={
        node && ways && showsOutsidePlan(node, ways) ? (
          <StepOutsidePlan
            node={node}
            ways={ways}
            draft={edit?.kind === "outside_plan" ? edit.way : null}
            setDraft={(way) => setEdit(way && { kind: "outside_plan", way })}
            disabled={readOnly || (blocked && edit?.kind !== "outside_plan")}
            apply={apply}
          />
        ) : null
      }
      connections={
        node && (
          <Connections
            node={node}
            peers={peers}
            edges={edges}
            readOnly={readOnly || blocked}
            apply={apply}
            onSelect={onSelect}
          />
        )
      }
      node={node}
      peers={peers}
      properties={node ? (node.properties ?? []) : rootProperties}
      past={past}
      readOnly={readOnly || (edit !== null && !open)}
      draft={open}
      setDraft={setEdit}
      apply={apply}
    />
  );

  return (
    <div className="studio-inspector space-y-4 p-4 text-body">
      {faults.length > 0 && (
        <div role="alert" className="text-tone-danger-fg text-caption space-y-1">
          {faults.map((f) => (
            <p key={`${f.rule}:${f.start_line}:${f.message}`}>
              {f.message} {f.fix}
            </p>
          ))}
        </div>
      )}
      {!node ? (
        <>
          <h2 className="text-title3 text-ink-primary">Workflow properties</h2>
          <p className="text-ink-muted">Select a node to edit its properties and connections.</p>
          {properties}
        </>
      ) : (
        <>
          {!readOnly && <h2 className="sr-only">Properties of {node.id}</h2>}
          <div className="studio-kind flex gap-2 items-center">
            <code>
              {node.kind.charAt(0).toUpperCase() + node.kind.slice(1).replaceAll("_", " ")}
            </code>
            {node.standby && <TonePill tone="warning">standby</TonePill>}
            <span className="text-caption text-ink-muted grow">
              Lines {node.start_line}–{node.end_line}
            </span>
            {!readOnly && (
              <Button
                size="sm"
                variant="ghost"
                aria-label={`Remove node ${node.id}`}
                disabled={blocked}
                onClick={() => setDeleting(true)}
              >
                <Trash2 size={16} />
              </Button>
            )}
          </div>
          <ConfirmModal
            open={deleting}
            onOpenChange={setDeleting}
            title={`Remove ${node.id}?`}
            confirmLabel="Remove node"
            confirmTone="danger"
            description="This also removes dependencies and routes that point to this node. Review the YAML before saving."
            onConfirm={() => {
              if (apply({ op: "remove_node", id: node.id })) setDeleting(false);
            }}
          />
          {readOnly ? (
            <h2 className="font-mono text-title3">{node.id}</h2>
          ) : (
            <form
              onSubmit={(e) => {
                e.preventDefault();
                if (edit) return onBlocked();
                if (
                  rename?.trim() &&
                  apply({ op: "rename_node", from: node.id, to: rename.trim() })
                )
                  onDraft({ rename: null, edit: null });
              }}
            >
              <label htmlFor="inspector-rename">Node ID</label>
              <div className="flex items-center gap-1">
                <input
                  id="inspector-rename"
                  required
                  value={rename ?? node.id}
                  spellCheck={false}
                  onKeyDown={(e) => {
                    if (e.key === "Escape") onDraft({ ...draft, rename: null });
                  }}
                  onChange={(e) =>
                    onDraft({
                      ...draft,
                      rename: e.target.value === node.id ? null : e.target.value,
                    })
                  }
                />
                {rename !== null && (
                  <Button
                    size="sm"
                    variant="ghost"
                    aria-label="Cancel rename"
                    onClick={() => onDraft({ ...draft, rename: null })}
                  >
                    <X size={16} />
                  </Button>
                )}
                <Button type="submit" disabled={!rename?.trim() || rename.trim() === node.id}>
                  Rename
                </Button>
              </div>
            </form>
          )}
          {properties}
          {node.kind === "gate" && (
            <section className="space-y-2">
              <div className="flex items-center justify-between">
                <h3 className="font-medium text-ink-primary">Gate options</h3>
                {!readOnly && (
                  <Button
                    size="sm"
                    aria-label="Add gate option"
                    disabled={blocked}
                    onClick={() => setEdit({ kind: "option", original: null })}
                  >
                    <Plus size={14} />
                    Add
                  </Button>
                )}
              </div>
              {node.options.map((opt, i) => (
                <div key={opt.id}>
                  <div className="flex items-center rounded-sm border border-border-subtle">
                    <EditChoice
                      title={`Edit option ${opt.id}`}
                      label={opt.id}
                      detail={optionDetail(opt)}
                      disabled={readOnly || blocked}
                      edit={() => setEdit({ kind: "option", original: opt })}
                    />
                    {!readOnly && (
                      <>
                        {[-1, 1].map((step) => (
                          <Button
                            key={step}
                            size="sm"
                            variant="ghost"
                            aria-label={`Move option ${opt.id} ${step < 0 ? "up" : "down"}`}
                            disabled={blocked || i + step < 0 || i + step >= node.options.length}
                            onClick={() =>
                              apply({
                                op: "move_option",
                                gate: node.id,
                                id: opt.id,
                                index: i + step,
                              })
                            }
                          >
                            {step < 0 ? <ArrowUp size={15} /> : <ArrowDown size={15} />}
                          </Button>
                        ))}
                        <Button
                          size="sm"
                          variant="ghost"
                          disabled={blocked || node.options.length < 2}
                          aria-label={`Remove option ${opt.id}`}
                          onClick={() => apply({ op: "remove_option", gate: node.id, id: opt.id })}
                        >
                          <X size={16} />
                        </Button>
                      </>
                    )}
                  </div>
                  {opt.to && (
                    <button
                      type="button"
                      className="studio-target"
                      onClick={() => onSelect(opt.to as string)}
                    >
                      Inspect {opt.to} →
                    </button>
                  )}
                  {edit?.kind === "option" && edit.original?.id === opt.id && (
                    <OptionForm {...{ node, peers, apply, cancel }} original={opt} />
                  )}
                </div>
              ))}
              {edit?.kind === "option" && !edit.original && (
                <OptionForm {...{ node, peers, apply, cancel }} original={null} />
              )}
            </section>
          )}
          <section className="space-y-2">
            <div className="flex items-center justify-between">
              <h3 className="font-medium text-ink-primary">Failure routes</h3>
              {!readOnly && (
                <Button
                  size="sm"
                  aria-label="Add failure route"
                  disabled={blocked}
                  onClick={() => setEdit({ kind: "failure", original: null })}
                >
                  <Plus size={14} />
                  Add
                </Button>
              )}
            </div>
            {node.on_failure.map((route) => (
              <div
                key={route.pattern}
                className="flex items-center rounded-sm border border-border-subtle"
              >
                <EditChoice
                  title={`Edit route ${route.pattern}`}
                  label={route.pattern}
                  disabled={blocked || readOnly}
                  edit={() => setEdit({ kind: "failure", original: route })}
                  detail={
                    route.action === "ask"
                      ? "Ask"
                      : route.action === "retry"
                        ? `Retry ${route.max}`
                        : `→ ${route.target} · max ${route.max}`
                  }
                />
                {!readOnly && (
                  <Button
                    size="sm"
                    variant="ghost"
                    disabled={blocked}
                    aria-label={`Remove route ${route.pattern}`}
                    onClick={() =>
                      apply({
                        op: "edit_failure_route",
                        node: node.id,
                        from: route.pattern,
                        pattern: route.pattern,
                        route: null,
                      })
                    }
                  >
                    <X size={16} />
                  </Button>
                )}
              </div>
            ))}
            {edit?.kind === "failure" && (
              <FailureForm {...{ node, peers, apply, cancel }} original={edit.original} />
            )}
          </section>
        </>
      )}
    </div>
  );
}
