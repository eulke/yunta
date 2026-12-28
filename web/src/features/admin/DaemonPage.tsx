import {
  AlertTriangle,
  Check,
  Database,
  Lock,
  RefreshCw,
  Server,
  Square,
  Stethoscope,
} from "lucide-react";
import { useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { Button, type SemanticTone, TonePill } from "../../components/ui";
import { formatUptime } from "../../lib/format";
import { counted } from "../../lib/words";
import { hasMinimumRole } from "../../protocol/client";
import type {
  DaemonNoticeTone,
  DiagnoseBundle,
  MigrationApplyResult,
  MigrationDomain,
  MigrationRisk,
  PendingMigrationView,
} from "../../protocol/generated";
import {
  useAdminMutations,
  useMaintenanceState,
  useMigrationApplyMutation,
  useMigrationPlan,
} from "../../protocol/queries";

const DOMAIN_LABELS: Record<MigrationDomain, string> = {
  store_schema: "store schema",
  store_projections: "store projections",
  policy_state: "policy state",
  config_yaml: "config YAML",
  workflow_yaml: "workflow YAML",
  packs_lock: "packs lock",
};

const RISK_META: Record<MigrationRisk, { label: string; tone: SemanticTone }> = {
  derived_rebuild: { label: "derived rebuild", tone: "info" },
  schema_repair: { label: "schema repair", tone: "warning" },
  policy_reset: { label: "policy reset", tone: "danger" },
  user_file_edit: { label: "config edit", tone: "neutral" },
};

const NOTICE_CLASSES: Record<DaemonNoticeTone, string> = {
  problem: "border-tone-danger-border bg-tone-danger-bg/50 text-tone-danger-fg",
  warning: "border-tone-warning-border bg-tone-warning-bg/50 text-tone-warning-fg",
  note: "border-tone-info-border bg-tone-info-bg/50 text-tone-info-fg",
};

export function DaemonPage() {
  const {
    initQuery,
    daemonStatusQuery: statusQuery,
    authenticated,
    maintenanceReason,
  } = useMaintenanceState();
  const migrationPlanQuery = useMigrationPlan(undefined, authenticated);
  const applyMigrations = useMigrationApplyMutation();
  const mutations = useAdminMutations();
  const canAdmin = hasMinimumRole(initQuery.data?.role, "admin");

  const [diagnoseBundle, setDiagnoseBundle] = useState<DiagnoseBundle | null>(null);
  const [confirmAction, setConfirmAction] = useState<"restart" | "stop" | null>(null);
  const [confirmMigrationScope, setConfirmMigrationScope] = useState<
    "blocking" | "advisory" | null
  >(null);
  const [appliedResult, setAppliedResult] = useState<MigrationApplyResult | null>(null);

  const status = statusQuery.data;
  const plan = migrationPlanQuery.data;
  const pendingItems = plan?.items ?? [];
  const blockingItems = pendingItems.filter((item) => item.severity === "blocking");
  const advisoryItems = pendingItems.filter((item) => item.severity === "advisory");

  const selectedMigrations: PendingMigrationView[] =
    confirmMigrationScope === "blocking"
      ? blockingItems
      : confirmMigrationScope === "advisory"
        ? advisoryItems
        : [];
  const migrationRevisionKey = selectedMigrations
    .map((item) => `${item.id}:${item.expected_revision ?? ""}`)
    .join("|");
  const selectedBackupPaths = Array.from(
    new Set(
      selectedMigrations
        .map((item) => item.backup_path)
        .filter((p): p is string => typeof p === "string" && p.length > 0),
    ),
  );

  const handleConfirmApply = () => {
    if (selectedMigrations.length === 0 || !confirmMigrationScope) {
      return;
    }
    const expectedRevisions: Record<string, string> = {};
    for (const item of selectedMigrations) {
      if (item.expected_revision) {
        expectedRevisions[item.id] = item.expected_revision;
      }
    }
    applyMigrations.mutate(
      {
        ids: selectedMigrations.map((item) => item.id),
        include_advisory: confirmMigrationScope === "advisory",
        ...(Object.keys(expectedRevisions).length > 0
          ? { expected_revisions: expectedRevisions }
          : {}),
      },
      {
        onSuccess: (result) => {
          setAppliedResult(result);
          setConfirmMigrationScope(null);
        },
      },
    );
  };

  return (
    <main className="mx-auto w-full max-w-4xl px-4 py-7 md:px-9 md:py-9 space-y-5">
      <div className="flex flex-wrap items-end justify-between gap-3">
        <div>
          <p className="text-caption font-medium uppercase tracking-wider text-ink-muted">
            Operations
          </p>
          <h1 className="mt-1 text-title1 text-ink-primary">Daemon</h1>
          <p className="mt-1 text-body text-ink-muted">
            Control-plane runtime status, storage and configuration migrations, and redacted
            diagnostics.
          </p>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <Button
            variant="secondary"
            size="sm"
            onClick={() => {
              void statusQuery.refetch();
              void migrationPlanQuery.refetch();
            }}
          >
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
              <Button
                variant="secondary"
                size="sm"
                disabled={Boolean(maintenanceReason)}
                title={
                  maintenanceReason
                    ? "Apply blocking migrations before restarting the daemon"
                    : "Restart daemon"
                }
                onClick={() => setConfirmAction("restart")}
              >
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
      {confirmAction === null && mutations.restartDaemon.isError ? (
        <ErrorBanner error={mutations.restartDaemon.error} />
      ) : null}
      {confirmAction === null && mutations.stopDaemon.isError ? (
        <ErrorBanner error={mutations.stopDaemon.error} />
      ) : null}

      {statusQuery.isLoading ? (
        <LoadingSkeleton rows={3} label="Loading daemon status" />
      ) : status ? (
        <section className="rounded-md border border-border-subtle bg-surface-base p-5 space-y-4">
          <div className="flex flex-wrap items-center gap-2.5">
            <Server
              className={`h-4 w-4 ${maintenanceReason ? "text-tone-warning-fg" : "text-tone-success-fg"}`}
            />
            <h2 className="text-title3 text-ink-primary">yunta {status.version}</h2>
            <TonePill tone="success">{status.sandbox_backend}</TonePill>
            {maintenanceReason ? <TonePill tone="warning">Maintenance Mode</TonePill> : null}
            <span className="text-caption text-ink-muted tabular-nums">
              uptime {formatUptime(status.uptime_secs)}
            </span>
          </div>

          {maintenanceReason ? (
            <div
              role="status"
              className="flex items-start gap-2 rounded-sm border border-tone-warning-border bg-tone-warning-bg/50 px-3 py-2 text-body text-tone-warning-fg"
            >
              <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
              <p className="break-words">{maintenanceReason}</p>
            </div>
          ) : null}

          {(status.notices ?? []).map((notice) => (
            <div
              key={notice.text}
              role={notice.tone === "problem" ? "alert" : "status"}
              className={`flex items-start gap-2 rounded-sm border px-3 py-2 text-body ${NOTICE_CLASSES[notice.tone]}`}
            >
              <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
              <div className="space-y-1 break-words">
                <p>{notice.text}</p>
                {notice.fix ? <p className="text-ink-muted">fix: {notice.fix}</p> : null}
              </div>
            </div>
          ))}

          <dl className="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-3 text-body">
            <MetricCell label="Live runs" value={String(status.live_runs)} />
            <MetricCell label="Runs waiting for an answer" value={String(status.waiting_runs)} />
            <MetricCell label="Active clients" value={String(status.active_clients ?? 0)} />
            <MetricCell
              label="Failed webhook deliveries"
              value={String(status.failed_deliveries ?? 0)}
            />
            <MetricCell label="Socket" value={status.socket_path || "remote"} mono />
            {status.build_id ? <MetricCell label="Build ID" value={status.build_id} mono /> : null}
          </dl>
        </section>
      ) : null}

      <section
        aria-label="Storage and config migrations"
        className="rounded-md border border-border-subtle bg-surface-base p-5 space-y-4"
      >
        <div className="flex flex-wrap items-start justify-between gap-3">
          <div className="space-y-1">
            <div className="flex flex-wrap items-center gap-2">
              <Database className="h-4 w-4 text-ink-muted" />
              <h2 className="text-title3 text-ink-primary">Storage &amp; Config Migrations</h2>
              {plan ? (
                plan.maintenance_mode ? (
                  <TonePill tone="warning">Maintenance Mode</TonePill>
                ) : blockingItems.length > 0 ? (
                  <TonePill tone="danger">Blocking updates</TonePill>
                ) : pendingItems.length > 0 ? (
                  <TonePill tone="info">Advisory updates</TonePill>
                ) : (
                  <TonePill tone="success">Up to date</TonePill>
                )
              ) : null}
            </div>
            {plan ? (
              <p className="font-mono text-caption text-ink-muted tabular-nums">
                Schema {plan.schema_version} / {plan.supported_schema_version} · Projections{" "}
                {plan.projection_version} / {plan.supported_projection_version}
              </p>
            ) : null}
          </div>

          {canAdmin && pendingItems.length > 0 ? (
            <div className="flex flex-wrap items-center gap-2">
              {blockingItems.length > 0 ? (
                <Button
                  variant="primary"
                  size="sm"
                  disabled={applyMigrations.isPending}
                  onClick={() => {
                    applyMigrations.reset();
                    setConfirmMigrationScope("blocking");
                  }}
                >
                  Apply blocking migrations
                </Button>
              ) : null}
              {advisoryItems.length > 0 ? (
                <Button
                  variant={blockingItems.length === 0 ? "primary" : "secondary"}
                  size="sm"
                  disabled={applyMigrations.isPending}
                  onClick={() => {
                    applyMigrations.reset();
                    setConfirmMigrationScope("advisory");
                  }}
                >
                  Apply advisory migrations
                </Button>
              ) : null}
            </div>
          ) : null}
        </div>

        {appliedResult ? (
          <div
            role="status"
            className="space-y-1 border-l-2 border-tone-success-solid bg-tone-success-bg/40 px-3 py-2 text-body text-tone-success-fg"
          >
            <div className="flex items-center gap-2 font-medium">
              <Check className="h-4 w-4 shrink-0" />
              <span>
                {appliedResult.maintenance_cleared
                  ? "Migrations applied and Maintenance Mode cleared."
                  : `Applied ${appliedResult.applied.length} ${appliedResult.applied.length === 1 ? "migration" : "migrations"}.`}
              </span>
            </div>
            {appliedResult.applied.map((item) => (
              <p key={item.id} className="text-caption break-words">
                <span className="font-mono">{item.id}</span>: {item.detail}
                {item.backup_path ? (
                  <>
                    {" "}
                    (backup: <span className="font-mono break-all">{item.backup_path}</span>)
                  </>
                ) : null}
              </p>
            ))}
          </div>
        ) : null}

        {applyMigrations.isError ? <ErrorBanner error={applyMigrations.error} /> : null}

        {migrationPlanQuery.isError ? (
          <ErrorBanner
            error={migrationPlanQuery.error}
            onRetry={() => void migrationPlanQuery.refetch()}
          />
        ) : migrationPlanQuery.isLoading ? (
          <LoadingSkeleton rows={2} label="Loading migration plan" />
        ) : pendingItems.length === 0 ? (
          <p className="text-body text-ink-muted">
            No pending storage or configuration migrations.
          </p>
        ) : (
          <div className="space-y-3">
            {!canAdmin ? (
              <div
                role="status"
                className="flex items-start gap-2.5 rounded-sm border border-tone-info-border bg-tone-info-bg/60 p-3 text-body text-tone-info-fg"
              >
                <Lock className="mt-0.5 h-4 w-4 shrink-0" />
                <div className="min-w-0 space-y-1">
                  <p className="font-medium">
                    Read-only view. Administrator role is required to apply migrations.
                  </p>
                  <p className="text-caption">
                    Ask an administrator to run{" "}
                    <code className="rounded-xs bg-surface-base px-1.5 py-0.5 font-mono text-ink-primary">
                      {blockingItems.length === 0 && advisoryItems.length > 0
                        ? "yunta migrate --apply --include-advisory"
                        : "yunta migrate --apply"}
                    </code>{" "}
                    from the host or sign in with an Admin session.
                  </p>
                </div>
              </div>
            ) : null}

            <ul className="space-y-3">
              {pendingItems.map((item) => {
                const riskMeta = RISK_META[item.risk];
                return (
                  <li
                    key={item.id}
                    className="rounded-sm border border-border-subtle bg-surface-subtle/50 p-4 space-y-2.5"
                  >
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="font-mono text-code font-medium text-ink-primary break-all">
                        {item.id}
                      </span>
                      <TonePill tone={item.severity === "blocking" ? "danger" : "info"}>
                        {item.severity}
                      </TonePill>
                      <TonePill tone={riskMeta.tone}>{riskMeta.label}</TonePill>
                      <TonePill tone="neutral">{DOMAIN_LABELS[item.domain]}</TonePill>
                      {!item.reversible ? <TonePill tone="warning">irreversible</TonePill> : null}
                    </div>

                    <p className="text-body text-ink-primary">{item.summary}</p>

                    <dl className="grid grid-cols-1 gap-2 sm:grid-cols-2 text-caption">
                      <div className="min-w-0">
                        <dt className="text-ink-muted">Target</dt>
                        <dd className="font-mono text-ink-primary break-all">{item.target}</dd>
                      </div>
                      {item.backup_path ? (
                        <div className="min-w-0">
                          <dt className="text-ink-muted">Backup path</dt>
                          <dd className="font-mono text-ink-primary break-all">
                            {item.backup_path}
                          </dd>
                        </div>
                      ) : null}
                      {item.expected_revision ? (
                        <div className="min-w-0">
                          <dt className="text-ink-muted">Expected revision</dt>
                          <dd className="font-mono text-ink-primary">
                            {item.expected_revision.slice(0, 12)}
                          </dd>
                        </div>
                      ) : null}
                    </dl>

                    {item.preview ? (
                      <pre className="max-h-56 overflow-auto rounded-sm border border-border-subtle bg-surface-base p-3 font-mono text-caption text-ink-body whitespace-pre-wrap break-words">
                        {item.preview}
                      </pre>
                    ) : null}
                  </li>
                );
              })}
            </ul>
          </div>
        )}
      </section>

      {diagnoseBundle ? (
        <section className="rounded-md border border-border-subtle bg-surface-base p-5 space-y-3">
          <h2 className="text-title3 text-ink-primary">Redacted diagnostics</h2>
          <p className="text-caption text-ink-muted">
            Version {diagnoseBundle.version} · sandbox {diagnoseBundle.sandbox_backend} ·{" "}
            {counted(diagnoseBundle.daemon_log_tail.length, "recent log line", "recent log lines")}
          </p>
          <pre className="max-h-72 overflow-auto rounded-sm bg-surface-subtle p-3 font-mono text-caption text-ink-body">
            {diagnoseBundle.daemon_log_tail.join("\n") || "No log lines recorded."}
          </pre>
        </section>
      ) : null}

      <ConfirmModal
        open={confirmMigrationScope !== null}
        onOpenChange={(open) => {
          if (!open) setConfirmMigrationScope(null);
        }}
        title={
          confirmMigrationScope === "blocking"
            ? "Apply blocking migrations?"
            : "Apply advisory migrations?"
        }
        description={
          confirmMigrationScope === "blocking"
            ? "Creates a verified backup when applicable, applies pending recovery steps, and transitions the daemon back to Ready mode."
            : "Applies the selected configuration updates using compare-and-swap revision checks."
        }
        confirmLabel={
          confirmMigrationScope === "blocking"
            ? "Confirm apply blocking migrations"
            : "Confirm apply advisory migrations"
        }
        confirmTone={confirmMigrationScope === "blocking" ? "danger" : "primary"}
        busy={applyMigrations.isPending}
        disabled={selectedMigrations.length === 0}
        revisionKey={migrationRevisionKey}
        onConfirm={handleConfirmApply}
      >
        <div className="space-y-3">
          {applyMigrations.isError ? <ErrorBanner error={applyMigrations.error} /> : null}
          {selectedBackupPaths.length > 0 ? (
            <div className="rounded-sm border border-tone-info-border bg-tone-info-bg/50 p-3 text-caption text-tone-info-fg space-y-1">
              <p className="font-medium">Backup path before write:</p>
              {selectedBackupPaths.map((bp) => (
                <p key={bp} className="font-mono break-all">
                  {bp}
                </p>
              ))}
            </div>
          ) : null}
          <ul className="space-y-1.5 text-caption">
            {selectedMigrations.map((item) => (
              <li
                key={item.id}
                className="rounded-sm border border-border-subtle bg-surface-subtle px-2.5 py-2"
              >
                <p className="font-mono font-medium text-ink-primary break-all">{item.id}</p>
                <p className="text-ink-muted">{item.summary}</p>
                <p className="font-mono text-ink-muted break-all">{item.target}</p>
              </li>
            ))}
          </ul>
        </div>
      </ConfirmModal>

      <ConfirmModal
        open={confirmAction !== null}
        onOpenChange={(open) => {
          if (!open) {
            setConfirmAction(null);
            mutations.restartDaemon.reset();
            mutations.stopDaemon.reset();
          }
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
        {confirmAction === "restart" && mutations.restartDaemon.isError ? (
          <ErrorBanner error={mutations.restartDaemon.error} />
        ) : null}
        {confirmAction === "stop" && mutations.stopDaemon.isError ? (
          <ErrorBanner error={mutations.stopDaemon.error} />
        ) : null}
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
    <div className="min-w-0 rounded-sm border border-border-subtle bg-surface-subtle p-3">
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
