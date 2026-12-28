import { Link, useBlocker, useNavigate } from "@tanstack/react-router";
import {
  AlertTriangle,
  Check,
  ChevronRight,
  Eye,
  GitBranch,
  Lock,
  Monitor,
  Palette,
  RefreshCw,
  Save,
  Shield,
  Wrench,
} from "lucide-react";
import { Switch, Tabs } from "radix-ui";
import { useContext, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { ErrorBanner, LoadingSkeleton, MaintenanceNotice } from "../../components/StateNotice";
import { Button, ModalDialog, TonePill } from "../../components/ui";
import { loadDomainWasm } from "../../lib/domainWasm";
import { formatTokens } from "../../lib/format";
import { type HighlightedToken, highlightCodeLines } from "../../lib/highlighter";
import { useActiveProject, useProjectSwitchGuard } from "../../lib/project";
import { type DensityPreference, type ThemePreference, useTheme } from "../../lib/theme";
import {
  extractConflictFoundSha,
  hasMinimumRole,
  isConflictError,
  YuntaRpcError,
} from "../../protocol/client";
import type {
  Config,
  ConfigSourceView,
  ExpectedRevision,
  OrgPolicy,
  PendingMigrationView,
  ResolvedWorkspaceNames,
} from "../../protocol/generated";
import {
  useAdoptionStatus,
  useConfig,
  useMaintenanceState,
  useMigrationApplyMutation,
  useMigrationPlan,
  usePolicyStatus,
  useProjectInitMutation,
  useProjectInitPreview,
  useSettingsMutations,
} from "../../protocol/queries";
import { AllowedModels, type ModelLimits } from "../models/allowedModels";
import { Connected } from "../models/connected";
import { OrganizationsAndTeamsSection } from "../organizations/OrganizationsAndTeamsSection";
import { SetupReturnTarget, usePendingSettingsGuard } from "../work/SetupReturn";
import { OrganizationModels } from "./OrganizationModels";
import { SettingsFields } from "./SettingsFields";
import { ChoiceGroup, inputStyle } from "./SettingsValues";
import { adoptionLevels, adoptionLevelToNumber, formatAdoptionLevel } from "./settingsChoices";
import { integerError } from "./settingsQuantities";
import { useRunnerSettings } from "./useRunnerSettings";
import { type Change, FieldValidation, samePath, useSettingsForm } from "./useSettingsForm";
import { computeLineDiff, type DiffPreviewLine } from "./yamlDiff";

export type SettingsScope = "person" | "project" | "organization";

export interface SettingsSearchParams {
  /** The runner whose list of who takes over opens with the page. */
  takes_over_from?: string;
}

function isConfigSourceView(val: unknown): val is ConfigSourceView {
  return typeof val === "object" && val !== null && "source" in val && "scope" in val;
}

function ShikiYamlDiffPreview({ before, after }: { before: string; after: string }) {
  const diffLines = useMemo(() => computeLineDiff(before, after), [before, after]);
  const diffSignature = useMemo(
    () => diffLines.map((l) => `${l.kind}:${l.text}`).join("\n"),
    [diffLines],
  );
  const [highlighted, setHighlighted] = useState<{
    sig: string;
    rows: HighlightedToken[][];
  }>({ sig: "", rows: [] });

  useEffect(() => {
    let cancelled = false;
    void highlightCodeLines(
      diffLines.map((l) => l.text),
      "yaml",
    ).then((rows) => {
      if (!cancelled) setHighlighted({ sig: diffSignature, rows });
    });
    return () => {
      cancelled = true;
    };
  }, [diffLines, diffSignature]);

  const tokens = highlighted.sig === diffSignature ? highlighted.rows : [];

  const changedCount = diffLines.filter((l) => l.kind !== "context").length;
  if (changedCount === 0) {
    return (
      <p className="text-caption text-ink-muted py-2">
        No changes compared to the saved configuration.
      </p>
    );
  }

  return (
    <div className="overflow-x-auto rounded-sm border border-border-subtle bg-surface-base font-mono text-code">
      {diffLines.map((line: DiffPreviewLine, idx) => {
        const bg =
          line.kind === "added"
            ? "bg-diff-added-bg text-diff-added-fg"
            : line.kind === "removed"
              ? "bg-diff-removed-bg text-diff-removed-fg"
              : "text-ink-body";
        const sign = line.kind === "added" ? "+" : line.kind === "removed" ? "-" : " ";
        const rowToks = tokens[idx];
        let offset = 0;
        return (
          <div
            key={`${line.kind}:${line.oldLine ?? "n"}:${line.newLine ?? "n"}`}
            className={`flex items-start leading-[1.55] ${bg}`}
          >
            <span className="w-10 shrink-0 select-none px-1.5 text-right text-caption text-ink-muted tabular-nums">
              {line.oldLine ?? ""}
            </span>
            <span className="w-10 shrink-0 select-none px-1.5 text-right text-caption text-ink-muted tabular-nums">
              {line.newLine ?? ""}
            </span>
            <span className="w-4 shrink-0 select-none text-center opacity-75">{sign}</span>
            <pre className="m-0 flex-1 whitespace-pre px-2 py-0.5">
              {rowToks && rowToks.length > 0
                ? rowToks.map((t) => {
                    const start = offset;
                    offset += t.content.length;
                    return (
                      <span key={`t-${start}`} style={t.color ? { color: t.color } : undefined}>
                        {t.content}
                      </span>
                    );
                  })
                : line.text || " "}
            </pre>
          </div>
        );
      })}
    </div>
  );
}

function MigrationPreviewBlock({ preview }: { preview: string }) {
  const lines = preview.split("\n");
  const looksLikeUnifiedDiff = lines.some(
    (line) =>
      line.startsWith("--- ") ||
      line.startsWith("+++ ") ||
      line.startsWith("@@ ") ||
      line.startsWith("+") ||
      line.startsWith("-"),
  );
  if (!looksLikeUnifiedDiff) {
    return (
      <pre className="max-h-48 overflow-auto rounded-sm border border-border-subtle bg-surface-base p-2.5 font-mono text-caption text-ink-body whitespace-pre-wrap break-words">
        {preview}
      </pre>
    );
  }
  const seen = new Map<string, number>();
  const keyedLines = lines.map((line) => {
    const occ = (seen.get(line) ?? 0) + 1;
    seen.set(line, occ);
    return { key: `${occ}:${line}`, line };
  });
  return (
    <pre className="max-h-48 overflow-auto rounded-sm border border-border-subtle bg-surface-base p-2 font-mono text-caption">
      {keyedLines.map(({ key, line }) => {
        const tone =
          line.startsWith("+") && !line.startsWith("+++")
            ? "bg-diff-added-bg text-diff-added-fg"
            : line.startsWith("-") && !line.startsWith("---")
              ? "bg-diff-removed-bg text-diff-removed-fg"
              : line.startsWith("@@")
                ? "text-tone-accent-fg"
                : "text-ink-body";
        return (
          <div key={key} className={`px-1.5 whitespace-pre ${tone}`}>
            {line || " "}
          </div>
        );
      })}
    </pre>
  );
}

function ConfigurationEditor({
  effectiveConfig,
  scope,
  project,
  title,
  description,
  canEdit,
  workspaceReady,
  onDirtyChange,
}: {
  scope: "person" | "project";
  effectiveConfig: Config | null;
  project: string | null;
  title: string;
  description: string;
  canEdit: boolean;
  workspaceReady: boolean;
  onDirtyChange: (dirty: boolean) => void;
}) {
  const effectiveProject = scope === "project" ? project : null;
  const configQuery = useConfig(scope, workspaceReady, effectiveProject);
  const migrationsApplyToTarget = scope === "person" || effectiveProject === null;
  const migrationPlanQuery = useMigrationPlan(
    "config_yaml",
    workspaceReady && migrationsApplyToTarget,
  );
  const mutations = useSettingsMutations();
  const initProjectMutation = useProjectInitMutation();
  const applyMigrationMutation = useMigrationApplyMutation();

  const sourceView = isConfigSourceView(configQuery.data) ? configQuery.data : null;
  const savedSource = sourceView?.source ?? "";
  const savedRevision = sourceView?.revision ?? null;
  const showEmptyProjectInit =
    scope === "project" && workspaceReady && sourceView !== null && savedRevision === null;
  const initPreviewQuery = useProjectInitPreview(showEmptyProjectInit && canEdit, effectiveProject);

  const scopePrefix = scope === "project" ? "config.project." : "config.person.";
  const scopeMigrations: PendingMigrationView[] = migrationsApplyToTarget
    ? (migrationPlanQuery.data?.items ?? []).filter(
        (item) => item.domain === "config_yaml" && item.id.startsWith(scopePrefix),
      )
    : [];

  const [draft, setDraft] = useState<string>("");
  const [loadedSource, setLoadedSource] = useState<string>("");
  const [loadedRevision, setLoadedRevision] = useState<string | null>(null);
  const [initializedFor, setInitializedFor] = useState<string | null>(null);
  const [awaitingSavedRevision, setAwaitingSavedRevision] = useState(false);
  const setupTarget = useContext(SetupReturnTarget);
  const conflictPanel = useRef<HTMLDivElement>(null);
  const [showDiff, setShowDiff] = useState(false);
  const [savedNotice, setSavedNotice] = useState<string | null>(null);
  const [conflictSha, setConflictSha] = useState<string | null>(null);
  const [conflictActive, setConflictActive] = useState(false);
  const [overwriteConfirmOpen, setOverwriteConfirmOpen] = useState(false);

  const [advanced, setAdvanced] = useState(false);
  const [discardOpen, setDiscardOpen] = useState(false);
  const [focusPath, setFocusPath] = useState<string[]>();
  const { form, values, pending, issue, incomplete, reject, resolve, change, reset } =
    useSettingsForm(
      scope,
      effectiveProject,
      draft,
      setDraft,
      Boolean(initializedFor && !advanced && workspaceReady),
    );
  const problem = incomplete[0] ?? issue;
  const issueField = form?.fields.find((field) => samePath(issue?.path, field.path));
  const problemLabel = incomplete[0]?.label ?? issueField?.label ?? issue?.path?.at(-1);
  const busy =
    mutations.saveConfig.isPending ||
    initProjectMutation.isPending ||
    applyMigrationMutation.isPending;
  const changed = () => {
    setFocusPath(undefined);
    setSavedNotice(null);
    mutations.checkConfig.reset();
    mutations.saveConfig.reset();
  };
  const edit: Change = (...edits) => {
    if (!canEdit || busy) return;
    changed();
    change(...edits);
  };
  const runners = useRunnerSettings(
    scope === "project" ? (project ?? "this project") : null,
    form,
    edit,
  );
  const unfinished = !runners.settings.model.canSave();
  const loadKey = `${scope}:${effectiveProject ?? "default"}:${savedRevision ?? "absent"}:${savedSource.length}`;
  useEffect(() => {
    if (!sourceView || initializedFor === loadKey) return;
    if (awaitingSavedRevision && savedSource === loadedSource) {
      setLoadedRevision(savedRevision);
      setInitializedFor(loadKey);
      setAwaitingSavedRevision(false);
      return;
    }
    const sameTarget = Boolean(
      initializedFor?.startsWith(`${scope}:${effectiveProject ?? "default"}:`),
    );
    const hasLocalEdits = sameTarget && (pending || runners.adding || draft !== loadedSource);
    if (hasLocalEdits) {
      setConflictActive(true);
      setConflictSha(savedRevision);
      return;
    }
    if (!conflictActive) {
      setDraft(savedSource);
      setLoadedSource(savedSource);
      setLoadedRevision(savedRevision);
      setInitializedFor(loadKey);
      setAwaitingSavedRevision(false);
    }
  }, [
    sourceView,
    scope,
    effectiveProject,
    initializedFor,
    awaitingSavedRevision,
    loadKey,
    savedSource,
    savedRevision,
    draft,
    loadedSource,
    conflictActive,
    pending,
    runners.adding,
  ]);

  const isDirty = initializedFor !== null && (pending || runners.adding || draft !== loadedSource);
  const latestDraftRef = useRef(draft);
  latestDraftRef.current = draft;
  useEffect(() => {
    onDirtyChange(isDirty);
    return () => onDirtyChange(false);
  }, [isDirty, onDirtyChange]);

  const performSave = (expected: ExpectedRevision) => {
    if (!canEdit || busy || pending) return;
    setSavedNotice(null);
    mutations.checkConfig.reset();
    const savingText = draft;
    mutations.saveConfig.mutate(
      {
        scope,
        source: savingText,
        expected,
        ...(effectiveProject ? { project: effectiveProject } : {}),
      },
      {
        onSuccess: () => {
          setLoadedSource(savingText);
          setAwaitingSavedRevision(true);
          setConflictActive(false);
          setConflictSha(null);
          setOverwriteConfirmOpen(false);
          setShowDiff(false);
          setSavedNotice("Configuration saved.");
        },
        onError: (err) => {
          if (isConflictError(err)) {
            setConflictActive(true);
            setConflictSha(extractConflictFoundSha(err));
            void configQuery.refetch();
          }
        },
      },
    );
  };

  // What takes the whole draft waits until it holds the runner being added.
  const [waits, setWaits] = useState<keyof typeof steps | null>(null);
  const steps = {
    save: () => {
      setShowDiff(false);
      performSave(
        loadedRevision ? { kind: "revision", sha256: loadedRevision } : { kind: "absent" },
      );
    },
    overwrite: () => {
      mutations.saveConfig.reset();
      setOverwriteConfirmOpen(true);
    },
    diff: () => setShowDiff(true),
    validate: () => {
      setSavedNotice(null);
      mutations.checkConfig.mutate({
        scope,
        source: draft,
        ...(effectiveProject ? { project: effectiveProject } : {}),
      });
    },
    yaml: () => setAdvanced(true),
  };
  const takeWhole = (step: keyof typeof steps) => {
    if (!runners.adding) return steps[step]();
    runners.act({ kind: "create_runner" });
    setWaits(step);
  };
  useEffect(() => {
    if (waits === null || (pending && !problem)) return;
    setWaits(null);
    if (!problem) steps[waits]();
  });

  const saveDraft = canEdit ? (
    <Button
      variant="primary"
      size="sm"
      disabled={
        !isDirty ||
        busy ||
        pending ||
        unfinished ||
        conflictActive ||
        (awaitingSavedRevision && configQuery.isFetching)
      }
      onClick={() => takeWhole("save")}
    >
      <Save className="hidden h-3.5 w-3.5 sm:block" />
      <span>{mutations.saveConfig.isPending ? "Saving…" : "Save"}</span>
    </Button>
  ) : null;

  const handleInitProject = () => {
    if (isDirty) return;
    setSavedNotice(null);
    const preInitDraft = draft;
    initProjectMutation.mutate(
      effectiveProject ? { dry_run: false, project: effectiveProject } : { dry_run: false },
      {
        onSuccess: (view) => {
          if (latestDraftRef.current === preInitDraft) {
            if (view.wrote_config && view.test_command === "true") {
              setAdvanced(false);
              setFocusPath(["commands", "test", "cmd"]);
            }
            setInitializedFor(null);
            setConflictActive(false);
            setConflictSha(null);
            setShowDiff(false);
          }
          setSavedNotice(
            view.wrote_config
              ? "Initialized .yunta/config.yaml."
              : "Project configuration is already initialized.",
          );
        },
      },
    );
  };

  const handleApplyMigration = (item: PendingMigrationView) => {
    if (isDirty) return;
    setSavedNotice(null);
    const preMigrationDraft = draft;
    applyMigrationMutation.mutate(
      {
        ids: [item.id],
        include_advisory: true,
        ...(item.expected_revision
          ? { expected_revisions: { [item.id]: item.expected_revision } }
          : {}),
      },
      {
        onSuccess: () => {
          if (latestDraftRef.current === preMigrationDraft) {
            setInitializedFor(null);
            setConflictActive(false);
            setConflictSha(null);
            setShowDiff(false);
          }
          setSavedNotice("Configuration migration applied.");
        },
        onError: (err) => {
          if (isConflictError(err)) {
            void migrationPlanQuery.refetch();
            void configQuery.refetch();
          }
        },
      },
    );
  };

  if (
    configQuery.error instanceof YuntaRpcError &&
    configQuery.error.rule === "remote_person_config_forbidden"
  )
    return (
      <section className="space-y-2 rounded-lg border border-border-subtle p-4 text-label text-ink-body">
        <h2 className="text-title3 text-ink-primary">Personal configuration stays on the host</h2>
        <p>
          Open Yunta locally with <code>yunta open</code> to edit personal settings. For this
          repository, choose Project.
        </p>
      </section>
    );
  return (
    <section className="min-w-0 space-y-4 border-t border-border-subtle pt-5 [overflow-wrap:anywhere]">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div>
          <div className="flex items-center gap-2">
            <h2 className="text-title3 text-ink-primary">{title}</h2>
            {isDirty ? <TonePill tone="warning">unsaved</TonePill> : null}
            {savedRevision ? (
              <span className="font-mono text-caption text-ink-muted">
                rev {savedRevision.slice(0, 10)}
              </span>
            ) : (
              <span className="font-mono text-caption text-ink-muted">not created yet</span>
            )}
          </div>
          <p className="mt-0.5 text-label text-ink-muted">{description}</p>
        </div>
        <div className="inline-flex gap-1 rounded-lg border border-border-subtle bg-surface-canvas p-1">
          <Button
            size="sm"
            variant={advanced ? "ghost" : "secondary"}
            aria-pressed={!advanced}
            onClick={() => setAdvanced(false)}
          >
            Fields
          </Button>
          <Button
            size="sm"
            variant={advanced ? "secondary" : "ghost"}
            aria-pressed={advanced}
            disabled={pending || unfinished}
            onClick={() => takeWhole("yaml")}
          >
            Advanced YAML
          </Button>
        </div>
      </div>
      <div className="sticky top-[52px] lg:top-[58px] z-10 space-y-1 border-b border-border-subtle bg-surface-base py-2">
        <div className="flex flex-wrap items-center gap-1 sm:gap-2 max-sm:[&>button]:px-2">
          {isDirty ? (
            <Button size="sm" variant="ghost" disabled={busy} onClick={() => setDiscardOpen(true)}>
              Discard
            </Button>
          ) : null}
          <Button
            variant="secondary"
            size="sm"
            disabled={!isDirty || pending || unfinished}
            aria-haspopup="dialog"
            onClick={() => takeWhole("diff")}
          >
            <Eye className="hidden h-3.5 w-3.5 sm:block" />
            <span>Preview diff</span>
          </Button>
          <Button
            variant="secondary"
            size="sm"
            disabled={mutations.checkConfig.isPending || pending || unfinished || !initializedFor}
            onClick={() => takeWhole("validate")}
          >
            <span>{mutations.checkConfig.isPending ? "Checking…" : "Validate"}</span>
          </Button>
          {saveDraft}
        </div>
        <div ref={setupTarget} className="empty:hidden" />
        {conflictActive ? (
          <div
            className="flex flex-wrap items-center gap-2 text-label text-tone-warning-fg"
            role="status"
          >
            File changed on disk. Your draft is safe.
            <Button
              size="sm"
              onClick={() => {
                conflictPanel.current?.focus({ preventScroll: true });
                conflictPanel.current?.scrollIntoView({ block: "center" });
              }}
            >
              Review conflict
            </Button>
          </div>
        ) : null}
        <div className="max-h-[25dvh] overflow-y-auto empty:hidden">
          {savedNotice ? (
            <div
              role="status"
              className="flex items-center gap-2 border-l-2 border-tone-success-solid bg-tone-success-bg/40 px-3 py-2 text-label text-tone-success-fg"
            >
              <Check className="h-4 w-4" />
              <span>{savedNotice}</span>
            </div>
          ) : null}

          {!conflictActive && mutations.saveConfig.isError ? (
            <ErrorBanner error={mutations.saveConfig.error} />
          ) : null}

          {mutations.checkConfig.isError ? (
            <ErrorBanner error={mutations.checkConfig.error} />
          ) : null}

          {mutations.checkConfig.data ? (
            mutations.checkConfig.data.ok ? (
              <p role="status" className="text-label text-tone-success-fg">
                Configuration YAML is valid.
              </p>
            ) : (
              <div
                role="alert"
                className="space-y-1 rounded-sm border border-tone-danger-border bg-tone-danger-bg/50 p-3 text-caption text-tone-danger-fg"
              >
                <p className="font-medium">
                  {mutations.checkConfig.data.diagnostics.length} validation{" "}
                  {mutations.checkConfig.data.diagnostics.length === 1 ? "issue" : "issues"}:
                </p>
                <ul className="list-disc pl-4 space-y-0.5">
                  {mutations.checkConfig.data.diagnostics.map((d) => (
                    <li key={`${d.rule}:${d.message}`}>
                      <span className="font-mono">[{d.rule}]</span> {d.message}
                      {d.fix ? ` — ${d.fix}` : ""}
                    </li>
                  ))}
                </ul>
              </div>
            )
          ) : null}
        </div>
        {pending && !problem ? (
          <p role="status" className="text-caption text-ink-muted">
            Checking changes…
          </p>
        ) : null}
        {unfinished ? (
          <p role="status" className="text-caption text-ink-muted">
            The new runner needs a name and a model before you save.
          </p>
        ) : null}
        {pending && problem ? (
          <div
            role="alert"
            className="flex flex-wrap items-center gap-2 text-label text-tone-danger-fg"
          >
            {problem.path ? (
              <Button size="sm" onClick={() => setFocusPath(problem.path?.slice())}>
                Fix {problemLabel}
              </Button>
            ) : null}
            {issue && !incomplete.length && (!issueField || !issue.rule) ? (
              <p className="max-h-20 overflow-y-auto text-caption">{issue.message}</p>
            ) : null}
            <Button
              size="sm"
              onClick={() => {
                reset();
                runners.forget(form);
              }}
            >
              Undo pending edits
            </Button>
          </div>
        ) : null}
      </div>
      <ConfirmModal
        open={discardOpen}
        onOpenChange={setDiscardOpen}
        title="Discard configuration changes?"
        description="This restores the last saved values for this scope."
        confirmLabel="Discard changes"
        busy={configQuery.isFetching}
        confirmTone="danger"
        onConfirm={() => {
          reset();
          runners.forget(form);
          changed();
          setShowDiff(false);
          setDiscardOpen(false);
          setDraft(savedSource);
          setLoadedSource(savedSource);
          setLoadedRevision(savedRevision);
          setInitializedFor(loadKey);
          setConflictActive(false);
          setConflictSha(null);
          if (conflictActive) void configQuery.refetch();
        }}
      />
      {!canEdit ? (
        <div className="flex items-center gap-2 text-caption text-tone-info-fg">
          <Lock className="h-3.5 w-3.5 shrink-0" />
          <span>
            Read-only access. Administrator role is required to initialize or save configuration.
          </span>
        </div>
      ) : null}

      {configQuery.isLoading ? (
        <LoadingSkeleton rows={3} label={`Loading ${scope} configuration`} />
      ) : configQuery.isError ? (
        <ErrorBanner error={configQuery.error} onRetry={() => void configQuery.refetch()} />
      ) : (
        <div className="space-y-3">
          {showEmptyProjectInit ? (
            <section
              aria-label="Initialize project configuration"
              className="space-y-3 rounded-md border border-tone-accent-border bg-tone-accent-bg/30 p-4"
            >
              <div className="flex flex-wrap items-center gap-2">
                <Wrench className="h-4 w-4 text-tone-accent-fg shrink-0" />
                <h3 className="text-label font-medium text-ink-primary">
                  Initialize <code className="font-mono">.yunta/config.yaml</code>
                </h3>
                <TonePill tone="info">starter setup</TonePill>
              </div>
              {canEdit ? (
                <div className="space-y-3">
                  <p className="text-body text-ink-body">
                    This repository has no project configuration file yet. Generate a starter{" "}
                    <code className="font-mono">.yunta/config.yaml</code> using detected providers
                    and your project test command.
                  </p>
                  {initPreviewQuery.isLoading ? (
                    <LoadingSkeleton rows={1} label="Loading starter config preview" />
                  ) : initPreviewQuery.isError ? (
                    <ErrorBanner
                      error={initPreviewQuery.error}
                      onRetry={() => void initPreviewQuery.refetch()}
                    />
                  ) : initPreviewQuery.data ? (
                    <div className="space-y-2 rounded-sm border border-border-subtle bg-surface-base p-3 text-caption">
                      <dl className="grid grid-cols-1 gap-2 sm:grid-cols-2">
                        <div className="min-w-0">
                          <dt className="text-ink-muted">Detected providers</dt>
                          <dd className="font-mono text-ink-primary break-words">
                            {initPreviewQuery.data.detected_providers.length > 0
                              ? initPreviewQuery.data.detected_providers.join(", ")
                              : "none detected"}
                          </dd>
                        </div>
                        <div className="min-w-0">
                          <dt className="text-ink-muted">Test command</dt>
                          <dd className="text-ink-primary break-words">
                            {initPreviewQuery.data.test_command === "true" ? (
                              <span>
                                No tests detected. The placeholder <code>true</code> always passes.
                                After setup, replace it in Commands before relying on this check.
                              </span>
                            ) : (
                              <code>{initPreviewQuery.data.test_command}</code>
                            )}
                          </dd>
                        </div>
                      </dl>
                      <details className="group">
                        <summary className="inline-flex items-center gap-1 cursor-pointer text-label text-tone-accent-fg hover:underline select-none">
                          <ChevronRight className="h-3.5 w-3.5 transition-transform group-open:rotate-90" />
                          <span>Preview generated YAML</span>
                        </summary>
                        <pre className="mt-2 max-h-56 overflow-auto rounded-sm border border-border-subtle bg-surface-subtle p-2.5 font-mono text-caption text-ink-body whitespace-pre-wrap">
                          {initPreviewQuery.data.config_yaml}
                        </pre>
                      </details>
                    </div>
                  ) : null}
                  {initProjectMutation.isError ? (
                    <ErrorBanner error={initProjectMutation.error} />
                  ) : null}
                  <div>
                    <Button
                      variant="primary"
                      size="sm"
                      disabled={initProjectMutation.isPending || isDirty}
                      title={
                        isDirty
                          ? "Save or discard unsaved YAML edits before initializing starter config"
                          : "Initialize starter config"
                      }
                      onClick={handleInitProject}
                    >
                      {initProjectMutation.isPending
                        ? "Initializing…"
                        : "Initialize starter config"}
                    </Button>
                  </div>
                </div>
              ) : (
                <p className="text-body text-ink-body">
                  This repository does not have a{" "}
                  <code className="font-mono">.yunta/config.yaml</code> file yet. Ask a project
                  Admin to initialize or edit project configuration.
                </p>
              )}
            </section>
          ) : null}

          {migrationPlanQuery.isError ? (
            <ErrorBanner
              error={migrationPlanQuery.error}
              onRetry={() => void migrationPlanQuery.refetch()}
            />
          ) : null}

          {scopeMigrations.length > 0 ? (
            <div className="space-y-2.5">
              {applyMigrationMutation.isError ? (
                <ErrorBanner
                  error={applyMigrationMutation.error}
                  onRetry={() => {
                    applyMigrationMutation.reset();
                    void migrationPlanQuery.refetch();
                    void configQuery.refetch();
                  }}
                />
              ) : null}
              {scopeMigrations.map((item) => (
                <section
                  key={item.id}
                  aria-label={`Advisory migration ${item.id}`}
                  className="space-y-2.5 rounded-md border border-tone-info-border bg-tone-info-bg/40 p-4"
                >
                  <div className="flex flex-wrap items-start justify-between gap-3">
                    <div className="min-w-0 space-y-1">
                      <div className="flex flex-wrap items-center gap-2">
                        <TonePill tone="info">Advisory migration</TonePill>
                        <span className="font-mono text-caption font-medium text-ink-primary break-all">
                          {item.id}
                        </span>
                      </div>
                      <p className="text-body text-ink-primary">{item.summary}</p>
                      <p className="font-mono text-caption text-ink-muted break-all">
                        Target: {item.target}
                      </p>
                    </div>
                    {canEdit ? (
                      <Button
                        variant="primary"
                        size="sm"
                        disabled={applyMigrationMutation.isPending || isDirty}
                        title={
                          isDirty
                            ? "Save or discard unsaved YAML edits before applying this migration"
                            : "Apply configuration migration"
                        }
                        onClick={() => handleApplyMigration(item)}
                      >
                        {applyMigrationMutation.isPending ? "Applying…" : "Apply migration"}
                      </Button>
                    ) : null}
                  </div>
                  {item.preview ? <MigrationPreviewBlock preview={item.preview} /> : null}
                  {canEdit && isDirty ? (
                    <p className="text-caption text-tone-warning-fg">
                      Save or discard your changes before applying this migration.
                    </p>
                  ) : null}
                  {!canEdit ? (
                    <p className="text-caption text-tone-info-fg">
                      Ask a project Admin to apply this migration or run{" "}
                      <code className="font-mono">yunta migrate --apply --include-advisory</code>.
                    </p>
                  ) : null}
                </section>
              ))}
            </div>
          ) : null}

          {conflictActive ? (
            <div
              ref={conflictPanel}
              tabIndex={-1}
              role="alert"
              className="space-y-2 rounded-sm border border-tone-warning-border bg-tone-warning-bg/50 p-3.5 text-body"
            >
              <div className="flex items-start gap-2 text-tone-warning-fg font-medium">
                <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
                <span>
                  Configuration changed on disk while you were editing. Your draft text is preserved
                  below.
                </span>
              </div>
              {conflictSha ? (
                <p className="font-mono text-caption text-ink-muted">
                  Current disk revision: {conflictSha}
                </p>
              ) : null}
              <div className="flex flex-wrap items-center gap-2 pt-1">
                <Button
                  variant="secondary"
                  size="sm"
                  onClick={() => {
                    setDiscardOpen(true);
                  }}
                >
                  <RefreshCw className="h-3.5 w-3.5" />
                  <span>Reload disk version</span>
                </Button>
                {canEdit ? (
                  <Button
                    variant="primary"
                    size="sm"
                    disabled={busy || pending || unfinished}
                    onClick={() => takeWhole("overwrite")}
                  >
                    <span>Overwrite with my draft…</span>
                  </Button>
                ) : null}
              </div>
            </div>
          ) : null}

          {advanced ? (
            <label className="block">
              <span className="sr-only">{title} YAML</span>
              <textarea
                aria-label={`${scope} configuration YAML`}
                value={draft}
                readOnly={!canEdit || busy}
                onChange={(e) => {
                  setDraft(e.target.value);
                  changed();
                }}
                rows={14}
                spellCheck={false}
                className="w-full rounded-sm border border-border-default bg-surface-base p-3 font-mono text-code text-ink-primary focus:border-border-focus focus:outline-none"
              />
            </label>
          ) : form ? (
            <FieldValidation.Provider
              value={{
                incomplete,
                issue,
                resolve,
                reject: (input) => {
                  if (canEdit && !busy) {
                    changed();
                    reject(input);
                  }
                },
              }}
            >
              <SettingsFields
                form={form}
                focusPath={focusPath}
                values={values}
                runners={runners}
                effective={effectiveConfig}
                personal={scope === "person"}
                canEdit={canEdit && !busy}
                change={edit}
                workspacePreview={(branch, worktree) => (
                  <WorkspaceNamingPreviewSection
                    branchTemplate={branch ?? DEFAULT_BRANCH_TEMPLATE}
                    worktreeTemplate={worktree ?? DEFAULT_WORKTREE_TEMPLATE}
                    workspaceReady={workspaceReady}
                  />
                )}
              />
            </FieldValidation.Provider>
          ) : issue ? (
            <div
              role="alert"
              className="space-y-2 rounded-md border border-tone-warning-border bg-tone-warning-bg p-3 text-label text-tone-warning-fg"
            >
              <p>Fields unavailable. {issue.message}</p>
              {issue.location ? (
                <details>
                  <summary>Technical details</summary>
                  {issue.location}
                  {issue.message}
                </details>
              ) : null}
              <p>Use Advanced YAML to review the source. Your draft stays intact.</p>
              <Button size="sm" onClick={reset}>
                Retry fields
              </Button>
            </div>
          ) : (
            <LoadingSkeleton rows={4} label="Loading settings fields" />
          )}
          <ModalDialog
            open={showDiff}
            onOpenChange={setShowDiff}
            title="Diff preview before save"
            description={`Compare your ${scope} draft with the file on disk.`}
            maxWidthClass="max-w-4xl"
            footer={
              <>
                <Button variant="secondary" onClick={() => setShowDiff(false)}>
                  Back to settings
                </Button>
                {saveDraft}
              </>
            }
          >
            {showDiff ? <ShikiYamlDiffPreview before={savedSource} after={draft} /> : null}
          </ModalDialog>

          <ConfirmModal
            open={overwriteConfirmOpen}
            onOpenChange={(open) => {
              setOverwriteConfirmOpen(open);
              if (!open) mutations.saveConfig.reset();
            }}
            title={`Overwrite ${scope} configuration?`}
            description="Saving replaces the newer configuration on disk with your local draft."
            confirmLabel="Overwrite configuration"
            confirmTone="danger"
            busy={mutations.saveConfig.isPending}
            {...(conflictSha ? { revisionKey: conflictSha } : {})}
            onConfirm={() =>
              performSave(
                conflictSha ? { kind: "revision", sha256: conflictSha } : { kind: "absent" },
              )
            }
          >
            {mutations.saveConfig.isError ? (
              <ErrorBanner error={mutations.saveConfig.error} />
            ) : null}
            {conflictSha ? (
              <p className="font-mono text-caption text-ink-muted">Disk revision: {conflictSha}</p>
            ) : null}
          </ConfirmModal>
        </div>
      )}
    </section>
  );
}

const DEFAULT_BRANCH_TEMPLATE = `yunta/${"$"}{workflow.name}/${"$"}{run.short_id}`;
const DEFAULT_WORKTREE_TEMPLATE = `${"$"}{project.slug}/${"$"}{run.short_id}`;

function WorkspaceNamingPreviewSection({
  branchTemplate,
  worktreeTemplate,
  workspaceReady,
}: {
  branchTemplate: string;
  worktreeTemplate: string;
  workspaceReady: boolean;
}) {
  const { previewWorkspace } = useSettingsMutations();
  const previewMutate = previewWorkspace.mutate;
  const [sampleWorkflow, setSampleWorkflow] = useState("fragua");
  const [sampleKey, setSampleKey] = useState("PAY-142");
  const [sampleTitle, setSampleTitle] = useState("Idempotent payment retries");
  const [resolved, setResolved] = useState<ResolvedWorkspaceNames | null>(null);
  const [previewError, setPreviewError] = useState<string | null>(null);
  const [wasmRetryNonce, setWasmRetryNonce] = useState(0);

  // biome-ignore lint/correctness/useExhaustiveDependencies: wasmRetryNonce intentionally re-triggers preview evaluation
  useEffect(() => {
    let cancelled = false;
    const namingConfig = {
      branch: { template: branchTemplate },
      worktree: { rel_path: worktreeTemplate },
    };
    const namingContext = {
      project_slug: "acme/payments-api",
      workflow_name: sampleWorkflow,
      run_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
      work_item_key: sampleKey,
      work_item_title: sampleTitle,
    };

    void loadDomainWasm()
      .then((wasm) => {
        if (cancelled) return;
        const res = wasm.previewWorkspaceNaming(namingConfig, namingContext);
        if (res.ok && res.resolved) {
          setResolved(res.resolved);
          setPreviewError(null);
        } else {
          setPreviewError(res.error ?? "Invalid template");
        }
      })
      .catch((wasmErr: unknown) => {
        if (cancelled) return;
        if (!workspaceReady) {
          setPreviewError(wasmErr instanceof Error ? wasmErr.message : "Preview unavailable.");
          return;
        }
        // Fall back to daemon `workspace.preview` when WASM fails to load.
        previewMutate(
          {
            config: namingConfig,
            context: namingContext,
          },
          {
            onSuccess: (serverRes) => {
              if (!cancelled) {
                setResolved(serverRes);
                setPreviewError(null);
              }
            },
            onError: (rpcErr) => {
              if (!cancelled) {
                setPreviewError(
                  rpcErr instanceof Error ? rpcErr.message : "Unable to preview workspace names.",
                );
              }
            },
          },
        );
      });
    return () => {
      cancelled = true;
    };
  }, [
    branchTemplate,
    worktreeTemplate,
    sampleWorkflow,
    sampleKey,
    sampleTitle,
    workspaceReady,
    previewMutate,
    wasmRetryNonce,
  ]);

  return (
    <section className="space-y-3 pt-2">
      <div className="flex items-center gap-2">
        <GitBranch className="h-4 w-4 text-ink-muted" />
        <h2 className="text-title3 text-ink-primary">Workspace naming preview</h2>
      </div>
      <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
        <label className="block space-y-1">
          <span className="text-caption font-medium text-ink-muted">Sample workflow</span>
          <input
            type="text"
            value={sampleWorkflow}
            onChange={(e) => setSampleWorkflow(e.target.value)}
            className="w-full rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 text-body text-ink-primary focus:border-border-focus focus:outline-none"
          />
        </label>
        <div className="grid grid-cols-2 gap-2">
          <label className="block space-y-1">
            <span className="text-caption font-medium text-ink-muted">Work item key</span>
            <input
              type="text"
              value={sampleKey}
              onChange={(e) => setSampleKey(e.target.value)}
              className="w-full rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 font-mono text-code text-ink-primary focus:border-border-focus focus:outline-none"
            />
          </label>
          <label className="block space-y-1">
            <span className="text-caption font-medium text-ink-muted">Title</span>
            <input
              type="text"
              value={sampleTitle}
              onChange={(e) => setSampleTitle(e.target.value)}
              className="w-full rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 text-body text-ink-primary focus:border-border-focus focus:outline-none"
            />
          </label>
        </div>
      </div>

      {previewError ? (
        <div className="flex flex-wrap items-center justify-between gap-2 text-caption text-tone-danger-fg">
          <span>{previewError}</span>
          <Button
            variant="secondary"
            size="sm"
            onClick={() => setWasmRetryNonce((prev) => prev + 1)}
          >
            <RefreshCw className="h-3.5 w-3.5" />
            <span>Retry</span>
          </Button>
        </div>
      ) : resolved ? (
        <dl className="grid grid-cols-1 gap-3 border-t border-border-subtle pt-3 text-body sm:grid-cols-2">
          <div>
            <dt className="text-caption text-ink-muted">Resolved branch</dt>
            <dd className="font-mono text-code text-ink-primary">{resolved.branch_name}</dd>
          </div>
          <div>
            <dt className="text-caption text-ink-muted">Resolved worktree</dt>
            <dd className="font-mono text-code text-ink-primary">{resolved.worktree_rel_path}</dd>
          </div>
        </dl>
      ) : null}
    </section>
  );
}

function ToggleRow({
  id,
  label,
  description,
  checked,
  disabled,
  ceilingNote,
  onCheckedChange,
}: {
  id: string;
  label: string;
  description: string;
  checked: boolean;
  disabled?: boolean;
  ceilingNote?: string;
  onCheckedChange: (checked: boolean) => void;
}) {
  return (
    <div className="flex items-start justify-between gap-4 py-3">
      <div className="min-w-0 space-y-0.5">
        <label htmlFor={id} className="block text-body font-medium text-ink-primary">
          {label}
        </label>
        <p id={`${id}-description`} className="text-caption text-ink-muted">
          {description}
        </p>
        {ceilingNote ? <p className="text-caption text-tone-warning-fg">{ceilingNote}</p> : null}
      </div>
      <Switch.Root
        id={id}
        aria-describedby={`${id}-description`}
        checked={checked}
        disabled={disabled}
        onCheckedChange={onCheckedChange}
        className="relative h-6 w-11 shrink-0 rounded-full border border-border-strong bg-surface-raised transition-colors data-[state=checked]:border-ctrl-primary-bg data-[state=checked]:bg-ctrl-primary-bg disabled:opacity-50 cursor-pointer after:absolute after:-inset-y-2.5 after:inset-x-0"
      >
        <Switch.Thumb className="block h-4 w-4 translate-x-0.5 rounded-full bg-ink-primary shadow-sm transition-transform data-[state=checked]:translate-x-[22px] data-[state=checked]:bg-ctrl-primary-ink" />
      </Switch.Root>
    </div>
  );
}

const policyCeilings = [
  {
    key: "max_tokens_per_run",
    label: "Max weighted tokens / run",
    help: "Zero leaves the run token budget uncapped by this policy. Other limits still apply.",
    remove: "Remove token ceiling",
  },
  {
    key: "daily_spend_ceiling_cents",
    label: "Daily spend ceiling (cents)",
    help: "Zero blocks new runs immediately. Remove the ceiling to allow spending without a daily cap.",
    remove: "Remove daily spend ceiling",
  },
] as const;

type Ceiling = (typeof policyCeilings)[number]["key"];

function limitsOf({ providers_allow = [], models_allow = [] }: OrgPolicy): ModelLimits {
  return { providers_allow, models_allow };
}

function OrganizationPolicySection({
  policy,
  active,
  keyId,
  gatewayEnabled,
  isAdmin,
  onDirtyChange,
}: {
  policy: OrgPolicy;
  active: boolean;
  keyId: string | null | undefined;
  gatewayEnabled: boolean;
  isAdmin: boolean;
  onDirtyChange: (dirty: boolean) => void;
}) {
  const mutations = useSettingsMutations();
  const [draft, setDraft] = useState<OrgPolicy>(policy);
  const [amounts, setAmounts] = useState<Partial<Record<Ceiling, string>>>({});
  const disabled = !isAdmin || mutations.savePolicy.isPending;
  const errorFor = (key: Ceiling) => {
    const amount = amounts[key] ?? draft[key];
    return amount == null ? undefined : integerError(String(amount));
  };
  const [allowed] = useState(() => new Connected(new AllowedModels(limitsOf(policy))));
  useSyncExternalStore(allowed.subscribe, allowed.version);
  const invalid =
    allowed.model.problem() !== null || policyCeilings.some(({ key }) => errorFor(key));
  const [loadedPolicyJson, setLoadedPolicyJson] = useState<string>(() => JSON.stringify(policy));
  const [confirmOpen, setConfirmOpen] = useState(false);
  const [savedNotice, setSavedNotice] = useState<string | null>(null);

  const serverPolicyJson = JSON.stringify(policy);
  const draftJson = JSON.stringify(draft);
  const isDirty = invalid || draftJson !== serverPolicyJson;

  useEffect(() => {
    if (serverPolicyJson === loadedPolicyJson) return;
    // Never clobber unsaved local admin policy toggles on background refetches.
    if (!invalid && (draftJson === loadedPolicyJson || draftJson === serverPolicyJson)) {
      setDraft(policy);
      setAmounts({});
      setLoadedPolicyJson(serverPolicyJson);
      allowed.change((model) => model.signedRead(limitsOf(policy)));
    }
  }, [policy, serverPolicyJson, loadedPolicyJson, draftJson, invalid, allowed]);

  useEffect(() => {
    onDirtyChange(isDirty);
    return () => onDirtyChange(false);
  }, [isDirty, onDirtyChange]);

  const updatePolicy = (patch: Partial<OrgPolicy>) => {
    setSavedNotice(null);
    setDraft((prev) => ({ ...prev, ...patch }));
  };

  const chooseModels = (step: (model: AllowedModels) => void) => {
    allowed.change(step);
    const { providers_allow, models_allow } = allowed.model.limits();
    updatePolicy({ providers_allow: [...providers_allow], models_allow: [...models_allow] });
  };

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-center justify-between gap-3 pb-1">
        <div className="space-y-1">
          <div className="flex flex-wrap items-center gap-2">
            <Shield className="h-4 w-4 text-ink-muted" />
            <h2 className="text-title3 text-ink-primary">Organization policy ceilings</h2>
            <TonePill tone={active ? "info" : "neutral"}>
              {active ? "signed bundle active" : "default ceilings"}
            </TonePill>
            {gatewayEnabled ? <TonePill tone="success">gateway enabled</TonePill> : null}
          </div>
          {keyId ? (
            <p className="font-mono text-caption text-ink-muted">Signing key: {keyId}</p>
          ) : null}
        </div>

        {isAdmin ? (
          <Button
            variant="primary"
            size="sm"
            disabled={!isDirty || invalid || disabled}
            onClick={() => setConfirmOpen(true)}
          >
            <Save className="h-3.5 w-3.5" />
            <span>{mutations.savePolicy.isPending ? "Signing…" : "Save signed policy…"}</span>
          </Button>
        ) : (
          <TonePill tone="neutral">Read-only (admin required)</TonePill>
        )}
      </div>

      {savedNotice ? (
        <div
          role="status"
          className="flex items-center gap-2 border-l-2 border-tone-success-solid bg-tone-success-bg/40 px-3 py-2 text-label text-tone-success-fg"
        >
          <Check className="h-4 w-4" />
          <span>{savedNotice}</span>
        </div>
      ) : null}

      {mutations.savePolicy.isError ? <ErrorBanner error={mutations.savePolicy.error} /> : null}

      <OrganizationModels allowed={allowed} disabled={disabled} onChoose={chooseModels} />

      <div className="divide-y divide-border-subtle border-y border-border-subtle">
        <ToggleRow
          id="policy-metrics-allowed"
          label="Allow telemetry collection"
          description="Controls whether Health metrics and Prometheus endpoints may collect run statistics."
          checked={draft.metrics_allowed !== false}
          disabled={disabled}
          onCheckedChange={(v) => updatePolicy({ metrics_allowed: v })}
        />
        <ToggleRow
          id="policy-learning-allowed"
          label="Allow learning proposals"
          description="Controls whether recurring failure clusters can open guarded Draft PRs."
          checked={draft.learning_allowed !== false}
          disabled={disabled}
          onCheckedChange={(v) => updatePolicy({ learning_allowed: v })}
        />
        <ToggleRow
          id="policy-no-self-approval"
          label="Enforce no self-approval"
          description="Prevents the initiator of a run from approving their own gate decisions."
          checked={Boolean(draft.no_self_approval)}
          disabled={disabled}
          onCheckedChange={(v) => updatePolicy({ no_self_approval: v })}
        />
        <ToggleRow
          id="policy-immutable-retention"
          label="Immutable run retention"
          description="Forbids run deletion across CLI, Web, and APIs for compliance retention."
          checked={Boolean(draft.immutable_run_retention)}
          disabled={disabled}
          onCheckedChange={(v) => updatePolicy({ immutable_run_retention: v })}
        />
        <ToggleRow
          id="policy-packs-signature"
          label="Require signed pack lockfiles"
          description="Requires Ed25519 publisher signatures when installing workflow packs."
          checked={Boolean(draft.packs_require_signature)}
          disabled={disabled}
          onCheckedChange={(v) => updatePolicy({ packs_require_signature: v })}
        />
      </div>

      <fieldset disabled={disabled} className="grid min-w-0 gap-5 md:grid-cols-2">
        <div className="min-w-0 space-y-2">
          <h3 className="text-body font-medium text-ink-primary">Adoption max level</h3>
          <p id="adoption-ceiling-help" className="text-caption text-ink-muted">
            Projects can use a lower level. Raising the ceiling does not promote a project.
          </p>
          <ChoiceGroup
            label="Adoption max level"
            options={adoptionLevels.map((level, index) => ({ ...level, value: String(index) }))}
            props={{
              id: "adoption-ceiling",
              "aria-describedby": "adoption-ceiling-help",
              "aria-invalid": false,
            }}
            selected={String(draft.adoption_max_level ?? 3)}
            onChange={(value) => updatePolicy({ adoption_max_level: Number(value) })}
          />
        </div>
        <div className="min-w-0 space-y-4">
          {policyCeilings.map(({ key, label, help, remove }) => {
            const error = errorFor(key);
            const value = amounts[key] ?? draft[key];
            return (
              <div key={key} className="min-w-0 space-y-1.5">
                <label htmlFor={key} className="block text-body font-medium text-ink-primary">
                  {label}
                </label>
                <p id={`${key}-help`} className="text-caption text-ink-muted">
                  {help}
                </p>
                <input
                  id={key}
                  type="text"
                  inputMode="numeric"
                  value={value ?? ""}
                  placeholder="Unbounded"
                  className={inputStyle}
                  aria-invalid={Boolean(error)}
                  aria-describedby={error ? `${key}-help ${key}-error` : `${key}-help`}
                  onChange={(e) => {
                    const raw = e.currentTarget.value;
                    setSavedNotice(null);
                    setAmounts((old) => ({ ...old, [key]: raw }));
                    if (!integerError(raw)) updatePolicy({ [key]: Number(raw) });
                  }}
                />
                {error ? (
                  <p id={`${key}-error`} role="alert" className="text-caption text-tone-danger-fg">
                    {error}
                  </p>
                ) : null}
                {value != null ? (
                  <Button
                    variant="ghost"
                    size="sm"
                    onClick={() => {
                      setAmounts((old) => {
                        const next = { ...old };
                        delete next[key];
                        return next;
                      });
                      updatePolicy({ [key]: null });
                    }}
                  >
                    {remove}
                  </Button>
                ) : null}
              </div>
            );
          })}
        </div>
      </fieldset>

      {/* Read-only ceilings summary */}
      <dl className="grid grid-cols-1 gap-3 border-t border-border-subtle pt-4 text-body sm:grid-cols-2">
        <div>
          <dt className="text-caption text-ink-muted">Execution mode</dt>
          <dd className="font-mono text-code text-ink-primary">{draft.execution ?? "any"}</dd>
        </div>
        <div>
          <dt className="text-caption text-ink-muted">Network ceiling</dt>
          <dd className="font-mono text-code text-ink-primary">
            {draft.network_ceiling ?? "open"}
          </dd>
        </div>
      </dl>

      <ConfirmModal
        open={confirmOpen}
        onOpenChange={setConfirmOpen}
        title="Sign and activate organization policy?"
        description="This immediately signs a new Ed25519 policy bundle and enforces its ceilings across all connected runners and projects."
        confirmLabel="Sign & apply policy"
        busy={mutations.savePolicy.isPending}
        disabled={disabled || invalid || !isDirty}
        revisionKey={serverPolicyJson}
        onConfirm={() => {
          if (disabled || invalid || !isDirty) return;
          const savingDraft = draft;
          mutations.savePolicy.mutate(
            { policy: savingDraft },
            {
              onSuccess: () => {
                setLoadedPolicyJson(JSON.stringify(savingDraft));
                allowed.change((model) => model.signedRead(limitsOf(savingDraft)));
                setAmounts({});
                setConfirmOpen(false);
                setSavedNotice("Signed organization policy activated.");
              },
            },
          );
        }}
      >
        {mutations.savePolicy.isError ? <ErrorBanner error={mutations.savePolicy.error} /> : null}
      </ConfirmModal>
    </div>
  );
}

