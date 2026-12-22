import { useNavigate } from "@tanstack/react-router";
import {
  BookOpen,
  ExternalLink,
  FileText,
  RefreshCw,
  Search,
  Sparkles,
  XCircle,
} from "lucide-react";
import { useEffect, useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import {
  EmptyState,
  ErrorBanner,
  LoadingSkeleton,
  MaintenanceNotice,
  PolicyDisabledNotice,
} from "../../components/StateNotice";
import { Button, EvidenceDrawer, TonePill } from "../../components/ui";
import { formatRelativeAge } from "../../lib/format";
import { useActiveProject } from "../../lib/project";
import { hasMinimumRole, isFeatureDisabledError } from "../../protocol/client";
import type { KnowledgeSearchHit, LearningProposal } from "../../protocol/generated";
import {
  useKnowledgeDoc,
  useKnowledgeMutations,
  useKnowledgeSearch,
  useKnowledgeSources,
  useLearningProposals,
  useLearningSignals,
  useMaintenanceState,
  usePolicyStatus,
} from "../../protocol/queries";

export type KnowledgeTab = "sources" | "search" | "proposals";

export interface KnowledgeSearchParams {
  tab?: KnowledgeTab;
  q?: string;
}

function isSafeHttpUrl(raw: string | null | undefined): raw is string {
  if (!raw) return false;
  try {
    const u = new URL(raw);
    return u.protocol === "https:" || u.protocol === "http:";
  } catch {
    return false;
  }
}

function proposalTone(
  status: LearningProposal["status"],
): "info" | "success" | "warning" | "danger" | "neutral" {
  switch (status) {
    case "draft_pr_open":
      return "info";
    case "merged":
    case "evaluated_effective":
      return "success";
    case "evaluated_confounded":
      return "warning";
    case "reverted":
      return "danger";
    default:
      return "neutral";
  }
}

export function KnowledgePage({ search }: { search: KnowledgeSearchParams }) {
  const { activeProject } = useActiveProject();
  return <ProjectKnowledge key={activeProject} search={search} activeProject={activeProject} />;
}

function ProjectKnowledge({
  search,
  activeProject,
}: {
  search: KnowledgeSearchParams;
  activeProject: string | null;
}) {
  const navigate = useNavigate();
  const activeTab: KnowledgeTab = search.tab ?? "sources";

  const { initQuery, maintenanceReason, workspaceReady } = useMaintenanceState();
  const policyQuery = usePolicyStatus(workspaceReady);
  const sourcesQuery = useKnowledgeSources(workspaceReady, activeProject);
  const learningPolicyOff = policyQuery.data?.policy.learning_allowed === false;
  const proposalsQuery = useLearningProposals(workspaceReady && !learningPolicyOff);
  const signalsQuery = useLearningSignals(workspaceReady && !learningPolicyOff);
  const mutations = useKnowledgeMutations();

  const isAdmin = hasMinimumRole(initQuery.data?.role, "admin");
  const canApprove = hasMinimumRole(initQuery.data?.role, "approver");
  const learningDisabled = learningPolicyOff || isFeatureDisabledError(proposalsQuery.error);

  const [queryInput, setQueryInput] = useState(search.q ?? "");
  const [submittedQuery, setSubmittedQuery] = useState(search.q ?? "");

  useEffect(() => {
    const nextQ = search.q ?? "";
    setQueryInput(nextQ);
    setSubmittedQuery(nextQ);
  }, [search.q]);
  const [sourceFilter, setSourceFilter] = useState<string>("");
  const [drawerHit, setDrawerHit] = useState<{ source_id: string; path: string } | null>(null);
  const [docLineLimit, setDocLineLimit] = useState<number>(500);
  const [dismissTarget, setDismissTarget] = useState<LearningProposal | null>(null);
  const [syncMessage, setSyncMessage] = useState<string | null>(null);

  const searchQuery = useKnowledgeSearch(
    submittedQuery,
    sourceFilter || undefined,
    workspaceReady,
    activeProject,
  );
  const docQuery = useKnowledgeDoc(
    drawerHit
      ? {
          source_id: drawerHit.source_id,
          path: drawerHit.path,
          start_line: 1,
          max_lines: docLineLimit,
          ...(activeProject ? { project_id: activeProject } : {}),
        }
      : null,
    workspaceReady,
  );

  const sources = sourcesQuery.data?.sources ?? [];
  const proposals = proposalsQuery.data?.proposals ?? [];
  const clusters = signalsQuery.data?.clusters ?? [];
  const pending =
    !learningDisabled && proposalsQuery.isSuccess
      ? proposals
          .filter(
            (p) =>
              p.status === "draft_pr_open" &&
              sources.some((src) => src.source_id === p.target_source_id),
          )
          .sort((a, b) => b.created_at_ms - a.created_at_ms)[0]
      : undefined;

  const switchTab = (tab: KnowledgeTab) => {
    void navigate({
      to: "/knowledge",
      search: {
        tab,
        ...(tab === "search" && submittedQuery ? { q: submittedQuery } : {}),
      },
      replace: true,
    });
  };

  const handleSync = (sourceId?: string) => {
    setSyncMessage(null);
    mutations.sync.mutate(
      {
        ...(sourceId ? { source_id: sourceId } : {}),
        ...(activeProject ? { project_id: activeProject } : {}),
      },
      {
        onSuccess: (res) => {
          setSyncMessage(
            `Synced ${res.synced.length} ${res.synced.length === 1 ? "source" : "sources"}.`,
          );
        },
      },
    );
  };

  return (
    <main className="mx-auto w-full max-w-5xl px-4 py-7 md:px-9 md:py-9 space-y-5">
      <div className="flex flex-wrap items-end justify-between gap-4">
        <div>
          <h1 className="text-[1.625rem] font-semibold tracking-tight text-ink-primary">
            Knowledge
          </h1>
          <p className="mt-1 text-label text-ink-muted [overflow-wrap:anywhere]">
            Sources available to workflows in {activeProject || "this project"}.
          </p>
        </div>

        {!maintenanceReason && activeTab === "sources" && isAdmin ? (
          <Button
            variant="secondary"
            size="sm"
            disabled={mutations.sync.isPending}
            onClick={() => handleSync()}
          >
            <RefreshCw
              className={`h-3.5 w-3.5 ${mutations.sync.isPending ? "animate-spin" : ""}`}
            />
            <span>{mutations.sync.isPending ? "Syncing…" : "Sync all"}</span>
          </Button>
        ) : !maintenanceReason && activeTab === "proposals" && isAdmin && !learningDisabled ? (
          <Button
            variant="primary"
            size="sm"
            disabled={mutations.triggerLearning.isPending}
            onClick={() => mutations.triggerLearning.mutate({})}
          >
            <Sparkles className="h-3.5 w-3.5" />
            <span>
              {mutations.triggerLearning.isPending ? "Evaluating…" : "Run learning check"}
            </span>
          </Button>
        ) : null}
      </div>

      {/* Tablist */}
      <div
        role="tablist"
        aria-label="Knowledge views"
        className="flex items-center gap-1 border-b border-border-subtle"
      >
        {(
          [
            ["sources", `Sources (${sources.length})`],
            ["search", "Search"],
            ["proposals", `Learning proposals (${proposals.length})`],
          ] as const
        ).map(([tab, label]) => (
          <button
            key={tab}
            role="tab"
            type="button"
            aria-selected={activeTab === tab}
            onClick={() => switchTab(tab)}
            className={`border-b-2 px-3.5 py-2 text-label font-medium cursor-pointer ${
              activeTab === tab
                ? "border-tone-accent-solid text-ink-primary"
                : "border-transparent text-ink-muted hover:text-ink-primary"
            }`}
          >
            {label}
          </button>
        ))}
      </div>

      {syncMessage ? (
        <div
          role="status"
          className="border-l-2 border-tone-success-solid bg-tone-success-bg/40 px-3 py-2 text-label text-tone-success-fg"
        >
          {syncMessage}
        </div>
      ) : null}

      {mutations.sync.isError ? <ErrorBanner error={mutations.sync.error} /> : null}
      {mutations.triggerLearning.isError ? (
        <ErrorBanner error={mutations.triggerLearning.error} />
      ) : null}
      {!dismissTarget && mutations.dismissProposal.isError ? (
        <ErrorBanner error={mutations.dismissProposal.error} />
      ) : null}

      {maintenanceReason ? (
        <MaintenanceNotice reason={maintenanceReason} />
      ) : activeTab === "sources" ? (
        sourcesQuery.isError ? (
          <ErrorBanner error={sourcesQuery.error} onRetry={() => void sourcesQuery.refetch()} />
        ) : sourcesQuery.isLoading ? (
          <LoadingSkeleton rows={3} label="Loading knowledge sources" />
        ) : sources.length === 0 ? (
          <EmptyState
            title="No knowledge sources configured"
            description="Mount local directories, Git mirrors, or remote search endpoints in your project configuration."
          />
        ) : (
          <div className="space-y-6">
            <ul className="divide-y divide-border-subtle rounded-lg border border-border-subtle px-4 [overflow-wrap:anywhere]">
              {sources.map((src) => (
                <li
                  key={src.source_id}
                  className="flex flex-wrap items-start justify-between gap-4 py-4"
                >
                  <div className="min-w-0 space-y-1.5">
                    <div className="flex flex-wrap items-center gap-2">
                      <BookOpen className="h-4 w-4 text-ink-muted shrink-0" />
                      <span className="text-title3 text-ink-primary">{src.source_id}</span>
                      <TonePill tone="info">{src.kind}</TonePill>
                      {src.mode ? <TonePill tone="neutral">{src.mode}</TonePill> : null}
                      {src.required ? <TonePill tone="warning">required</TonePill> : null}
                    </div>
                    <p className="font-mono text-caption text-ink-muted break-all">
                      {src.location}
                    </p>
                    <div className="flex flex-wrap items-center gap-x-4 gap-y-1 text-caption text-ink-muted">
                      {src.git_ref ? (
                        <span>
                          ref: <span className="font-mono text-ink-body">{src.git_ref}</span>
                        </span>
                      ) : null}
                      {src.pinned_sha ? (
                        <span>
                          pinned:{" "}
                          <span className="font-mono text-ink-body">
                            {src.pinned_sha.slice(0, 12)}
                          </span>
                        </span>
                      ) : (
                        <span>status: ready</span>
                      )}
                      {src.allowed_projects && src.allowed_projects.length > 0 ? (
                        <span>projects: {src.allowed_projects.join(", ")}</span>
                      ) : null}
                      {src.allowed_groups && src.allowed_groups.length > 0 ? (
                        <span>groups: {src.allowed_groups.join(", ")}</span>
                      ) : null}
                      {typeof src.precedence === "number" ? (
                        <span>precedence: {src.precedence}</span>
                      ) : null}
                    </div>
                  </div>

                  {isAdmin ? (
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={mutations.sync.isPending}
                      onClick={() => handleSync(src.source_id)}
                    >
                      <RefreshCw className="h-3.5 w-3.5" />
                      <span>Sync now</span>
                    </Button>
                  ) : null}
                </li>
              ))}
            </ul>
            {pending && (
              <section className="space-y-3" aria-label="Learning proposal">
                <h2 className="text-title3 text-ink-primary">Learning proposal</h2>
                <div className="border-l-2 border-tone-accent-solid bg-tone-accent-bg/60 p-4 space-y-2 text-label [overflow-wrap:anywhere]">
                  <h3 className="font-semibold text-ink-primary">{pending.title}</h3>
                  <p>{pending.summary}</p>
                  <p className="text-caption text-ink-muted">
                    Draft PR · {pending.target_source_id} / {pending.target_path}
                  </p>
                  <div className="flex flex-wrap gap-4">
                    {isSafeHttpUrl(pending.pr_url) && (
                      <a
                        href={pending.pr_url}
                        target="_blank"
                        rel="noreferrer"
                        className="inline-flex items-center gap-1 text-tone-accent-fg hover:underline"
                      >
                        Inspect draft <ExternalLink className="size-3.5" />
                      </a>
                    )}
                    <button
                      type="button"
                      onClick={() => switchTab("proposals")}
                      className="text-tone-accent-fg cursor-pointer hover:underline"
                    >
                      Review proposals →
                    </button>
                  </div>
                </div>
              </section>
            )}
          </div>
        )
      ) : activeTab === "search" ? (
        <div className="space-y-4">
          <form
            className="flex flex-wrap items-center gap-2"
            onSubmit={(e) => {
              e.preventDefault();
              const trimmed = queryInput.trim();
              setSubmittedQuery(trimmed);
              void navigate({
                to: "/knowledge",
                search: { tab: "search", ...(trimmed ? { q: trimmed } : {}) },
                replace: true,
              });
            }}
          >
            <div className="relative min-w-[240px] flex-1">
              <Search className="pointer-events-none absolute left-3 top-1/2 h-4 w-4 -translate-y-1/2 text-ink-muted" />
              <input
                type="search"
                value={queryInput}
                onChange={(e) => setQueryInput(e.target.value)}
                placeholder="Search mounted docs, runbooks, and architecture notes…"
                aria-label="Search knowledge"
                className="w-full rounded-sm border border-border-default bg-surface-base py-2 pl-9 pr-3 text-body text-ink-primary placeholder:text-ink-muted focus:border-border-focus focus:outline-none"
              />
            </div>

            {sources.length > 0 ? (
              <select
                aria-label="Filter by source"
                value={sourceFilter}
                onChange={(e) => setSourceFilter(e.target.value)}
                className="rounded-sm border border-border-default bg-surface-base px-2.5 py-2 text-body text-ink-primary"
              >
                <option value="">All sources</option>
                {sources.map((s) => (
                  <option key={s.source_id} value={s.source_id}>
                    {s.source_id}
                  </option>
                ))}
              </select>
            ) : null}

            <Button type="submit" variant="primary" size="md">
              Search
            </Button>
          </form>

          {!submittedQuery ? (
            <EmptyState
              title="Search across mounted knowledge"
              description="Results respect your active project and group access controls."
            />
          ) : searchQuery.isLoading ? (
            <LoadingSkeleton rows={3} label="Searching knowledge" />
          ) : searchQuery.isError ? (
            <ErrorBanner error={searchQuery.error} onRetry={() => void searchQuery.refetch()} />
          ) : (searchQuery.data?.hits.length ?? 0) === 0 ? (
            <EmptyState
              title="No matching passages"
              description={`No documents matched “${submittedQuery}”.`}
            />
          ) : (
            <ul className="divide-y divide-border-subtle border-b border-border-subtle">
              {(searchQuery.data?.hits ?? []).map((hit: KnowledgeSearchHit) => (
                <li
                  key={`${hit.source_id}:${hit.path}:${hit.score}:${hit.snippet.slice(0, 32)}`}
                  className="py-3.5 space-y-1.5"
                >
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <button
                      type="button"
                      onClick={() => {
                        setDocLineLimit(500);
                        setDrawerHit({ source_id: hit.source_id, path: hit.path });
                      }}
                      className="inline-flex items-center gap-2 text-left font-mono text-code font-medium text-tone-accent-fg hover:underline cursor-pointer"
                    >
                      <FileText className="h-4 w-4 shrink-0" />
                      <span>{hit.path}</span>
                    </button>
                    <div className="flex items-center gap-2 text-caption text-ink-muted">
                      <TonePill tone="neutral">{hit.source_id}</TonePill>
                      {hit.pinned_sha ? (
                        <span className="font-mono">{hit.pinned_sha.slice(0, 8)}</span>
                      ) : null}
                      <span className="font-mono tabular-nums">score {hit.score.toFixed(2)}</span>
                    </div>
                  </div>
                  <p className="text-body text-ink-body line-clamp-3 whitespace-pre-wrap">
                    {hit.snippet}
                  </p>
                </li>
              ))}
            </ul>
          )}
        </div>
      ) : (
        <div className="space-y-5">
          {learningDisabled ? (
            <div className="max-w-[72ch]">
              <PolicyDisabledNotice
                title="Learning proposals are disabled"
                reason={
                  learningPolicyOff
                    ? "Organization policy turns automated learning proposals off."
                    : "Automated learning proposals are disabled in project settings."
                }
              />
            </div>
          ) : proposalsQuery.isLoading ? (
            <LoadingSkeleton rows={3} label="Loading learning proposals" />
          ) : proposalsQuery.isError ? (
            <ErrorBanner
              error={proposalsQuery.error}
              onRetry={() => void proposalsQuery.refetch()}
            />
          ) : proposals.length === 0 ? (
            <EmptyState
              title="No learning proposals open"
              description="Recurring failure patterns across delivered runs will open reviewable draft pull requests here."
            />
          ) : (
            <ul className="divide-y divide-border-subtle border-b border-border-subtle">
              {proposals.map((prop) => (
                <li
                  key={prop.proposal_id}
                  className="flex flex-wrap items-start justify-between gap-4 py-4"
                >
                  <div className="min-w-0 flex-1 space-y-1.5">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="text-title3 text-ink-primary">{prop.title}</span>
                      <TonePill tone={proposalTone(prop.status)}>
                        {prop.status.replaceAll("_", " ")}
                      </TonePill>
                      {prop.requires_human_judge_review ? (
                        <TonePill tone="warning">judge review required</TonePill>
                      ) : null}
                    </div>
                    <p className="text-body text-ink-body max-w-[72ch]">{prop.summary}</p>
                    <div className="flex flex-wrap items-center gap-x-4 gap-y-1 text-caption text-ink-muted font-mono">
                      <span>
                        {prop.target_source_id}:{prop.target_path}
                      </span>
                      <span>cluster {prop.cluster_key}</span>
                      <span>{formatRelativeAge(prop.created_at_ms)}</span>
                    </div>
                  </div>

                  <div className="flex items-center gap-2 shrink-0">
                    {isSafeHttpUrl(prop.pr_url) ? (
                      <a
                        href={prop.pr_url}
                        target="_blank"
                        rel="noopener noreferrer"
                        className="inline-flex items-center gap-1.5 rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 text-label text-ink-primary hover:bg-ctrl-highlight"
                      >
                        <span>{prop.pr_number ? `Draft PR #${prop.pr_number}` : "Open PR"}</span>
                        <ExternalLink className="h-3.5 w-3.5 text-ink-muted" />
                      </a>
                    ) : null}
                    {canApprove && prop.status === "draft_pr_open" ? (
                      <Button
                        variant="ghost"
                        size="sm"
                        onClick={() => {
                          mutations.dismissProposal.reset();
                          setDismissTarget(prop);
                        }}
                      >
                        <XCircle className="h-3.5 w-3.5" />
                        <span>Dismiss</span>
                      </Button>
                    ) : null}
                  </div>
                </li>
              ))}
            </ul>
          )}

          {!learningDisabled && clusters.length > 0 ? (
            <section className="space-y-2 pt-4">
              <h2 className="text-title3 text-ink-primary">Observed signal clusters</h2>
              <ul className="divide-y divide-border-subtle border-b border-border-subtle">
                {clusters.map((c) => (
                  <li
                    key={c.cluster_key}
                    className="flex flex-wrap items-center justify-between gap-2 py-2.5 text-body"
                  >
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="font-mono text-code text-ink-primary">{c.area}</span>
                      <TonePill tone="neutral">{c.failure_kind}</TonePill>
                    </div>
                    <span className="font-mono text-caption text-ink-muted tabular-nums">
                      {c.signal_count} signals · {c.sample_runs.length} runs
                    </span>
                  </li>
                ))}
              </ul>
            </section>
          ) : null}
        </div>
      )}

      {/* Evidence Drawer for viewing full knowledge documents */}
      <EvidenceDrawer
        open={Boolean(drawerHit)}
        onOpenChange={(open) => {
          if (!open) setDrawerHit(null);
        }}
        title={drawerHit?.path ?? "Document"}
        {...(drawerHit ? { subtitle: `Source ${drawerHit.source_id}` } : {})}
        wide
      >
        {docQuery.isLoading ? (
          <LoadingSkeleton rows={4} label="Loading document" />
        ) : docQuery.isError ? (
          <ErrorBanner error={docQuery.error} />
        ) : docQuery.data ? (
          <div className="space-y-3">
            <div className="flex flex-wrap items-center justify-between gap-2 text-caption text-ink-muted font-mono">
              <span>
                Lines {docQuery.data.start_line}–{docQuery.data.end_line} of{" "}
                {docQuery.data.total_lines}
              </span>
              {docQuery.data.pinned_sha ? <span>sha {docQuery.data.pinned_sha}</span> : null}
            </div>
            <pre className="overflow-x-auto rounded-sm border border-border-subtle bg-surface-subtle p-3.5 font-mono text-code text-ink-body whitespace-pre-wrap">
              {docQuery.data.content}
            </pre>
            {docQuery.data.end_line < docQuery.data.total_lines ? (
              <div className="flex flex-wrap items-center gap-2">
                <Button
                  variant="secondary"
                  size="sm"
                  onClick={() =>
                    setDocLineLimit((prev) => Math.min(docQuery.data.total_lines, prev + 500))
                  }
                >
                  Load more lines
                </Button>
                <Button
                  variant="ghost"
                  size="sm"
                  onClick={() => setDocLineLimit(docQuery.data.total_lines)}
                >
                  Load all ({docQuery.data.total_lines} lines)
                </Button>
              </div>
            ) : null}
          </div>
        ) : null}
      </EvidenceDrawer>

      {/* Confirm modal before dismissing a learning proposal */}
      <ConfirmModal
        open={Boolean(dismissTarget)}
        onOpenChange={(open) => {
          if (!open) {
            setDismissTarget(null);
            mutations.dismissProposal.reset();
          }
        }}
        title="Dismiss learning proposal?"
        description={
          dismissTarget
            ? `Dismiss “${dismissTarget.title}” and start its cooldown window before the cluster can propose again.`
            : ""
        }
        confirmLabel="Dismiss proposal"
        confirmTone="danger"
        busy={mutations.dismissProposal.isPending}
        onConfirm={() => {
          if (!dismissTarget) return;
          mutations.dismissProposal.mutate(
            { proposal_id: dismissTarget.proposal_id },
            { onSuccess: () => setDismissTarget(null) },
          );
        }}
      >
        {mutations.dismissProposal.isError ? (
          <ErrorBanner error={mutations.dismissProposal.error} />
        ) : null}
      </ConfirmModal>
    </main>
  );
}
