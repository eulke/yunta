import { useNavigate } from "@tanstack/react-router";
import { useState } from "react";
import { ErrorBanner } from "../../components/StateNotice";
import { Button, ModalDialog } from "../../components/ui";
import { useRunMutations, useWorkflows } from "../../protocol/queries";

export function StartRunDialog({
  open,
  onOpenChange,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const navigate = useNavigate();
  const workflowsQuery = useWorkflows();
  const { startRun } = useRunMutations();

  const workflows = workflowsQuery.data?.items ?? [];
  const [selectedWorkflow, setSelectedWorkflow] = useState("");
  const [request, setRequest] = useState("");
  const [askAlways, setAskAlways] = useState(false);

  const effectiveWorkflow = selectedWorkflow || workflows[0]?.name || "";

  const handleSubmit = (e: React.FormEvent) => {
    e.preventDefault();
    if (!effectiveWorkflow) {
      return;
    }
    startRun.mutate(
      {
        workflow: effectiveWorkflow,
        request: request.trim() || null,
        ask_always: askAlways,
      },
      {
        onSuccess: (run) => {
          setRequest("");
          setAskAlways(false);
          onOpenChange(false);
          void navigate({ to: "/runs/$runId", params: { runId: run.id } });
        },
      },
    );
  };

  return (
    <ModalDialog
      open={open}
      onOpenChange={onOpenChange}
      title="Start a run"
      description="Launch a workflow on the current repository."
      footer={
        <>
          <Button variant="secondary" onClick={() => onOpenChange(false)}>
            Cancel
          </Button>
          <Button
            variant="primary"
            disabled={!effectiveWorkflow || startRun.isPending}
            onClick={(e) => handleSubmit(e)}
          >
            {startRun.isPending ? "Starting…" : "Start run"}
          </Button>
        </>
      }
    >
      <form onSubmit={handleSubmit} className="space-y-4">
        {startRun.isError ? <ErrorBanner error={startRun.error} /> : null}

        <div>
          <label htmlFor="start-workflow" className="block text-label text-ink-primary">
            Workflow
          </label>
          <select
            id="start-workflow"
            value={effectiveWorkflow}
            onChange={(e) => setSelectedWorkflow(e.target.value)}
            className="mt-1.5 w-full rounded-sm border border-border-default bg-surface-base px-2.5 py-2 text-body text-ink-primary focus:border-border-focus focus:outline-none"
          >
            {workflows.map((wf) => (
              <option key={`${wf.name}:${JSON.stringify(wf.place)}`} value={wf.name}>
                {wf.name} — {wf.description}
              </option>
            ))}
          </select>
        </div>

        <div>
          <label htmlFor="start-request" className="block text-label text-ink-primary">
            Request
          </label>
          <textarea
            id="start-request"
            rows={4}
            value={request}
            onChange={(e) => setRequest(e.target.value)}
            placeholder="Describe the change or issue for this run…"
            className="mt-1.5 w-full rounded-sm border border-border-default bg-surface-base px-3 py-2 text-body text-ink-primary placeholder:text-ink-muted focus:border-border-focus focus:outline-none"
          />
        </div>

        <label className="flex items-center gap-2 text-body text-ink-body cursor-pointer">
          <input
            type="checkbox"
            checked={askAlways}
            onChange={(e) => setAskAlways(e.target.checked)}
            className="h-4 w-4 rounded-xs border-border-default accent-ctrl-primary-bg"
          />
          <span>Pause at every human gate</span>
        </label>
      </form>
    </ModalDialog>
  );
}