export function SettingsPage({ scope }: { scope: SettingsScope }) {
  const navigate = useNavigate();
  const {
    theme,
    density,
    reducedMotion,
    notificationsEnabled,
    setTheme,
    setDensity,
    setReducedMotion,
    setNotificationsEnabled,
  } = useTheme();

  const { activeProject, activeWorkspace } = useActiveProject();
  const { initQuery, maintenanceReason, workspaceReady } = useMaintenanceState();
  const effectiveConfigQuery = useConfig(undefined, workspaceReady, activeProject);
  const policyQuery = usePolicyStatus(workspaceReady);
  const adoptionQuery = useAdoptionStatus(undefined, workspaceReady, activeProject);
  const settingsMutations = useSettingsMutations();

  const [hasUnsavedDraft, setHasUnsavedDraft] = useState(false);
  usePendingSettingsGuard(hasUnsavedDraft);
  useProjectSwitchGuard(
    hasUnsavedDraft && scope === "project",
    "Switching projects discards your unsaved project configuration edits.",
  );
  const leave = useBlocker({
    disabled: !hasUnsavedDraft,
    enableBeforeUnload: true,
    withResolver: true,
    shouldBlockFn: ({ current, next }) => current.pathname !== next.pathname,
  });
  useEffect(() => {
    if (!hasUnsavedDraft && leave.status === "blocked") leave.proceed();
  }, [hasUnsavedDraft, leave]);
  const [promoteConfirm, setPromoteConfirm] = useState<{
    pack_ref: string;
    project_id: string;
    currentNum: number;
    targetNum: number;
  } | null>(null);

  const isAdmin = hasMinimumRole(initQuery.data?.role, "admin");
  const canEditConfig = isAdmin;
  const policy = policyQuery.data?.policy;
  const effectiveConfig: Config | null =
    effectiveConfigQuery.data && !isConfigSourceView(effectiveConfigQuery.data)
      ? effectiveConfigQuery.data
      : null;

  const requestScopeSwitch = (next: string) => {
    if (next === scope || (next !== "person" && next !== "project" && next !== "organization"))
      return;
    void navigate({ to: "/settings/$scope", params: { scope: next }, replace: true });
  };

  return (
    <main className="mx-auto w-full max-w-5xl min-w-0 px-4 py-7 md:px-9 md:py-9 space-y-6 [overflow-wrap:anywhere] [&_:is(input,select,textarea,button,summary)]:scroll-mt-60 pointer-coarse:[&_button:not([role=switch])]:min-h-[44px]">
      <div>
        <h1 className="text-[1.625rem] font-semibold tracking-tight text-ink-primary">Settings</h1>
        <p className="mt-1 text-label text-ink-muted">
          Check your access, change how Yunta looks or edit configuration.
        </p>
      </div>
      <div className="rounded-lg border border-border-subtle divide-y divide-border-subtle">
        <details className="group">
          <summary className="flex items-center gap-3 px-4 py-3 cursor-pointer text-ink-muted hover:bg-ctrl-highlight">
            <Monitor className="size-4 shrink-0" />
            <span className="min-w-0">
              <strong className="block text-label font-semibold text-ink-primary">
                Connection and access
              </strong>
              <span className="block mt-1 text-caption [overflow-wrap:anywhere]">
                {[activeWorkspace, activeProject ?? "Default project", initQuery.data?.role]
                  .filter(Boolean)
                  .join(" · ")}
              </span>
            </span>
            <ChevronRight className="size-4 ml-auto group-open:rotate-90" />
          </summary>
          <div className="space-y-2 px-5 pb-4 text-label [overflow-wrap:anywhere]">
            <p>
              {initQuery.data?.actor_id ? `Signed in as ${initQuery.data.actor_id}. ` : ""}
              {canEditConfig
                ? "You can edit configuration."
                : "Configuration is read only for your role."}
            </p>
            <div className="flex flex-wrap gap-4">
              <Link to="/daemon" className="text-tone-accent-fg hover:underline">
                Check daemon
              </Link>
              <Link to="/workspace" className="text-tone-accent-fg hover:underline">
                Workspace permissions
              </Link>
            </div>
          </div>
        </details>
        <details className="group">
          <summary className="flex items-center gap-3 px-4 py-3 cursor-pointer text-ink-muted hover:bg-ctrl-highlight">
            <Palette className="size-4 shrink-0" />
            <span>
              <strong className="block text-label font-semibold text-ink-primary">
                Appearance &amp; preferences
              </strong>
              <span className="block mt-1 text-caption capitalize">
                {theme} · {density}
              </span>
            </span>
            <ChevronRight className="size-4 ml-auto group-open:rotate-90" />
          </summary>
          <div className="px-5 pb-4 space-y-4">
            <p className="text-caption text-ink-muted">
              Changes apply immediately in this browser.
            </p>
            <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
              <div>
                <label htmlFor="settings-theme" className="block text-label text-ink-primary">
                  Theme
                </label>
                <select
                  id="settings-theme"
                  value={theme}
                  onChange={(e) => setTheme(e.target.value as ThemePreference)}
                  className={`${inputStyle} mt-1.5`}
                >
                  <option value="system">System</option>
                  <option value="light">Light</option>
                  <option value="dark">Dark</option>
                  <option value="high-contrast-light">High contrast (Light)</option>
                  <option value="high-contrast-dark">High contrast (Dark)</option>
                </select>
              </div>

              <div>
                <label htmlFor="settings-density" className="block text-label text-ink-primary">
                  Density
                </label>
                <select
                  id="settings-density"
                  value={density}
                  onChange={(e) => setDensity(e.target.value as DensityPreference)}
                  className={`${inputStyle} mt-1.5`}
                >
                  <option value="compact">Compact</option>
                  <option value="default">Default</option>
                  <option value="comfortable">Comfortable</option>
                </select>
              </div>
            </div>

            <div className="divide-y divide-border-subtle border-t border-border-subtle">
              <ToggleRow
                id="settings-reduced-motion"
                label="Reduce motion"
                description="Replaces transitions and live activity pulses with static indicators."
                checked={reducedMotion}
                onCheckedChange={setReducedMotion}
              />
              <ToggleRow
                id="settings-notifications"
                label="In-app decision alerts"
                description="Reflects waiting decision counts in the browser tab title and alerts."
                checked={notificationsEnabled}
                onCheckedChange={setNotificationsEnabled}
              />
            </div>
          </div>
        </details>
      </div>

      <h2 className="text-title3 text-ink-primary">Configuration</h2>
      <Tabs.Root
        value={scope}
        onValueChange={requestScopeSwitch}
        activationMode="manual"
        className="space-y-6"
      >
        <Tabs.List
          aria-label="Settings scope"
          className="flex items-center gap-1 border-b border-border-subtle"
        >
          {(
            [
              ["person", "Person"],
              ["project", "Project"],
              ["organization", "Organization"],
            ] as const
          ).map(([key, label]) => (
            <Tabs.Trigger
              key={key}
              value={key}
              className={`min-h-[44px] min-w-0 flex-auto sm:flex-none border-b-2 px-1 sm:px-3.5 py-2 text-label font-medium cursor-pointer ${
                scope === key
                  ? "border-tone-accent-solid text-ink-primary"
                  : "border-transparent text-ink-muted hover:text-ink-primary"
              }`}
            >
              {label}
            </Tabs.Trigger>
          ))}
        </Tabs.List>
        <Tabs.Content value="person">
          <div className="space-y-6">
            {maintenanceReason ? (
              <MaintenanceNotice reason={maintenanceReason} />
            ) : (
              <ConfigurationEditor
                key="person"
                effectiveConfig={null}
                scope="person"
                project={null}
                title="Personal configuration"
                description="Overrides stored in ~/.yunta/config.yaml for your local machine."
                canEdit={canEditConfig}
                workspaceReady={workspaceReady}
                onDirtyChange={setHasUnsavedDraft}
              />
            )}

            <section className="space-y-2 border-t border-border-subtle pt-5">
              <h2 className="text-title3 text-ink-primary">Operations</h2>
              <div className="flex flex-wrap gap-4 text-label">
                <Link to="/packs" className="text-tone-accent-fg hover:underline">
                  Packs →
                </Link>
                <Link to="/providers" className="text-tone-accent-fg hover:underline">
                  Providers →
                </Link>
                <Link to="/daemon" className="text-tone-accent-fg hover:underline">
                  Daemon →
                </Link>
              </div>
            </section>
          </div>
        </Tabs.Content>
        <Tabs.Content value="project">
          {maintenanceReason ? (
            <MaintenanceNotice reason={maintenanceReason} />
          ) : (
            <div className="space-y-6">
              <ConfigurationEditor
                key={`project:${activeProject ?? "default"}`}
                scope="project"
                effectiveConfig={effectiveConfig}
                project={activeProject}
                title="Project configuration"
                description="Changes apply to this project after you save .yunta/config.yaml."
                canEdit={canEditConfig}
                workspaceReady={workspaceReady}
                onDirtyChange={setHasUnsavedDraft}
              />
              {effectiveConfigQuery.isError ? (
                <ErrorBanner
                  error={effectiveConfigQuery.error}
                  onRetry={() => void effectiveConfigQuery.refetch()}
                />
              ) : null}
              {policyQuery.isError ? (
                <ErrorBanner error={policyQuery.error} onRetry={() => void policyQuery.refetch()} />
              ) : null}
              {adoptionQuery.isError ? (
                <ErrorBanner
                  error={adoptionQuery.error}
                  onRetry={() => void adoptionQuery.refetch()}
                />
              ) : null}
              {/* Active organization ceilings shown directly beside capped project settings */}
              <section className="space-y-3">
                <h2 className="text-title3 text-ink-primary">Project settings & active ceilings</h2>
                <div className="divide-y divide-border-subtle border-y border-border-subtle text-body">
                  <div className="flex flex-wrap items-center justify-between gap-2 py-3">
                    <div>
                      <p className="font-medium text-ink-primary">Telemetry collection</p>
                      <p className="text-caption text-ink-muted">
                        Project setting:{" "}
                        <span className="font-mono">
                          {effectiveConfig?.metrics_enabled === false ? "disabled" : "enabled"}
                        </span>
                      </p>
                    </div>
                    <TonePill tone={policy?.metrics_allowed === false ? "warning" : "neutral"}>
                      Org ceiling: {policy?.metrics_allowed === false ? "disabled" : "allowed"}
                    </TonePill>
                  </div>

                  <div className="flex flex-wrap items-center justify-between gap-2 py-3">
                    <div>
                      <p className="font-medium text-ink-primary">Adoption level</p>
                      <p className="text-caption text-ink-muted">
                        Effective:{" "}
                        <span className="font-mono text-ink-primary">
                          {formatAdoptionLevel(
                            adoptionQuery.data?.effective_level ??
                              effectiveConfig?.adoption_level ??
                              0,
                          )}
                        </span>
                      </p>
                    </div>
                    <div className="flex items-center gap-2">
                      <TonePill tone="neutral">
                        Org ceiling:{" "}
                        {formatAdoptionLevel(
                          adoptionQuery.data?.policy_max_level ?? policy?.adoption_max_level ?? 3,
                        )}
                      </TonePill>
                      {isAdmin && adoptionQuery.data
                        ? (() => {
                            const currentNum = adoptionLevelToNumber(
                              adoptionQuery.data.current_level,
                            );
                            const maxNum = adoptionLevelToNumber(
                              adoptionQuery.data.policy_max_level ??
                                policy?.adoption_max_level ??
                                3,
                            );
                            const atCeiling = currentNum >= maxNum;
                            return (
                              <Button
                                variant="secondary"
                                size="sm"
                                disabled={atCeiling || settingsMutations.promoteAdoption.isPending}
                                onClick={() => {
                                  if (!adoptionQuery.data) return;
                                  settingsMutations.promoteAdoption.reset();
                                  setPromoteConfirm({
                                    pack_ref: adoptionQuery.data.pack_ref,
                                    project_id: adoptionQuery.data.project_id,
                                    currentNum,
                                    targetNum: Math.min(maxNum, currentNum + 1),
                                  });
                                }}
                              >
                                {atCeiling ? "At ceiling" : "Promote level…"}
                              </Button>
                            );
                          })()
                        : null}
                    </div>
                  </div>

                  {!promoteConfirm && settingsMutations.promoteAdoption.isError ? (
                    <div className="py-2">
                      <ErrorBanner error={settingsMutations.promoteAdoption.error} />
                    </div>
                  ) : null}

                  <div className="flex flex-wrap items-center justify-between gap-2 py-3">
                    <div>
                      <p className="font-medium text-ink-primary">Knowledge sources & triggers</p>
                      <p className="text-caption text-ink-muted">
                        {effectiveConfig?.knowledge_sources?.length ?? 0} sources ·{" "}
                        {effectiveConfig?.knowledge_rag_sources?.length ?? 0} search indexes ·{" "}
                        {effectiveConfig?.ingestion_routes?.length ?? 0} event triggers
                      </p>
                    </div>
                    <Link
                      to="/knowledge"
                      className="text-label text-tone-accent-fg hover:underline"
                    >
                      Inspect knowledge →
                    </Link>
                  </div>

                  {policy?.max_tokens_per_run != null ? (
                    <div className="flex flex-wrap items-center justify-between gap-2 py-3">
                      <div>
                        <p className="font-medium text-ink-primary">Token budget per run</p>
                        <p className="text-caption text-ink-muted">
                          Project cap:{" "}
                          <span className="font-mono">
                            {formatTokens(effectiveConfig?.limits.weighted_tokens_per_run ?? 0)}
                          </span>
                        </p>
                      </div>
                      <TonePill tone="warning">
                        Org ceiling:{" "}
                        {policy.max_tokens_per_run === 0
                          ? "0 · Unbounded"
                          : formatTokens(policy.max_tokens_per_run)}
                      </TonePill>
                    </div>
                  ) : null}
                </div>
              </section>
            </div>
          )}
        </Tabs.Content>
        <Tabs.Content value="organization">
          {maintenanceReason ? (
            <MaintenanceNotice reason={maintenanceReason} />
          ) : (
            <div className="space-y-8">
              {policyQuery.isLoading ? (
                <LoadingSkeleton rows={3} label="Loading organization policy" />
              ) : policyQuery.isError ? (
                <ErrorBanner error={policyQuery.error} onRetry={() => void policyQuery.refetch()} />
              ) : policyQuery.data ? (
                <OrganizationPolicySection
                  policy={policyQuery.data.policy}
                  active={policyQuery.data.active}
                  keyId={policyQuery.data.key_id}
                  gatewayEnabled={policyQuery.data.gateway_enabled}
                  isAdmin={isAdmin}
                  onDirtyChange={setHasUnsavedDraft}
                />
              ) : null}
              <OrganizationsAndTeamsSection workspaceReady={workspaceReady} />
            </div>
          )}
        </Tabs.Content>
      </Tabs.Root>

      <ConfirmModal
        open={Boolean(promoteConfirm)}
        onOpenChange={(open) => {
          if (!open) {
            setPromoteConfirm(null);
            settingsMutations.promoteAdoption.reset();
          }
        }}
        title="Promote project adoption level?"
        description={
          promoteConfirm
            ? `Advance ${promoteConfirm.pack_ref} (${promoteConfirm.project_id}) from ${formatAdoptionLevel(promoteConfirm.currentNum)} to ${formatAdoptionLevel(promoteConfirm.targetNum)}.`
            : ""
        }
        confirmLabel="Promote level"
        busy={settingsMutations.promoteAdoption.isPending}
        disabled={!isAdmin}
        onConfirm={() => {
          if (!isAdmin || !promoteConfirm) return;
          settingsMutations.promoteAdoption.mutate(
            {
              pack_ref: promoteConfirm.pack_ref,
              project_id: promoteConfirm.project_id,
              target_level: promoteConfirm.targetNum,
            },
            { onSuccess: () => setPromoteConfirm(null) },
          );
        }}
      >
        {settingsMutations.promoteAdoption.isError ? (
          <ErrorBanner error={settingsMutations.promoteAdoption.error} />
        ) : null}
      </ConfirmModal>

      <ConfirmModal
        open={leave.status === "blocked"}
        onOpenChange={(open) => {
          if (!open && leave.status === "blocked") leave.reset();
        }}
        title="Discard unsaved configuration edits?"
        description="Leaving this scope discards your changes."
        confirmLabel="Discard and leave"
        confirmTone="danger"
        onConfirm={() => {
          if (leave.status === "blocked") leave.proceed();
        }}
      />
    </main>
  );
}
