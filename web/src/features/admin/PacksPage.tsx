import { Boxes, Plus, RefreshCw, ShieldCheck, Trash2 } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import {
  EmptyState,
  ErrorBanner,
  LoadingSkeleton,
  MaintenanceNotice,
} from "../../components/StateNotice";
import { Button, ModalDialog, TonePill } from "../../components/ui";
import { useActiveProject } from "../../lib/project";
import { hasMinimumRole } from "../../protocol/client";
import type { PackSummary } from "../../protocol/generated";
import { useAdminMutations, useMaintenanceState, usePacks } from "../../protocol/queries";

interface ScopedPack {
  pack: PackSummary;
  global: boolean;
}

export function PacksPage() {
  const { activeProject } = useActiveProject();
  const { initQuery, maintenanceReason, workspaceReady } = useMaintenanceState();
  const projectPacksQuery = usePacks(false, workspaceReady, activeProject);
  const globalPacksQuery = usePacks(true, workspaceReady);
  const mutations = useAdminMutations();
  const canAdmin = hasMinimumRole(initQuery.data?.role, "admin") && !maintenanceReason;

  const [addOpen, setAddOpen] = useState(false);
  const [addSource, setAddSource] = useState("");
  const [addGlobal, setAddGlobal] = useState(false);
  const [auditResult, setAuditResult] = useState<{
    scope: "project" | "global";
    project: string | null;
    ok: boolean;
    detail: string;
  } | null>(null);
  const [removeTarget, setRemoveTarget] = useState<{ name: string; global: boolean } | null>(null);
  const auditGenRef = useRef(0);

  const invalidateAuditState = () => {
    auditGenRef.current += 1;
    setAuditResult(null);
  };

  const resetAuditPack = mutations.auditPack.reset;
  useEffect(() => {
    auditGenRef.current += 1;
    resetAuditPack();
    setAuditResult((prev) =>
      prev && prev.scope === "project" && prev.project !== activeProject ? null : prev,
    );
  }, [activeProject, resetAuditPack]);

  const projectPacks = projectPacksQuery.data?.items ?? [];
  const globalPacks = globalPacksQuery.data?.items ?? [];
  const scopedPacks: ScopedPack[] = [
    ...projectPacks.map((pack) => ({ pack, global: false })),
    ...globalPacks.map((pack) => ({ pack, global: true })),
  ];
  const isLoading = projectPacksQuery.isLoading || globalPacksQuery.isLoading;

  const runScopeAudit = (global: boolean) => {
    const auditedProject = global ? null : activeProject;
    const gen = ++auditGenRef.current;
    mutations.auditPack.mutate(
      {
        global,
        ...(auditedProject ? { project: auditedProject } : {}),
      },
      {
        onSuccess: (res) => {
          if (auditGenRef.current !== gen) {
            return;
          }
          setAuditResult({
            scope: global ? "global" : "project",
            project: auditedProject,
            ok: res.ok,
            detail: res.detail ?? (res.ok ? "clean" : "findings reported"),
          });
        },
      },
    );
  };

  const closeAddModal = () => {
    if (mutations.addPack.isPending) {
      return;
    }
    setAddOpen(false);
    mutations.addPack.reset();
  };

  const visibleAuditResult =
    auditResult && (auditResult.scope === "global" || auditResult.project === activeProject)
      ? auditResult
      : null;

  return (
    <main className="mx-auto w-full max-w-4xl px-4 py-7 md:px-9 md:py-9 space-y-5">
      <div className="flex flex-wrap items-end justify-between gap-3">
        <div>
          <p className="text-caption font-medium uppercase tracking-wider text-ink-muted">
            Operations
          </p>
          <h1 className="mt-1 text-title1 text-ink-primary">Packs</h1>
          <p className="mt-1 text-body text-ink-muted">
            Installed workflow packs available to this repository and user profile.
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          {!maintenanceReason && projectPacks.length > 0 ? (
            <Button
              variant="secondary"
              size="sm"
              disabled={mutations.auditPack.isPending}
              onClick={() => runScopeAudit(false)}
            >
              <ShieldCheck className="h-3.5 w-3.5" />
              Audit project packs
            </Button>
          ) : null}
          {!maintenanceReason && globalPacks.length > 0 ? (
            <Button
              variant="secondary"
              size="sm"
              disabled={mutations.auditPack.isPending}
              onClick={() => runScopeAudit(true)}
            >
              <ShieldCheck className="h-3.5 w-3.5" />
              Audit global packs
            </Button>
          ) : null}
          {canAdmin ? (
            <Button variant="primary" size="sm" onClick={() => setAddOpen(true)}>
              <Plus className="h-3.5 w-3.5" />
              Add pack
            </Button>
          ) : null}
        </div>
      </div>

      {projectPacksQuery.isError ? (
        <ErrorBanner
          error={projectPacksQuery.error}
          onRetry={() => void projectPacksQuery.refetch()}
        />
      ) : null}
      {globalPacksQuery.isError ? (
        <ErrorBanner
          error={globalPacksQuery.error}
          onRetry={() => void globalPacksQuery.refetch()}
        />
      ) : null}
      {mutations.auditPack.isError ? <ErrorBanner error={mutations.auditPack.error} /> : null}
      {mutations.updatePack.isError ? <ErrorBanner error={mutations.updatePack.error} /> : null}

      {visibleAuditResult ? (
        <div
          role="status"
          className={`rounded-md border px-4 py-3 text-body ${
            visibleAuditResult.ok
              ? "border-tone-success-border bg-tone-success-bg text-tone-success-fg"
              : "border-tone-warning-border bg-tone-warning-bg text-tone-warning-fg"
          }`}
        >
          <strong>Audit ({visibleAuditResult.scope} scope):</strong> {visibleAuditResult.detail}
        </div>
      ) : null}

      {maintenanceReason ? (
        <MaintenanceNotice reason={maintenanceReason} />
      ) : isLoading ? (
        <LoadingSkeleton rows={3} label="Loading packs" />
      ) : scopedPacks.length === 0 ? (
        <EmptyState
          title="No packs installed"
          description="Install a workflow pack from a local directory path to add workflows."
        />
      ) : (
        <ul className="divide-y divide-border-subtle rounded-md border border-border-subtle bg-surface-base">
          {scopedPacks.map(({ pack, global }) => (
            <li
              key={`${global ? "global" : "project"}:${pack.name}:${pack.source}`}
              className="flex flex-wrap items-center justify-between gap-3 px-4 py-3.5"
            >
              <div className="min-w-0 space-y-1">
                <div className="flex flex-wrap items-center gap-2">
                  <Boxes className="h-4 w-4 text-ink-muted" />
                  <span className="text-title3 text-ink-primary">{pack.name}</span>
                  <TonePill tone="neutral">{pack.version}</TonePill>
                  <TonePill tone={global ? "info" : "accent"}>
                    {global ? "global" : "project"}
                  </TonePill>
                  <span className="text-caption text-ink-muted">by {pack.publisher}</span>
                </div>
                <p className="font-mono text-caption text-ink-muted truncate">{pack.source}</p>
                {pack.manifest.description ? (
                  <p className="text-body text-ink-body">{pack.manifest.description}</p>
                ) : null}
              </div>

              {canAdmin ? (
                <div className="flex items-center gap-1.5">
                  <Button
                    variant="ghost"
                    size="sm"
                    disabled={mutations.updatePack.isPending}
                    onClick={() => {
                      invalidateAuditState();
                      mutations.updatePack.mutate(
                        {
                          name: pack.name,
                          source: pack.source,
                          global,
                          yes: true,
                          ...(!global && activeProject ? { project: activeProject } : {}),
                        },
                        { onSuccess: () => invalidateAuditState() },
                      );
                    }}
                  >
                    <RefreshCw className="h-3.5 w-3.5" />
                    Update
                  </Button>
                  <Button
                    variant="ghost"
                    size="sm"
                    onClick={() => {
                      mutations.removePack.reset();
                      setRemoveTarget({ name: pack.name, global });
                    }}
                  >
                    <Trash2 className="h-3.5 w-3.5 text-tone-danger-fg" />
                    Remove
                  </Button>
                </div>
              ) : null}
            </li>
          ))}
        </ul>
      )}

      <ModalDialog
        open={addOpen}
        dismissDisabled={mutations.addPack.isPending}
        onOpenChange={(open) => {
          if (open) {
            setAddOpen(true);
          } else {
            closeAddModal();
          }
        }}
        title="Add workflow pack"
        description="Install from a local pack directory path."
        footer={
          <>
            <Button
              variant="secondary"
              disabled={mutations.addPack.isPending}
              onClick={closeAddModal}
            >
              Cancel
            </Button>
            <Button
              variant="primary"
              disabled={!addSource.trim() || mutations.addPack.isPending}
              onClick={() => {
                invalidateAuditState();
                mutations.addPack.mutate(
                  {
                    source: addSource.trim(),
                    global: addGlobal,
                    yes: true,
                    ...(!addGlobal && activeProject ? { project: activeProject } : {}),
                  },
                  {
                    onSuccess: () => {
                      setAddSource("");
                      setAddOpen(false);
                      mutations.addPack.reset();
                      invalidateAuditState();
                    },
                  },
                );
              }}
            >
              Install pack
            </Button>
          </>
        }
      >
        <div className="space-y-3">
          {mutations.addPack.isError ? <ErrorBanner error={mutations.addPack.error} /> : null}
          <label className="block">
            <span className="text-label text-ink-primary">Local pack path</span>
            <input
              type="text"
              value={addSource}
              onChange={(e) => setAddSource(e.target.value)}
              placeholder="/path/to/pack or packs/fragua"
              className="mt-1 w-full rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 text-body text-ink-primary"
            />
          </label>
          <label className="flex items-center gap-2 text-body text-ink-body cursor-pointer">
            <input
              type="checkbox"
              checked={addGlobal}
              onChange={(e) => setAddGlobal(e.target.checked)}
              className="h-4 w-4 accent-ctrl-primary-bg"
            />
            <span>Install globally in user profile</span>
          </label>
        </div>
      </ModalDialog>

      <ConfirmModal
        open={Boolean(removeTarget)}
        onOpenChange={(open) => {
          if (!open) {
            setRemoveTarget(null);
            mutations.removePack.reset();
          }
        }}
        title={`Remove ${removeTarget?.global ? "global " : ""}pack ${removeTarget?.name ?? ""}`}
        confirmLabel="Remove pack"
        confirmTone="danger"
        busy={mutations.removePack.isPending}
        onConfirm={() => {
          if (!removeTarget) return;
          invalidateAuditState();
          mutations.removePack.mutate(
            {
              name: removeTarget.name,
              global: removeTarget.global,
              yes: true,
              ...(!removeTarget.global && activeProject ? { project: activeProject } : {}),
            },
            {
              onSuccess: () => {
                setRemoveTarget(null);
                invalidateAuditState();
              },
            },
          );
        }}
      >
        {mutations.removePack.isError ? <ErrorBanner error={mutations.removePack.error} /> : null}
        <p>Workflows provided by this pack will no longer appear in new run forms.</p>
      </ConfirmModal>
    </main>
  );
}
