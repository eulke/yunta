import { Download, Plus } from "lucide-react";
import { useState } from "react";
import { Button, ModalDialog } from "../../components/ui";
import { defaultDetailForNodeKind, type WorkflowEditOp } from "../../lib/domainWasm";

const kinds = [
  ["agent", "Agent", "Prompt", "Run a confined agent session"],
  ["tasks", "Tasks", "Prompt", "Work through a plan in parallel"],
  ["gate", "Gate", "Message", "Ask for review or approval"],
  ["command", "Command", "Command name", "Run a registered command"],
  ["pull_request", "Pull request", "Title", "Open or update a pull request"],
  ["call", "Call", "Workflow", "Invoke a reusable workflow"],
] as const;

export function AddNode({
  open,
  onOpenChange,
  disabled,
  ids,
  apply,
  error,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  disabled: boolean;
  ids: string[];
  apply: (edit: WorkflowEditOp) => boolean;
  error: string | null;
}) {
  const [name, setName] = useState("");
  const [kind, setKind] = useState<(typeof kinds)[number]>(kinds[0]);
  const [detail, setDetail] = useState(() => defaultDetailForNodeKind(kind[0]));
  const id = name.trim();
  const issue = !name
    ? null
    : ids.includes(id)
      ? "That node ID is already in use."
      : id === "start" || id === "end"
        ? "The engine reserves start and end."
        : !/^[a-z][a-z0-9-]{0,47}$/.test(id)
          ? "Start with a lowercase letter. Use up to 48 lowercase letters, digits or hyphens."
          : null;
  const ready = !disabled && !!id && !issue && !!detail.trim();
  return (
    <>
      <Button variant="secondary" size="sm" disabled={disabled} onClick={() => onOpenChange(true)}>
        <Plus size={14} />
        Add node
      </Button>
      <ModalDialog title="Add workflow node" open={open} onOpenChange={onOpenChange}>
        <form
          className="studio-new space-y-3"
          onSubmit={(e) => {
            e.preventDefault();
            if (!ready || !apply({ op: "add_node", kind: kind[0], id, detail: detail.trim() }))
              return;
            setName("");
            setDetail(defaultDetailForNodeKind(kind[0]));
            onOpenChange(false);
          }}
        >
          <label>
            Node ID
            <input
              required
              autoComplete="off"
              value={name}
              aria-label="New node id"
              aria-invalid={!!issue}
              placeholder="review-docs"
              onChange={(e) => setName(e.target.value)}
            />
          </label>
          {issue && (
            <p role="alert" className="text-tone-danger-fg">
              {issue}
            </p>
          )}
          <fieldset className="grid grid-cols-2 gap-2">
            <legend className="sr-only">Node type</legend>
            {kinds.map((item) => (
              <button
                type="button"
                key={item[0]}
                aria-pressed={kind === item}
                onClick={() => {
                  if (kind === item) return;
                  setKind(item);
                  setDetail(defaultDetailForNodeKind(item[0]));
                }}
              >
                <b>{item[1]}</b>
                <span>{item[3]}</span>
              </button>
            ))}
          </fieldset>
          <label>
            {kind[2]}
            <textarea
              required
              rows={2}
              value={detail}
              onChange={(e) => setDetail(e.target.value)}
            />
          </label>
          {error && !issue && (
            <p role="alert" className="text-tone-danger-fg">
              {error}
            </p>
          )}
          <div className="flex justify-end gap-2">
            <Button onClick={() => onOpenChange(false)}>Cancel</Button>
            <Button type="submit" variant="primary" disabled={!ready}>
              Insert {kind[0]} node
            </Button>
          </div>
        </form>
      </ModalDialog>
    </>
  );
}

export function DownloadSource({ name, source }: { name: string; source: string }) {
  return (
    <Button
      size="sm"
      aria-label="Download YAML"
      title="Download YAML"
      disabled={!source}
      onClick={() => {
        const link = document.createElement("a");
        link.href = URL.createObjectURL(new Blob([source], { type: "application/yaml" }));
        link.download = `${name.split("/").at(-1)}.yaml`;
        link.click();
        URL.revokeObjectURL(link.href);
      }}
    >
      <Download size={14} />
      <span>YAML</span>
    </Button>
  );
}
