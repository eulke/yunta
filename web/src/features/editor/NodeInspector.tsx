import { ArrowDown, ArrowUp, Link2, Plus, Trash2, Unlink } from "lucide-react";
import { useEffect, useState } from "react";
import { Button, TonePill } from "../../components/ui";
import type { WasmDiagnostic, WasmGraphNode, WorkflowEditOp } from "../../lib/domainWasm";

export interface NodeInspectorProps {
  node: WasmGraphNode | null;
  allNodeIds: readonly string[];
  faults: readonly WasmDiagnostic[];
  readOnly: boolean;
  onApplyEdit: (op: WorkflowEditOp) => void;
}

export function NodeInspector({
  node,
  allNodeIds,
  faults,
  readOnly,
  onApplyEdit,
}: NodeInspectorProps) {
  const [renameDraft, setRenameDraft] = useState("");
  const [keyName, setKeyName] = useState("description");
  const [keyValue, setKeyValue] = useState("");
  const [connectFrom, setConnectFrom] = useState("");
  const [optId, setOptId] = useState("");
  const [optLabel, setOptLabel] = useState("");
  const [optTo, setOptTo] = useState("");
  const [optMax, setOptMax] = useState("");
  const [routeKey, setRouteKey] = useState("");
  const [routeTarget, setRouteTarget] = useState("");

  useEffect(() => {
    setRenameDraft(node?.id ?? "");
    setConnectFrom("");
    setOptId("");
    setOptLabel("");
    setOptTo("");
    setOptMax("");
    setRouteKey(node?.options[0]?.id ?? "*");
    setRouteTarget("");
  }, [node?.id, node?.options]);

  if (!node) {
    return (
      <div className="space-y-4 p-4 text-body">
        <div>
          <h2 className="text-title3 text-ink-primary">Workflow properties</h2>
          <p className="mt-1 text-caption text-ink-muted">
            Select a node on the canvas to inspect and edit it, or edit workflow-level keys below.
          </p>
        </div>

        {!readOnly ? (
          <form
            className="space-y-2.5 border-t border-border-subtle pt-4"
            onSubmit={(e) => {
              e.preventDefault();
              if (!keyName.trim()) return;
              onApplyEdit({
                op: "set_key",
                node: null,
                key: keyName.trim(),
                value: keyValue,
              });
              setKeyValue("");
            }}
          >
            <p className="text-caption font-medium text-ink-muted">Set workflow root key</p>
            <input
              type="text"
              value={keyName}
              onChange={(e) => setKeyName(e.target.value)}
              placeholder="description"
              aria-label="Root key name"
              className="w-full rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 font-mono text-code text-ink-primary"
            />
            <input
              type="text"
              value={keyValue}
              onChange={(e) => setKeyValue(e.target.value)}
              placeholder="Value…"
              aria-label="Root key value"
              className="w-full rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 text-body text-ink-primary"
            />
            <div className="flex items-center gap-2">
              <Button type="submit" variant="secondary" size="sm" disabled={!keyName.trim()}>
                Set key
              </Button>
              <Button
                variant="ghost"
                size="sm"
                disabled={!keyName.trim()}
                onClick={() => onApplyEdit({ op: "remove_key", node: null, key: keyName.trim() })}
              >
                Remove key
              </Button>
            </div>
          </form>
        ) : null}
      </div>
    );
  }

  const otherNodes = allNodeIds.filter((id) => id !== node.id);

  return (
    <div className="space-y-5 p-4 text-body">
      {/* Node header */}
      <div className="flex items-start justify-between gap-2 border-b border-border-subtle pb-3">
        <div className="min-w-0">
          <div className="flex items-center gap-2">
            <h2 className="truncate font-mono text-title3 text-ink-primary">{node.id}</h2>
            <TonePill tone="info">{node.kind}</TonePill>
            {node.standby ? <TonePill tone="warning">standby</TonePill> : null}
          </div>
          <p className="mt-0.5 font-mono text-caption text-ink-muted">
            lines {node.start_line}–{node.end_line}
          </p>
        </div>
        {!readOnly ? (
          <Button
            variant="danger"
            size="sm"
            aria-label={`Remove node ${node.id}`}
            onClick={() => onApplyEdit({ op: "remove_node", id: node.id })}
          >
            <Trash2 className="h-3.5 w-3.5" />
          </Button>
        ) : null}
      </div>

      {/* Diagnostics on this node */}
      {faults.length > 0 ? (
        <div
          role="alert"
          className="space-y-1 rounded-sm border border-tone-danger-border bg-tone-danger-bg/50 p-2.5 text-caption text-tone-danger-fg"
        >
          {faults.map((f) => (
            <p key={`${f.rule}:${f.start_line}:${f.message}`}>
              <span className="font-mono">[{f.rule}]</span> {f.message}
            </p>
          ))}
        </div>
      ) : null}

      {/* Rename node (RenameNode) */}
      {!readOnly ? (
        <form
          className="space-y-1.5"
          onSubmit={(e) => {
            e.preventDefault();
            const next = renameDraft.trim();
            if (!next || next === node.id) return;
            onApplyEdit({ op: "rename_node", from: node.id, to: next });
          }}
        >
          <label
            htmlFor="inspector-rename"
            className="block text-caption font-medium text-ink-muted"
          >
            Node ID
          </label>
          <div className="flex items-center gap-2">
            <input
              id="inspector-rename"
              type="text"
              value={renameDraft}
              onChange={(e) => setRenameDraft(e.target.value)}
              className="min-w-0 flex-1 rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 font-mono text-code text-ink-primary"
            />
            <Button
              type="submit"
              variant="secondary"
              size="sm"
              disabled={!renameDraft.trim() || renameDraft.trim() === node.id}
            >
              Rename
            </Button>
          </div>
        </form>
      ) : null}

      {/* Dependencies (`after`: Connect / Disconnect) */}
      <div className="space-y-2 border-t border-border-subtle pt-4">
        <p className="text-caption font-medium text-ink-muted">Runs after</p>
        {node.after.length === 0 ? (
          <p className="text-caption text-ink-muted">No explicit after dependencies.</p>
        ) : (
          <ul className="space-y-1">
            {node.after.map((dep) => (
              <li
                key={dep}
                className="flex items-center justify-between rounded-sm border border-border-subtle bg-surface-subtle px-2.5 py-1 font-mono text-code"
              >
                <span>{dep}</span>
                {!readOnly ? (
                  <button
                    type="button"
                    aria-label={`Disconnect ${dep}`}
                    onClick={() => onApplyEdit({ op: "disconnect", from: dep, to: node.id })}
                    className="p-0.5 text-ink-muted hover:text-tone-danger-fg cursor-pointer"
                  >
                    <Unlink className="h-3.5 w-3.5" />
                  </button>
                ) : null}
              </li>
            ))}
          </ul>
        )}
        {!readOnly && otherNodes.length > 0 ? (
          <div className="flex items-center gap-2">
            <select
              aria-label="Add upstream node"
              value={connectFrom}
              onChange={(e) => setConnectFrom(e.target.value)}
              className="min-w-0 flex-1 rounded-sm border border-border-default bg-surface-base px-2 py-1.5 font-mono text-code text-ink-primary"
            >
              <option value="">Select upstream node…</option>
              {otherNodes
                .filter((id) => !node.after.includes(id))
                .map((id) => (
                  <option key={id} value={id}>
                    {id}
                  </option>
                ))}
            </select>
            <Button
              variant="secondary"
              size="sm"
              disabled={!connectFrom}
              onClick={() => {
                if (!connectFrom) return;
                onApplyEdit({ op: "connect", from: connectFrom, to: node.id });
                setConnectFrom("");
              }}
            >
              <Link2 className="h-3.5 w-3.5" />
              <span>Connect</span>
            </Button>
          </div>
        ) : null}
      </div>

      {/* Gate options (AddOption / RemoveOption / MoveOption / SetRoute / RemoveRoute) */}
      {node.kind === "gate" ? (
        <div className="space-y-2.5 border-t border-border-subtle pt-4">
          <p className="text-caption font-medium text-ink-muted">Gate options</p>
          {node.options.length > 0 ? (
            <ul className="space-y-1.5">
              {node.options.map((opt, idx) => (
                <li
                  key={opt.id}
                  className="flex items-center justify-between gap-2 rounded-sm border border-border-subtle bg-surface-subtle px-2.5 py-1.5 text-caption"
                >
                  <div className="min-w-0">
                    <span className="font-mono font-medium text-ink-primary">{opt.id}</span>
                    <span className="mx-1.5 text-ink-muted">·</span>
                    <span className="text-ink-body">{opt.label}</span>
                    {opt.to ? (
                      <span className="ml-1.5 font-mono text-tone-accent-fg">→ {opt.to}</span>
                    ) : null}
                  </div>
                  {!readOnly ? (
                    <div className="flex items-center gap-1 shrink-0">
                      <button
                        type="button"
                        aria-label={`Move option ${opt.id} up`}
                        disabled={idx === 0}
                        onClick={() =>
                          onApplyEdit({
                            op: "move_option",
                            gate: node.id,
                            id: opt.id,
                            index: idx - 1,
                          })
                        }
                        className="p-0.5 text-ink-muted hover:text-ink-primary disabled:opacity-35 cursor-pointer"
                      >
                        <ArrowUp className="h-3.5 w-3.5" />
                      </button>
                      <button
                        type="button"
                        aria-label={`Move option ${opt.id} down`}
                        disabled={idx === node.options.length - 1}
                        onClick={() =>
                          onApplyEdit({
                            op: "move_option",
                            gate: node.id,
                            id: opt.id,
                            index: idx + 1,
                          })
                        }
                        className="p-0.5 text-ink-muted hover:text-ink-primary disabled:opacity-35 cursor-pointer"
                      >
                        <ArrowDown className="h-3.5 w-3.5" />
                      </button>
                      <button
                        type="button"
                        aria-label={`Remove option ${opt.id}`}
                        onClick={() =>
                          onApplyEdit({ op: "remove_option", gate: node.id, id: opt.id })
                        }
                        className="p-0.5 text-ink-muted hover:text-tone-danger-fg cursor-pointer"
                      >
                        <Trash2 className="h-3.5 w-3.5" />
                      </button>
                    </div>
                  ) : null}
                </li>
              ))}
            </ul>
          ) : null}

          {!readOnly ? (
            <form
              className="grid grid-cols-2 gap-2 pt-1"
              onSubmit={(e) => {
                e.preventDefault();
                if (!optId.trim() || !optLabel.trim()) return;
                const parsedMax = optMax.trim() ? Number.parseInt(optMax.trim(), 10) : null;
                const validMax =
                  parsedMax !== null &&
                  Number.isInteger(parsedMax) &&
                  parsedMax >= 1 &&
                  parsedMax <= 0xffffffff
                    ? parsedMax
                    : null;
                onApplyEdit({
                  op: "add_option",
                  gate: node.id,
                  id: optId.trim(),
                  label: optLabel.trim(),
                  to: optTo || null,
                  max: validMax,
                });
                setOptId("");
                setOptLabel("");
                setOptTo("");
                setOptMax("");
              }}
            >
              <input
                type="text"
                value={optId}
                onChange={(e) => setOptId(e.target.value)}
                placeholder="Option id"
                aria-label="New option id"
                className="rounded-sm border border-border-default bg-surface-base px-2 py-1 font-mono text-code text-ink-primary"
              />
              <input
                type="text"
                value={optLabel}
                onChange={(e) => setOptLabel(e.target.value)}
                placeholder="Label"
                aria-label="New option label"
                className="rounded-sm border border-border-default bg-surface-base px-2 py-1 text-caption text-ink-primary"
              />
              <select
                aria-label="Option target node"
                value={optTo}
                onChange={(e) => setOptTo(e.target.value)}
                className="rounded-sm border border-border-default bg-surface-base px-2 py-1 font-mono text-code text-ink-primary"
              >
                <option value="">No route target</option>
                {otherNodes.map((id) => (
                  <option key={id} value={id}>
                    → {id}
                  </option>
                ))}
              </select>
              <input
                type="number"
                min={1}
                value={optMax}
                onChange={(e) => setOptMax(e.target.value)}
                placeholder="Max rounds"
                aria-label="Max rounds"
                className="rounded-sm border border-border-default bg-surface-base px-2 py-1 font-mono text-code text-ink-primary"
              />
              <div className="col-span-2">
                <Button
                  type="submit"
                  variant="secondary"
                  size="sm"
                  disabled={!optId.trim() || !optLabel.trim()}
                >
                  <Plus className="h-3.5 w-3.5" />
                  <span>Add option</span>
                </Button>
              </div>
            </form>
          ) : null}
        </div>
      ) : null}

      {/* Route editor (SetRoute / RemoveRoute for gate options or on_failure) */}
      {!readOnly && otherNodes.length > 0 ? (
        <div className="space-y-2 border-t border-border-subtle pt-4">
          <p className="text-caption font-medium text-ink-muted">Route (option or failure key)</p>
          <div className="grid grid-cols-2 gap-2">
            <input
              type="text"
              value={routeKey}
              onChange={(e) => setRouteKey(e.target.value)}
              placeholder="option or *"
              aria-label="Option or failure key"
              className="rounded-sm border border-border-default bg-surface-base px-2 py-1.5 font-mono text-code text-ink-primary"
            />
            <select
              aria-label="Route destination"
              value={routeTarget}
              onChange={(e) => setRouteTarget(e.target.value)}
              className="rounded-sm border border-border-default bg-surface-base px-2 py-1.5 font-mono text-code text-ink-primary"
            >
              <option value="">Target node…</option>
              {otherNodes.map((id) => (
                <option key={id} value={id}>
                  {id}
                </option>
              ))}
            </select>
          </div>
          <div className="flex items-center gap-2">
            <Button
              variant="secondary"
              size="sm"
              disabled={!routeKey.trim() || !routeTarget}
              onClick={() =>
                onApplyEdit({
                  op: "set_route",
                  node: node.id,
                  option_or_failure: routeKey.trim(),
                  to: routeTarget,
                })
              }
            >
              Set route
            </Button>
            <Button
              variant="ghost"
              size="sm"
              disabled={!routeKey.trim()}
              onClick={() =>
                onApplyEdit({
                  op: "remove_route",
                  node: node.id,
                  option_or_failure: routeKey.trim(),
                })
              }
            >
              Remove route
            </Button>
          </div>
        </div>
      ) : null}

      {/* Node key editor (SetKey / RemoveKey) */}
      {!readOnly ? (
        <form
          className="space-y-2 border-t border-border-subtle pt-4"
          onSubmit={(e) => {
            e.preventDefault();
            if (!keyName.trim()) return;
            onApplyEdit({
              op: "set_key",
              node: node.id,
              key: keyName.trim(),
              value: keyValue,
            });
            setKeyValue("");
          }}
        >
          <p className="text-caption font-medium text-ink-muted">Set or remove node key</p>
          <div className="grid grid-cols-2 gap-2">
            <input
              type="text"
              value={keyName}
              onChange={(e) => setKeyName(e.target.value)}
              placeholder="runner, ask, standby…"
              aria-label="Node key name"
              className="rounded-sm border border-border-default bg-surface-base px-2 py-1.5 font-mono text-code text-ink-primary"
            />
            <input
              type="text"
              value={keyValue}
              onChange={(e) => setKeyValue(e.target.value)}
              placeholder="value"
              aria-label="Node key value"
              className="rounded-sm border border-border-default bg-surface-base px-2 py-1.5 text-caption text-ink-primary"
            />
          </div>
          <div className="flex items-center gap-2">
            <Button type="submit" variant="secondary" size="sm" disabled={!keyName.trim()}>
              Set key
            </Button>
            <Button
              variant="ghost"
              size="sm"
              disabled={!keyName.trim()}
              onClick={() => onApplyEdit({ op: "remove_key", node: node.id, key: keyName.trim() })}
            >
              Remove key
            </Button>
          </div>
        </form>
      ) : null}
    </div>
  );
}
