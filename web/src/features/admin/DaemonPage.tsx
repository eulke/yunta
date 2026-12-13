import { RefreshCw, Server, Square, Stethoscope } from "lucide-react";
import { useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { Button, TonePill } from "../../components/ui";
import { formatUptime } from "../../lib/format";
import { hasMinimumRole } from "../../protocol/client";
import type { DiagnoseBundle } from "../../protocol/generated";
import { useAdminMutations, useDaemonStatus, useInitialize } from "../../protocol/queries";

export function DaemonPage() {
  const initQuery = useInitialize();
  const statusQuery = useDaemonStatus();
  const mutations = useAdminMutations();
  const canAdmin = hasMinimumRole(initQuery.data?.role, "admin");

  const [diagnoseBundle, setDiagnoseBundle] = useState<DiagnoseBundle | null>(null);
  const [confirmAction, setConfirmAction] = useState<"restart" | "stop" | null>(null);

  const status = statusQuery.data;

  return (
    <main className="mx-auto w-full max-w-4xl px-4 py-7 md:px-9 md:py-9 space-y-5">
      <div className="flex flex-wrap items-end justify-between gap-3">
        <div>
          <p className="text-caption font-medium uppercase tracking-wider text-ink-muted">
            Operations
          </p>
          <h1 className="mt-1 text-title1 text-ink-primary">Daemon</h1>
          <p className="mt-1 text-body text-ink-muted">
            Control-plane runtime status, confinement backend, and redacted diagnostics.
          </p>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <Button variant="secondary" size="sm" onClick={() => void statusQuery.refetch()}>
            <RefreshCw className="h-3.5 w-3.5" />
            Refresh
          </Button>
          {canAdmin ? (
            <>
              <Button
                variant="secondary"
                size="sm"
                disabled={mutations.diagnose.isPending}
                onClick={() =>
                  mutations.diagnose.mutate(undefined, {
                    onSuccess: (bundle) => setDiagnoseBundle(bundle),
                  })
                }
              >
                <Stethoscope className="h-3.5 w-3.5" />
                Run diagnose
              </Button>
              <Button variant="secondary" size="sm" onClick={() => setConfirmAction("restart")}>
                Restart
              </Button>
              <Button variant="danger" size="sm" onClick={() => setConfirmAction("stop")}>
                <Square className="h-3.5 w-3.5" />
                Stop
              </Button>
            </>
          ) : null}
        </div>
      </div>

      {statusQuery.isError ? (
        <ErrorBanner error={statusQuery.error} onRetry={() => void statusQuery.refetch()} />
      ) : null}
      {mutations.diagnose.isError ? <ErrorBanner error={mutations.diagnose.error} /> : null}
      {mutations.restartDaemon.isError ? (
        <ErrorBanner error={mutations.restartDaemon.error} />
      ) : null}
      {mutations.stopDaemon.isError ? <ErrorBanner error={mutations.stopDaemon.error} /> : null}

      {statusQuery.isLoading ? (
        <LoadingSkeleton rows={3} label="Loading daemon status" />
      ) : status ? (
        <section className="rounded-md border border-border-subtle bg-surface-base p-5 space-y-4">
          <div className="flex flex-wrap items-center gap-2.5">
            <Server className="h-4 w-4 text-tone-success-fg" />
            <h2 className="text-title3 text-ink-primary">yunta {status.version}</h2>
            <TonePill tone="success">{status.sandbox_backend}</TonePill>
            <span className="text-caption text-ink-muted tabular-nums">
              uptime {formatUptime(status.uptime_secs)}
            </span>
          </div>

          <dl className="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-3 text-body">
            <MetricCell label="Live runs" value={String(status.live_runs)} />
            <MetricCell label="Waiting runs" value={String(status.waiting_runs)} />
            <MetricCell label="Active clients" value={String(status.active_clients ?? 0)} />
            <MetricCell
              label="Failed webhook deliveries"
              value={String(status.failed_deliveries ?? 0)}
            />
            <MetricCell label="Socket" value={status.socket_path} mono />
            {status.build_id ? <MetricCell label="Build ID" value={status.build_id} mono /> : null}
          </dl>
        </section>
      ) : null}

      {diagnoseBundle ? (
        <section className="rounded-md border border-border-subtle bg-surface-base p-5 space-y-3">
          <h2 className="text-title3 text-ink-primary">Redacted diagnostics</h2>
          <p className="text-caption text-ink-muted">
            Version {diagnoseBundle.version} · sandbox {diagnoseBundle.sandbox_backend} ·{" "}
            {diagnoseBundle.daemon_log_tail.length} recent log lines
          </p>
          <pre className="max-h-72 overflow-auto rounded-sm bg-surface-subtle p-3 font-mono text-caption text-ink-body">
            {diagnoseBundle.daemon_log_tail.join("\n") || "No log lines recorded."}
          </pre>
        </section>
      ) : null}

      <ConfirmModal
        open={confirmAction !== null}
        onOpenChange={(open) => {
          if (!open) setConfirmAction(null);
        }}
        title={confirmAction === "restart" ? "Restart daemon" : "Stop daemon"}
        description={
          confirmAction === "restart"
            ? "Parks active runs cleanly and requests a daemon restart."
            : "Stops the daemon process. Your browser session will disconnect until it is started again."
        }
        confirmLabel={confirmAction === "restart" ? "Restart daemon" : "Stop daemon"}
        confirmTone="danger"
        busy={mutations.restartDaemon.isPending || mutations.stopDaemon.isPending}
        onConfirm={() => {
          if (confirmAction === "restart") {
            mutations.restartDaemon.mutate(undefined, { onSuccess: () => setConfirmAction(null) });
          } else if (confirmAction === "stop") {
            mutations.stopDaemon.mutate(undefined, { onSuccess: () => setConfirmAction(null) });
          }
        }}
      >
        <p>Confirm this administrative operation.</p>
      </ConfirmModal>
    </main>
  );
}

function MetricCell({
  label,
  value,
  mono = false,
}: {
  label: string;
  value: string;
  mono?: boolean;
}) {
  return (
    <div className="rounded-sm border border-border-subtle bg-surface-subtle p-3">
      <dt className="text-caption text-ink-muted">{label}</dt>
      <dd
        className={`mt-0.5 text-body text-ink-primary truncate ${mono ? "font-mono text-code" : "font-medium tabular-nums"}`}
        title={value}
      >
        {value}
      </dd>
    </div>
  );
}
