import { Link } from "@tanstack/react-router";
import { Pause, Play, Plus, ShieldCheck, Trash2 } from "lucide-react";
import { Fragment, useState } from "react";
import { Sign, Stands } from "../../components/count/Sign";
import { Part } from "../../components/count/Total";
import {
  EmptyState,
  ErrorBanner,
  LoadingSkeleton,
  MaintenanceNotice,
} from "../../components/StateNotice";
import { Button, EvidenceDrawer, ModalDialog, TonePill } from "../../components/ui";
import { breakdownOf, exceptionsOf, totalOf } from "../../lib/breakdown";
import { formatRelativeAge, shortRunId } from "../../lib/format";
import { marked, markedAs } from "../../lib/marks";
import { useActiveProject } from "../../lib/project";
import { grouped } from "../../lib/words";
import { hasMinimumRole } from "../../protocol/client";
import type { MergeQueueItemState } from "../../protocol/generated";
import {
  useMaintenanceState,
  useMergeQueue,
  useMergeQueueMutations,
  useMergeQueueVerify,
} from "../../protocol/queries";

/** Whether the queue has nothing more to do with it. */
function isOver(state: MergeQueueItemState): boolean {
  return state === "merged" || state === "evicted";
}

export function MergeQueueTab() {
  const { activeProject } = useActiveProject();
  const { initQuery, maintenanceReason, workspaceReady } = useMaintenanceState();
  const mqQuery = useMergeQueue(activeProject ?? undefined, workspaceReady);
  const mutations = useMergeQueueMutations();

  const canMutate = hasMinimumRole(initQuery.data?.role, "runner");
  const [verifyItemId, setVerifyItemId] = useState<string | null>(null);
  const verifyQuery = useMergeQueueVerify(verifyItemId, workspaceReady);

  const [enqueueOpen, setEnqueueOpen] = useState(false);
  const [enqPr, setEnqPr] = useState("");
  const [enqRun, setEnqRun] = useState("");
  const [enqBranch, setEnqBranch] = useState("");
  const [enqSha, setEnqSha] = useState("");

  const [evictTarget, setEvictTarget] = useState<string | null>(null);
  const [evictReason, setEvictReason] = useState("");

  if (maintenanceReason) {
    return <MaintenanceNotice reason={maintenanceReason} />;
  }
  if (!workspaceReady || mqQuery.isLoading) {
    return <LoadingSkeleton rows={3} label="Loading merge queue" />;
  }
  if (mqQuery.isError) {
    return <ErrorBanner error={mqQuery.error} onRetry={() => void mqQuery.refetch()} />;
  }

  const status = mqQuery.data;
  const items = status?.items ?? [];
  const toMerge = breakdownOf(
    items
      .filter(({ state }) => !isOver(state))
      .map(({ state }) => marked("MergeQueueItemState", state)),
  );
  const parsedPrNumber = /^\d+$/.test(enqPr.trim())
    ? Number.parseInt(enqPr.trim(), 10)
    : Number.NaN;
  const prNumberValid = Number.isInteger(parsedPrNumber) && parsedPrNumber > 0;

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3 rounded-md border border-border-subtle bg-surface-base px-4 py-3">
        <div className="flex flex-wrap items-center gap-2.5 text-label">
          <span className="text-ink-muted">Mode:</span>
          <TonePill tone="info">{status?.mode ?? "direct"}</TonePill>
          {status?.paused ? <Stands of={markedAs("stopped")} /> : null}
          <span className="text-ink-muted tabular-nums">
            {grouped(totalOf(toMerge))} in the queue
            {exceptionsOf(toMerge).map((part) => (
              <Fragment key={part.mark}>
                {" · "}
                <Part of={part} />
              </Fragment>
            ))}
          </span>
        </div>
        {canMutate ? (
          <Button variant="secondary" size="sm" onClick={() => setEnqueueOpen(true)}>
            <Plus className="h-3.5 w-3.5" />
            Enqueue PR
          </Button>
        ) : null}
      </div>

      {mutations.pauseItem.isError ? <ErrorBanner error={mutations.pauseItem.error} /> : null}
      {mutations.resumeItem.isError ? <ErrorBanner error={mutations.resumeItem.error} /> : null}
      {!evictTarget && mutations.evictItem.isError ? (
        <ErrorBanner error={mutations.evictItem.error} />
      ) : null}

      {items.length === 0 ? (
        <EmptyState
          title="Merge queue is empty"
          description="Pull requests verified by a run appear here when queued for serialized rebase and rejudgment."
        />
      ) : (
        <ul className="divide-y divide-border-subtle rounded-md border border-border-subtle bg-surface-base">
          {items.map((item) => (
            <li
              key={item.item_id}
              className="flex flex-wrap items-center justify-between gap-3 px-4 py-3"
            >
              <div className="min-w-0 space-y-1">
                <div className="flex flex-wrap items-center gap-2">
                  <Stands of={marked("MergeQueueItemState", item.state)} />
                  <span className="font-mono text-code text-ink-primary">PR #{item.pr_number}</span>
                  <Link
                    to="/runs/$runId"
                    params={{ runId: item.run_id }}
                    className="font-mono text-caption text-tone-accent-fg hover:underline"
                  >
                    {shortRunId(item.run_id)}
                  </Link>
                  <span className="font-mono text-caption text-ink-muted">
                    {item.branch_name} → {item.target_branch}
                  </span>
                </div>
                <div className="flex flex-wrap items-center gap-3 text-caption text-ink-muted">
                  <span className="font-mono">{item.pr_head_sha.slice(0, 10)}</span>
                  <span>Updated {formatRelativeAge(item.updated_at_ms)}</span>
                  {item.requires_human_reapproval ? (
                    <TonePill tone="warning">re-approval required</TonePill>
                  ) : null}
                  {item.eviction_reason ? (
                    <span className="text-tone-danger-fg">{item.eviction_reason}</span>
                  ) : null}
                </div>
              </div>

              <div className="flex items-center gap-1.5">
                <Button variant="ghost" size="sm" onClick={() => setVerifyItemId(item.item_id)}>
                  <ShieldCheck className="h-3.5 w-3.5" />
                  Verify
                </Button>
                {canMutate && !isOver(item.state) ? (
                  item.state === "paused" ? (
                    <Button
                      variant="secondary"
                      size="sm"
                      disabled={mutations.resumeItem.isPending}
                      onClick={() => mutations.resumeItem.mutate({ item_id: item.item_id })}
                    >
                      <Play className="h-3.5 w-3.5" />
                      Resume
                    </Button>
                  ) : (
                    <Button
                      variant="secondary"
                      size="sm"
                      disabled={mutations.pauseItem.isPending}
                      onClick={() => mutations.pauseItem.mutate({ item_id: item.item_id })}
                    >
                      <Pause className="h-3.5 w-3.5" />
                      Pause
                    </Button>
                  )
                ) : null}
                {canMutate && !isOver(item.state) ? (
                  <Button
                    variant="ghost"
                    size="sm"
                    onClick={() => {
                      mutations.evictItem.reset();
                      setEvictTarget(item.item_id);
                      setEvictReason("");
                    }}
                  >
                    <Trash2 className="h-3.5 w-3.5 text-tone-danger-fg" />
                    Evict
                  </Button>
                ) : null}
              </div>
            </li>
          ))}
        </ul>
      )}

      <EvidenceDrawer
        open={Boolean(verifyItemId)}
        onOpenChange={(open) => {
          if (!open) setVerifyItemId(null);
        }}
        title={verifyItemId ? `Queue verification · ${verifyItemId}` : "Queue verification"}
        subtitle="Rejudgment receipt and transition trail"
        wide
      >
        {verifyQuery.isLoading ? (
          <LoadingSkeleton rows={3} label="Verifying queue item" />
        ) : verifyQuery.isError ? (
          <ErrorBanner error={verifyQuery.error} />
        ) : verifyQuery.data ? (
          <div className="space-y-4">
            <div className="flex items-center gap-2">
              <Sign of={verifyQuery.data.ok ? "done" : "failed"} />
              <span className="text-label text-ink-primary">
                {verifyQuery.data.ok ? "Verification passed" : "Verification problems detected"}
              </span>
            </div>
            {verifyQuery.data.problems.length > 0 ? (
              <ul className="list-disc pl-5 text-body text-tone-danger-fg space-y-1">
                {verifyQuery.data.problems.map((p) => (
                  <li key={p}>{p}</li>
                ))}
              </ul>
            ) : null}
            {verifyQuery.data.rejudgment_receipt ? (
              <div>
                <h3 className="text-label text-ink-primary">Rejudgment receipt</h3>
                <pre className="mt-1.5 overflow-x-auto rounded-md border border-border-subtle bg-surface-subtle p-3 font-mono text-code text-ink-body">
                  {JSON.stringify(verifyQuery.data.rejudgment_receipt, null, 2)}
                </pre>
              </div>
            ) : null}
            <div>
              <h3 className="text-label text-ink-primary">Queue events</h3>
              <ul className="mt-1.5 divide-y divide-border-subtle rounded-md border border-border-subtle">
                {verifyQuery.data.events.map((ev) => (
                  <li
                    key={ev.id}
                    className="px-3 py-2 text-caption text-ink-body flex justify-between gap-2"
                  >
                    <span className="font-mono text-ink-primary">{ev.kind}</span>
                    <span className="text-ink-muted">{formatRelativeAge(ev.at_ms)}</span>
                  </li>
                ))}
              </ul>
            </div>
          </div>
        ) : null}
      </EvidenceDrawer>

      <ModalDialog
        open={enqueueOpen}
        dismissDisabled={mutations.enqueue.isPending}
        onOpenChange={(open) => {
          if (!open && mutations.enqueue.isPending) {
            return;
          }
          setEnqueueOpen(open);
          if (!open) {
            mutations.enqueue.reset();
          }
        }}
        title="Enqueue pull request"
        footer={
          <>
            <Button
              variant="secondary"
              disabled={mutations.enqueue.isPending}
              onClick={() => {
                setEnqueueOpen(false);
                mutations.enqueue.reset();
              }}
            >
              Cancel
            </Button>
            <Button
              variant="primary"
              disabled={
                !prNumberValid ||
                !enqRun.trim() ||
                !enqBranch.trim() ||
                !enqSha.trim() ||
                mutations.enqueue.isPending
              }
              onClick={() => {
                if (!prNumberValid) return;
                mutations.enqueue.mutate(
                  {
                    pr_number: parsedPrNumber,
                    run_id: enqRun.trim(),
                    branch_name: enqBranch.trim(),
                    pr_head_sha: enqSha.trim(),
                    ...(activeProject ? { project_id: activeProject } : {}),
                  },
                  {
                    onSuccess: () => {
                      setEnqueueOpen(false);
                      setEnqPr("");
                      setEnqRun("");
                      setEnqBranch("");
                      setEnqSha("");
                    },
                  },
                );
              }}
            >
              Enqueue
            </Button>
          </>
        }
      >
        <div className="space-y-3">
          {mutations.enqueue.isError ? <ErrorBanner error={mutations.enqueue.error} /> : null}
          <Field label="PR number" value={enqPr} onChange={setEnqPr} placeholder="42" />
          <Field label="Run ID" value={enqRun} onChange={setEnqRun} placeholder="01J..." />
          <Field
            label="Branch name"
            value={enqBranch}
            onChange={setEnqBranch}
            placeholder="yunta/fix-auth"
          />
          <Field
            label="PR head SHA"
            value={enqSha}
            onChange={setEnqSha}
            placeholder="40-char commit SHA"
          />
        </div>
      </ModalDialog>

      <ModalDialog
        open={Boolean(evictTarget)}
        dismissDisabled={mutations.evictItem.isPending}
        onOpenChange={(open) => {
          if (!open && !mutations.evictItem.isPending) {
            setEvictTarget(null);
            mutations.evictItem.reset();
          }
        }}
        title="Evict from merge queue"
        description="Provide a concise reason recorded in the queue audit log."
        footer={
          <>
            <Button
              variant="secondary"
              disabled={mutations.evictItem.isPending}
              onClick={() => {
                setEvictTarget(null);
                mutations.evictItem.reset();
              }}
            >
              Cancel
            </Button>
            <Button
              variant="danger"
              disabled={!evictTarget || !evictReason.trim() || mutations.evictItem.isPending}
              onClick={() => {
                if (!evictTarget) return;
                mutations.evictItem.mutate(
                  { item_id: evictTarget, reason: evictReason.trim() },
                  { onSuccess: () => setEvictTarget(null) },
                );
              }}
            >
              Evict item
            </Button>
          </>
        }
      >
        <div className="space-y-3">
          {mutations.evictItem.isError ? <ErrorBanner error={mutations.evictItem.error} /> : null}
          <Field
            label="Eviction reason"
            value={evictReason}
            onChange={setEvictReason}
            placeholder="Superseded by newer PR"
          />
        </div>
      </ModalDialog>
    </div>
  );
}

function Field({
  label,
  value,
  onChange,
  placeholder,
}: {
  label: string;
  value: string;
  onChange: (val: string) => void;
  placeholder: string;
}) {
  return (
    <label className="block">
      <span className="text-label text-ink-primary">{label}</span>
      <input
        type="text"
        value={value}
        onChange={(e) => onChange(e.target.value)}
        placeholder={placeholder}
        className="mt-1 w-full rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 text-body text-ink-primary focus:border-border-focus focus:outline-none"
      />
    </label>
  );
}
