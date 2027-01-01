import { Link, useBlocker, useNavigate, useSearch } from "@tanstack/react-router";
import {
  AlertTriangle,
  Check,
  ChevronRight,
  CodeXml,
  Eye,
  GitBranch,
  List,
  Lock,
  RefreshCw,
  Save,
  Shield,
  Wrench,
} from "lucide-react";
import {
  type ReactNode,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { registeredProjects } from "../../components/projectTargets";
import { ErrorBanner, LoadingSkeleton, MaintenanceNotice } from "../../components/StateNotice";
import { Button, ModalDialog, TonePill } from "../../components/ui";
import { loadDomainWasm } from "../../lib/domainWasm";
import { formatLimit, formatWhen } from "../../lib/format";
import { type HighlightedToken, highlightCodeLines } from "../../lib/highlighter";
import { useActiveProject, useProjectSwitchGuard } from "../../lib/project";
import { type DensityPreference, type ThemePreference, useTheme } from "../../lib/theme";
import { useNow } from "../../lib/useNow";
import { counted } from "../../lib/words";
import {
  extractConflictFoundSha,
  hasMinimumRole,
  isConflictError,
  YuntaRpcError,
} from "../../protocol/client";
import type {
  Config,
  ConfigForm,
  ConfigSourceView,
  ExpectedRevision,
  OrgPolicy,
  PendingMigrationView,
  PolicyStatusView,
  ResolvedWorkspaceNames,
  SettingsGroup,
} from "../../protocol/generated";
import { ownerKey, useSharedSource } from "../../protocol/ownerSettings";
import {
  useAdoptionStatus,
  useConfig,
  useInitialize,
  useMaintenanceState,
  useMigrationApplyMutation,
  useMigrationPlan,
  usePolicyStatus,
  useProjectInitMutation,
  useProjectInitPreview,
  useProjects,
  useSettingsMutations,
} from "../../protocol/queries";
import { Connectors } from "../connectors/Connectors";
import { AllowedModels, type ModelLimits } from "../models/allowedModels";
import { Connected } from "../models/connected";
import { LinkedAccounts } from "../organizations/LinkedAccounts";
import { OrganizationsAndTeamsSection } from "../organizations/OrganizationsAndTeamsSection";
import { useOrganizationAccess } from "../organizations/useOrganizationAccess";
import { SetupReturnTarget, usePendingSettingsGuard } from "../work/SetupReturn";
import { type ConnectorEdits, ConnectorPolicy, connectorLimits } from "./ConnectorPolicy";
import {
  hasLimitError,
  limitWritten,
  OrganizationLimits,
  type WrittenLimits,
} from "./OrganizationLimits";
import { OrganizationModels } from "./OrganizationModels";
import { ProjectDelivery } from "./ProjectDelivery";
import { ProjectSources } from "./ProjectSources";
import { PullRequestSettings } from "./PullRequestSettings";
import {
  NoSelection,
  SettingsProjects,
  scopeLabel,
  useSettingsSelection,
} from "./SettingsDirectory";
import { SettingsFields, type SettingsSurface } from "./SettingsFields";
import { SettingsNavigation } from "./SettingsNavigation";
import { SettingsReview } from "./SettingsReview";
import { ChoiceGroup, inputStyle, SettingSwitch } from "./SettingsValues";
import type { SettingsScope } from "./sections";
import { adoptionLevels, adoptionLevelToNumber, formatAdoptionLevel } from "./settingsChoices";
import { useAgentProfileSettings } from "./useAgentProfileSettings";
import { type Change, FieldValidation, samePath, useSettingsForm } from "./useSettingsForm";
import { computeLineDiff, type DiffPreviewLine } from "./yamlDiff";

export interface SettingsSearchParams {
  /** The profile whose list of who takes over opens with the page. */
  takes_over_from?: string;
  organization?: string;
  project?: string;
  owner?: string;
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

/** The page identifies the task. This choice identifies the file an edit changes. */
function ConfigurationEditor({
  surface = "general",
  overview,
  effectiveConfig,
  scope: layer,
  project,
  parent,
  canEdit,
  onDirtyChange,
}: {
  scope: "person" | "project" | SettingsGroup;
  parent?: SettingsGroup;
  surface?: SettingsSurface;
  overview?: ReactNode;
  effectiveConfig: Config | null;
  /** The project of the settings, or the one a person looks at, whose choice can be stricter. */
  project: string | null;
  canEdit: boolean;
  onDirtyChange: (dirty: boolean) => void;
}) {
  const focused = surface !== "general";
  const local = !useInitialize().data?.capabilities.includes("remote");
  const shared = typeof layer === "object" ? layer : undefined;
  const scope = typeof layer === "object" ? "shared" : layer;
  const { label: target, aliases, known } = useCheckout(project, scope === "project");
  const effectiveProject = scope === "project" ? project : null;
  const { activeProject, activeWorkspace } = useActiveProject();
  const personal = scope === "person";
  const file = useConfig(scope === "shared" ? undefined : scope, !shared, effectiveProject);
  const defaults = useSharedSource(shared?.owner);
  const configQuery = shared ? defaults : file;
  const impact = shared
    ? scopeLabel(shared)
    : personal
      ? "Only on this computer"
      : aliases.length
        ? `Shared checkout · ${[target, ...aliases].join(", ")}`
        : known && local
          ? `Only ${target}`
          : `Repository settings · ${target}`;
  const migrationsApplyToTarget = !focused && (!effectiveProject || effectiveProject === "default");
  const migrationPlanQuery = useMigrationPlan("config_yaml", migrationsApplyToTarget);
  const mutations = useSettingsMutations(shared?.owner);
  const initProjectMutation = useProjectInitMutation();
  const applyMigrationMutation = useMigrationApplyMutation();

  const sourceView = shared ? defaults.data : isConfigSourceView(file.data) ? file.data : null;
  const savedSource = sourceView?.source ?? "";
  const savedRevision = sourceView?.revision ?? null;
  const showEmptyProjectInit =
    !focused && scope === "project" && sourceView !== null && savedRevision === null;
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
  const [reviewBase, setReviewBase] = useState<ConfigForm>();
  const [savedNotice, setSavedNotice] = useState<string | null>(null);
  const [conflictSha, setConflictSha] = useState<string | null>(null);
  const [conflictActive, setConflictActive] = useState(false);
  const [overwriteConfirmOpen, setOverwriteConfirmOpen] = useState(false);

  const [advanced, setAdvanced] = useState(false);
  const [discardOpen, setDiscardOpen] = useState(false);
  const [focusPath, setFocusPath] = useState<string[]>();
  const { form, values, pending, issue, incomplete, reject, resolve, change, reset } =
    useSettingsForm(
      typeof layer === "object" ? layer.owner : layer,
      project,
      draft,
      setDraft,
      Boolean(initializedFor && !advanced),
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
    if (form?.source === savedSource) setReviewBase(form);
    changed();
    change(...edits);
  };
  const profiles = useAgentProfileSettings(scope === "project" ? target : null, form, edit);
  const unfinished = !profiles.settings.model.canSave();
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
    const hasLocalEdits = sameTarget && (pending || profiles.adding || draft !== loadedSource);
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
    profiles.adding,
  ]);

  const isDirty = initializedFor !== null && (pending || profiles.adding || draft !== loadedSource);
  useLayoutEffect(() => {
    const control = document.activeElement;
    if (isDirty && control?.closest("[data-setting-path]")) {
      control.scrollIntoView?.({ block: "nearest", inline: "nearest" });
    }
  }, [isDirty]);
  const latestDraftRef = useRef(draft);
  latestDraftRef.current = draft;
  useEffect(() => {
    onDirtyChange(isDirty);
    return () => onDirtyChange(false);
  }, [isDirty, onDirtyChange]);

  const { mutate: checkYaml } = mutations.checkConfig;
  const previewYaml =
    !shared && advanced && canEdit && isDirty && !busy && !mutations.saveConfig.isError;
  useEffect(() => {
    if (!previewYaml) return;
    const timer = window.setTimeout(() => {
      checkYaml({
        scope,
        source: draft,
        ...(effectiveProject ? { project: effectiveProject } : {}),
      });
    }, 350);
    return () => window.clearTimeout(timer);
  }, [previewYaml, checkYaml, scope, draft, effectiveProject]);
  const diagnostics = mutations.checkConfig.data?.diagnostics;
  const invalidYaml =
    Boolean(diagnostics?.length) ||
    (mutations.saveConfig.error instanceof YuntaRpcError &&
      mutations.saveConfig.error.rule === "config_parse");

  const performSave = (expected: ExpectedRevision) => {
    if (!canEdit || busy || pending || invalidYaml) return;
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

  // What takes the whole draft waits until it holds the profile being added.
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
    yaml: () => setAdvanced(true),
  };
  const takeWhole = (step: keyof typeof steps) => {
    if (!profiles.adding) return steps[step]();
    profiles.act({ kind: "create_agent_profile" });
    setWaits(step);
  };
  useEffect(() => {
    if (waits === null || (pending && !problem)) return;
    setWaits(null);
    if (!problem) steps[waits]();
  });

  const saveDraft =
    canEdit && (advanced || isDirty) ? (
      <Button
        variant="primary"
        size="sm"
        disabled={
          !isDirty ||
          busy ||
          pending ||
          invalidYaml ||
          unfinished ||
          conflictActive ||
          (awaitingSavedRevision && configQuery.isFetching)
        }
        onClick={() => takeWhole("save")}
      >
        <Save className="hidden h-3.5 w-3.5 sm:block" />
        <span>
          {mutations.saveConfig.isPending
            ? "Saving…"
            : shared
              ? `Save for ${shared.label}`
              : "Save"}
        </span>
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
    return focused ? (
      <p className="text-body text-ink-muted">
        Open Yunta locally to edit settings on this computer.
      </p>
    ) : (
      <section className="space-y-2 text-body text-ink-body">
        <h1>This computer</h1>
        <p>
          Open Yunta locally to edit settings on this computer. To edit a repository, open{" "}
          <Link
            className="text-tone-accent-fg underline"
            to="/settings/$scope"
            params={{ scope: "projects" }}
          >
            Projects
          </Link>
          .
        </p>
      </section>
    );
  const projectAccess = scope === "project" && (
    <div className="space-y-3">
      <ProjectDelivery project={project ?? "default"} label={target} />
      <ProjectSources
        project={project ?? "default"}
        workspace={activeProject === project ? activeWorkspace : null}
      />
    </div>
  );
  const actions =
    isDirty || advanced || savedNotice || conflictActive || issue || mutations.saveConfig.isError;
  return (
    <section className="min-w-0 space-y-4">
      {!focused && (
        <div>
          <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2">
            <div className="min-w-0 flex-1 basis-40">
              {parent && (
                <Link
                  to="/settings/$scope"
                  params={{ scope: "projects" }}
                  search={{ owner: ownerKey(parent.owner) }}
                  aria-label="Back to projects"
                  className="mb-1 inline-flex min-h-7 items-center gap-1 text-label text-ink-muted hover:text-ink-primary hover:underline"
                >
                  Projects <ChevronRight aria-hidden className="size-3.5" />
                </Link>
              )}
              <h1>{personal ? "This computer" : target}</h1>
            </div>
            <div className="flex min-w-0 max-w-full flex-wrap items-center gap-2">
              <Button
                size="sm"
                variant="ghost"
                aria-label={advanced ? "Fields" : "Advanced YAML"}
                title={advanced ? "Show fields" : "Advanced YAML"}
                disabled={pending || unfinished || busy}
                onClick={() => (advanced ? setAdvanced(false) : takeWhole("yaml"))}
              >
                {advanced ? (
                  <List className="size-4" aria-hidden />
                ) : (
                  <CodeXml className="size-4" aria-hidden />
                )}
                {advanced ? "Fields" : "YAML"}
              </Button>
            </div>
          </div>
          <p className="mt-1.5 text-body text-ink-muted">
            {personal ? (
              "Private settings for local work. Shared projects and connected apps use their own defaults."
            ) : parent ? (
              <>
                Inherits from <strong className="font-medium text-ink-body">{parent.label}</strong>.{" "}
                {aliases.length
                  ? `This checkout also serves ${aliases.join(", ")}. Repository settings affect all of them.`
                  : known && local
                    ? `Changes apply only to ${target}.`
                    : `Changes update the repository settings for ${target}.`}
              </>
            ) : (
              impact
            )}
          </p>
        </div>
      )}
      {/* Wait for the form so a late preview cannot remount an open consent dialog. */}
      {!advanced && !form && (issue || configQuery.isError) && projectAccess}
      <div
        data-idle={!actions}
        className="settings-actions sticky top-[52px] lg:top-[58px] z-10 space-y-1 border-b border-border-subtle bg-surface-base py-2"
      >
        <div className="flex flex-wrap items-center gap-1 empty:hidden sm:gap-2 max-sm:[&>button]:px-1.5">
          {isDirty ? (
            <span className="mr-auto text-label text-ink-muted">
              <TonePill tone="warning">unsaved</TonePill> <span className="ml-1.5">{impact}</span>
            </span>
          ) : null}
          {isDirty ? (
            <>
              <Button
                size="sm"
                variant="ghost"
                disabled={busy}
                onClick={() => setDiscardOpen(true)}
              >
                Discard
              </Button>
              <Button
                variant="secondary"
                size="sm"
                disabled={busy || pending || unfinished}
                aria-haspopup="dialog"
                aria-label="Review changes"
                onClick={() => takeWhole("diff")}
              >
                <Eye className="hidden h-3.5 w-3.5 sm:block" aria-hidden />
                <span>
                  Review<span className="max-sm:hidden"> changes</span>
                </span>
              </Button>
            </>
          ) : null}
          {saveDraft}
        </div>
        <div
          ref={surface === "delivery" ? undefined : setupTarget}
          data-setup=""
          className="empty:hidden"
        />
        {conflictActive ? (
          <div
            className="flex flex-wrap items-center gap-2 text-label text-tone-warning-fg"
            role="status"
          >
            {shared
              ? "Shared settings or projects changed. Your draft is safe."
              : "File changed on disk. Your draft is safe."}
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
        <div id="settings-feedback" className="max-h-[25dvh] overflow-y-auto empty:hidden">
          {savedNotice ? (
            <div
              role="status"
              className="flex items-center gap-2 rounded-md bg-tone-success-bg px-3 py-2 text-label text-tone-success-fg"
            >
              <Check className="h-4 w-4" />
              <span>{savedNotice}</span>
            </div>
          ) : null}

          {!conflictActive && mutations.saveConfig.isError ? (
            <ErrorBanner error={mutations.saveConfig.error} />
          ) : null}

          {advanced && mutations.checkConfig.isError ? (
            <ErrorBanner error={mutations.checkConfig.error} />
          ) : null}

          {diagnostics?.length ? (
            <div
              role="alert"
              className="space-y-1 rounded-md bg-tone-danger-bg p-3 text-label text-tone-danger-fg"
            >
              {diagnostics.map((d) => (
                <p key={`${d.rule}:${d.line}:${d.column}:${d.message}`}>
                  {d.line != null ? (
                    <strong className="block">
                      Line {d.line}
                      {d.column != null ? `, column ${d.column}` : ""}
                    </strong>
                  ) : null}
                  {d.message}
                  {d.fix ? <span className="block">{d.fix}</span> : null}
                </p>
              ))}
            </div>
          ) : null}
        </div>
        {pending && !problem ? (
          <p role="status" className="text-caption text-ink-muted">
            Checking changes…
          </p>
        ) : null}
        {unfinished ? (
          <p role="status" className="text-caption text-ink-muted">
            The new profile needs a name and a model before you save.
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
              <div className="max-h-24 overflow-y-auto text-caption space-y-1">
                <p>{issue.message.replace(/^\[[^\]]+\]\s*/, "")}</p>
                {issue.rule || issue.location ? (
                  <details className="text-ink-muted">
                    <summary className="cursor-pointer">Technical details</summary>
                    <p className="font-mono">
                      {[issue.rule, issue.location].filter(Boolean).join(" ")}
                    </p>
                  </details>
                ) : null}
              </div>
            ) : null}
            <Button
              size="sm"
              onClick={() => {
                reset();
                profiles.forget(form);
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
          profiles.forget(form);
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
            {focused && personal
              ? "Settings on this computer are unavailable. Review or discard your changes."
              : "Read-only access. An administrator can change these settings."}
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
                <h3 className="text-label font-medium text-ink-primary">Set up this project</h3>
              </div>
              {canEdit ? (
                <div className="space-y-3">
                  <p className="text-body text-ink-body">
                    Create a starter configuration with the detected providers and test command.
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
                  Ask a project admin to initialize or edit this configuration.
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
                      A project admin can apply this migration.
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
                  {shared
                    ? "The scope or settings changed. Reload before editing this group again."
                    : "Configuration changed on disk while you were editing. Your draft text is preserved below."}
                </span>
              </div>
              {conflictSha && !shared ? (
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
                  <span>{shared ? "Reload shared settings" : "Reload disk version"}</span>
                </Button>
                {canEdit && !shared ? (
                  <Button
                    variant="primary"
                    size="sm"
                    disabled={busy || pending || unfinished || invalidYaml}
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
              <span className="mb-1.5 block text-caption text-ink-muted">
                <code>{personal ? "~/.yunta/config.yaml" : ".yunta/config.yaml"}</code>
                {loadedRevision ? ` · Revision ${loadedRevision.slice(0, 10)}` : " · New file"}
              </span>
              <textarea
                aria-label={`${scope} configuration YAML`}
                aria-invalid={invalidYaml}
                aria-describedby={invalidYaml ? "settings-feedback" : undefined}
                value={draft}
                readOnly={!canEdit || busy}
                onChange={(e) => {
                  setDraft(e.target.value);
                  setReviewBase(undefined);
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
                projectAccess={projectAccess}
                overview={overview}
                surface={surface}
                shared={Boolean(shared)}
                ownerName={parent?.label}
                showPersonal={local && parent?.owner.kind === "personal"}
                form={form}
                focusPath={focusPath}
                values={values}
                profiles={profiles}
                effective={effectiveConfig}
                personal={scope === "person"}
                canEdit={canEdit && !busy}
                change={edit}
                workspacePreview={(branch, worktree) => (
                  <WorkspaceNamingPreviewSection
                    branchTemplate={branch ?? DEFAULT_BRANCH_TEMPLATE}
                    worktreeTemplate={worktree ?? DEFAULT_WORKTREE_TEMPLATE}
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
              {!focused && <p>Choose YAML to review the source. Your draft stays intact.</p>}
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
            title="Review changes"
            description={impact}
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
            {showDiff ? (
              <SettingsReview
                before={!advanced && reviewBase?.source === savedSource ? reviewBase : undefined}
                after={form}
              >
                <ShikiYamlDiffPreview before={savedSource} after={draft} />
              </SettingsReview>
            ) : null}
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
            {conflictSha && !shared ? (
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
}: {
  branchTemplate: string;
  worktreeTemplate: string;
}) {
  const { previewWorkspace } = useSettingsMutations();
  const previewMutate = previewWorkspace.mutate;
  const [sampleWorkflow, setSampleWorkflow] = useState("fragua");
  const [sampleKey, setSampleKey] = useState("PAY-142");
  const [sampleTitle, setSampleTitle] = useState("Idempotent payment retries");
  const [resolved, setResolved] = useState<ResolvedWorkspaceNames | null>(null);
  const [previewError, setPreviewError] = useState<unknown>(null);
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
      .catch(() => {
        if (cancelled) return;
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
                setPreviewError(rpcErr);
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
    previewMutate,
    wasmRetryNonce,
  ]);

  return (
    <section className="space-y-3 pt-2">
      <div className="flex items-center gap-2">
        <GitBranch className="h-4 w-4 text-ink-muted" />
        <h2 className="text-title3 text-ink-primary">Branch and worktree preview</h2>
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
        <ErrorBanner error={previewError} onRetry={() => setWasmRetryNonce((prev) => prev + 1)} />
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
      <SettingSwitch
        id={id}
        aria-describedby={`${id}-description`}
        checked={checked}
        disabled={disabled}
        onCheckedChange={onCheckedChange}
      />
    </div>
  );
}

function limitsOf({ providers_allow = [], models_allow = [] }: OrgPolicy): ModelLimits {
  return { providers_allow, models_allow };
}

function OrganizationPolicySection({
  status,
  isAdmin,
  onDirtyChange,
}: {
  status: PolicyStatusView;
  isAdmin: boolean;
  onDirtyChange: (dirty: boolean) => void;
}) {
  const { policy, active, key_id: keyId, gateway_enabled: gatewayEnabled } = status;
  const mutations = useSettingsMutations();
  const now = useNow();
  const [draft, setDraft] = useState<OrgPolicy>(policy);
  const [connectorEdits, setConnectorEdits] = useState<ConnectorEdits>();
  const limits = connectorEdits && connectorLimits(connectorEdits);
  const [written, setWritten] = useState<WrittenLimits>({});
  const disabled = !isAdmin || mutations.savePolicy.isPending;
  const [allowed] = useState(() => new Connected(new AllowedModels(limitsOf(policy))));
  useSyncExternalStore(allowed.subscribe, allowed.version);
  const invalid = allowed.model.problem() !== null || hasLimitError(written) || limits === null;
  const [loadedPolicyJson, setLoadedPolicyJson] = useState<string>(() => JSON.stringify(policy));
  const [confirmOpen, setConfirmOpen] = useState(false);
  const [savedNotice, setSavedNotice] = useState<string | null>(null);

  const serverPolicyJson = JSON.stringify(policy);
  const signing = limits ? { ...draft, connectors: { ...draft.connectors, ...limits } } : draft;
  const draftJson = JSON.stringify(signing);
  const isDirty = invalid || draftJson !== serverPolicyJson;
  const endsAt = status.expires_at_ms ?? null;
  const ended = endsAt !== null && endsAt <= now;
  const savedAgain = isAdmin ? "you save it again" : "an administrator saves it again";
  // A policy that ends is worth signing again as it is: it loses its end.
  const canSign = !disabled && !invalid && (isDirty || endsAt !== null);

  useEffect(() => {
    if (serverPolicyJson === loadedPolicyJson) return;
    // Never clobber unsaved local admin policy toggles on background refetches.
    if (!invalid && (draftJson === loadedPolicyJson || draftJson === serverPolicyJson)) {
      setDraft(policy);
      setWritten({});
      setConnectorEdits(undefined);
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
            <h2 className="text-title3 text-ink-primary">
              {ended ? "Signed policy ended" : active ? "Signed policy active" : "Default policy"}
            </h2>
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
            disabled={!canSign}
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
          className="flex items-center gap-2 rounded-md bg-tone-success-bg px-3 py-2 text-label text-tone-success-fg"
        >
          <Check className="h-4 w-4" />
          <span>{savedNotice}</span>
        </div>
      ) : null}

      {mutations.savePolicy.isError ? <ErrorBanner error={mutations.savePolicy.error} /> : null}

      {ended ? (
        <p
          role="alert"
          className="rounded-md bg-tone-warning-bg px-3 py-2 text-label text-tone-warning-fg"
        >
          Ended {formatWhen(endsAt, now)}. Nothing starts until {savedAgain}.
        </p>
      ) : endsAt !== null ? (
        <p className="text-caption text-ink-muted">
          Ends {formatWhen(endsAt, now)}. From then on nothing starts until {savedAgain}.
        </p>
      ) : null}

      <OrganizationModels allowed={allowed} disabled={disabled} onChoose={chooseModels} />

      <ConnectorPolicy
        limits={draft.connectors ?? {}}
        edits={connectorEdits ?? {}}
        invalid={limits === null}
        disabled={disabled}
        onChange={(next) => {
          setSavedNotice(null);
          setConnectorEdits(next);
        }}
      >
        <ToggleRow
          id="policy-connector-approval"
          label="Require approval from another person"
          description="Connections pause until another person approves them. Changes need approval too."
          checked={!!draft.connectors?.require_approval}
          disabled={disabled}
          onCheckedChange={(require_approval) =>
            updatePolicy({ connectors: { ...draft.connectors, require_approval } })
          }
        />
        <ToggleRow
          id="policy-connector-projects"
          label="Require specific projects or teams"
          description="Connections that use All projects pause until each channel links to specific projects or teams."
          checked={!!draft.connectors?.forbid_all_projects}
          disabled={disabled}
          onCheckedChange={(forbid_all_projects) =>
            updatePolicy({ connectors: { ...draft.connectors, forbid_all_projects } })
          }
        />
      </ConnectorPolicy>

      <section className="divide-y divide-border-subtle border-b border-border-subtle">
        <h3 className="pb-3 text-body font-medium text-ink-primary">Run permissions</h3>
        <ToggleRow
          id="policy-metrics-allowed"
          label="Allow telemetry collection"
          description="Let Health and Prometheus collect run statistics."
          checked={draft.metrics_allowed !== false}
          disabled={disabled}
          onCheckedChange={(v) => updatePolicy({ metrics_allowed: v })}
        />
        <ToggleRow
          id="policy-learning-allowed"
          label="Allow learning proposals"
          description="Let Yunta propose a draft pull request for a recurring failure."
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
      </section>

      <OrganizationLimits
        policy={draft}
        written={written}
        status={status}
        disabled={disabled}
        onWrite={(limit, raw) => {
          setWritten((old) => ({ ...old, [limit]: raw }));
          updatePolicy(limitWritten(limit, raw));
        }}
      />

      <fieldset disabled={disabled} className="min-w-0 space-y-2">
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
        title="Sign and activate server policy?"
        description="The signed policy takes effect immediately for all projects and agent profiles. Connections outside its limits pause."
        confirmLabel="Sign & apply policy"
        busy={mutations.savePolicy.isPending}
        disabled={!canSign}
        revisionKey={serverPolicyJson}
        onConfirm={() => {
          if (!canSign) return;
          mutations.savePolicy.mutate(
            { policy: signing },
            {
              onSuccess: ({ policy: signed }) => {
                setLoadedPolicyJson(JSON.stringify(signed));
                setDraft(signed);
                setConnectorEdits(undefined);
                allowed.change((model) => model.signedRead(limitsOf(signed)));
                setWritten({});
                setConfirmOpen(false);
                setSavedNotice("Signed server policy activated.");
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

function Appearance() {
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

  return (
    <section className="space-y-5">
      <div>
        <h1>Appearance</h1>
        <p className="mt-1.5 text-body text-ink-muted">
          Changes apply immediately in this browser.
        </p>
      </div>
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
    </section>
  );
}

type ConfigurationProps = {
  isAdmin: boolean;
  onDirtyChange: (dirty: boolean) => void;
};

function ProjectSettings({
  isAdmin,
  onDirtyChange,
  project: activeProject,
  group,
}: ConfigurationProps & { project: string; group: SettingsGroup }) {
  const effectiveConfigQuery = useConfig(undefined, true, activeProject);
  const policyQuery = usePolicyStatus();
  const adoptionQuery = useAdoptionStatus(undefined, true, activeProject);
  const settingsMutations = useSettingsMutations();
  const [promoteConfirm, setPromoteConfirm] = useState<{
    pack_ref: string;
    project_id: string;
    currentNum: number;
    targetNum: number;
  } | null>(null);

  const policy = policyQuery.data?.policy;
  const organizationLimit = formatLimit({
    cost: policy?.max_cost_per_run,
    tokens: policy?.max_tokens_per_run,
  });
  const effectiveConfig: Config | null =
    effectiveConfigQuery.data && !isConfigSourceView(effectiveConfigQuery.data)
      ? effectiveConfigQuery.data
      : null;

  const overview = (
    <details className="group/effective border-t border-border-subtle">
      <summary className="flex min-h-12 cursor-pointer list-none items-center justify-between gap-2 text-body font-medium text-ink-primary [&::-webkit-details-marker]:hidden">
        Effective settings and limits
        <ChevronRight
          className="size-4 text-ink-muted group-open/effective:rotate-90"
          aria-hidden
        />
      </summary>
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
                  adoptionQuery.data?.effective_level ?? effectiveConfig?.adoption_level ?? 0,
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
                  const currentNum = adoptionLevelToNumber(adoptionQuery.data.current_level);
                  const maxNum = adoptionLevelToNumber(
                    adoptionQuery.data.policy_max_level ?? policy?.adoption_max_level ?? 3,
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
              {counted(effectiveConfig?.knowledge_sources?.length ?? 0, "source", "sources")} ·{" "}
              {counted(
                effectiveConfig?.knowledge_rag_sources?.length ?? 0,
                "search index",
                "search indexes",
              )}{" "}
              ·{" "}
              {counted(
                effectiveConfig?.ingestion_routes?.length ?? 0,
                "event trigger",
                "event triggers",
              )}
            </p>
          </div>
          <Link to="/knowledge" className="text-label text-tone-accent-fg hover:underline">
            Inspect knowledge →
          </Link>
        </div>

        {effectiveConfig ? (
          <div className="flex flex-wrap items-center justify-between gap-2 py-3">
            <div>
              <p className="font-medium text-ink-primary">Limit of each run</p>
              <p className="text-caption tabular-nums text-ink-muted">
                {formatLimit(effectiveConfig.limits.run ?? {}) ?? "No limit"}
              </p>
            </div>
            {organizationLimit ? (
              <TonePill tone="neutral">Organization: {organizationLimit} at most</TonePill>
            ) : null}
          </div>
        ) : null}
      </div>
    </details>
  );
  return (
    <div className="space-y-6">
      <ConfigurationEditor
        key={`project:${activeProject ?? "default"}`}
        scope="project"
        parent={group}
        overview={overview}
        effectiveConfig={effectiveConfig}
        project={activeProject}
        canEdit={isAdmin}
        onDirtyChange={onDirtyChange}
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
        <ErrorBanner error={adoptionQuery.error} onRetry={() => void adoptionQuery.refetch()} />
      ) : null}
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
    </div>
  );
}

function ServerPolicy({ isAdmin, onDirtyChange }: ConfigurationProps) {
  const policyQuery = usePolicyStatus();
  return (
    <section className="space-y-8">
      <div className="space-y-2">
        <h1>Server policy</h1>
        <p className="text-body text-ink-muted">
          These rules apply to every project and agent profile on this server.
        </p>
      </div>
      {policyQuery.isLoading ? (
        <LoadingSkeleton rows={3} label="Loading server policy" />
      ) : policyQuery.isError ? (
        <ErrorBanner error={policyQuery.error} onRetry={() => void policyQuery.refetch()} />
      ) : policyQuery.data ? (
        <OrganizationPolicySection
          status={policyQuery.data}
          isAdmin={isAdmin}
          onDirtyChange={onDirtyChange}
        />
      ) : null}
    </section>
  );
}

function OrganizationSettings({ canLink }: { canLink: boolean }) {
  return (
    <section className="space-y-8">
      <OrganizationsAndTeamsSection workspaceReady />
      {canLink ? (
        <Link
          to="/settings/$scope"
          params={{ scope: "accounts" }}
          className="inline-block text-label text-tone-accent-fg hover:underline"
        >
          Manage linked accounts
        </Link>
      ) : null}
    </section>
  );
}

function useSettingsGuard(guardProject: boolean) {
  const [hasUnsavedDraft, setHasUnsavedDraft] = useState(false);
  usePendingSettingsGuard(hasUnsavedDraft);
  useProjectSwitchGuard(
    hasUnsavedDraft && guardProject,
    "Switching projects discards your unsaved settings.",
  );
  const leave = useBlocker({
    disabled: !hasUnsavedDraft,
    enableBeforeUnload: true,
    withResolver: true,
    shouldBlockFn: ({ current, next }) =>
      current.pathname !== next.pathname ||
      (current.routeId === "/settings/$scope" &&
        next.routeId === "/settings/$scope" &&
        (current.search.organization !== next.search.organization ||
          current.search.owner !== next.search.owner ||
          current.search.project !== next.search.project)),
  });
  useEffect(() => {
    if (!hasUnsavedDraft && leave.status === "blocked") leave.proceed();
  }, [hasUnsavedDraft, leave]);

  const leaveDialog = (
    <ConfirmModal
      open={leave.status === "blocked"}
      onOpenChange={(open) => {
        if (!open && leave.status === "blocked") leave.reset();
      }}
      title="Discard unsaved changes?"
      description="Leaving this page discards your changes."
      confirmLabel="Discard and leave"
      confirmTone="danger"
      onConfirm={() => {
        if (leave.status === "blocked") leave.proceed();
      }}
    />
  );
  return { setHasUnsavedDraft, blocked: leave.status === "blocked", leaveDialog };
}

function useCheckout(project: string | null, enabled: boolean) {
  const projects = useProjects(enabled);
  const items = projects.data?.items;
  const entries = Array.isArray(items) ? registeredProjects(items) : [];
  const name = project === "default" ? null : project;
  const entry = entries.find((row) => row.name === name);
  return {
    label: entry?.label ?? name ?? "Default project",
    known: Boolean(entry?.path),
    aliases: entry?.path
      ? entries
          .filter((row) => row.name !== name && row.path === entry.path)
          .map((row) => row.label)
      : [],
  };
}

function SharedSettings({
  group,
  surface,
  onDirtyChange,
}: {
  group: SettingsGroup;
  surface: "execution" | "delivery";
  onDirtyChange: (dirty: boolean) => void;
}) {
  const agents = surface === "execution";
  const search = { owner: ownerKey(group.owner) };
  return (
    <div className="min-w-0 space-y-6">
      <header>
        <h1>{agents ? "Agents" : "Delivery"}</h1>
        <p className="mt-1.5 text-body text-ink-muted">
          {scopeLabel(group)}.{" "}
          <Link
            to="/settings/$scope"
            params={{ scope: "projects" }}
            search={search}
            className="font-medium text-tone-accent-fg hover:underline"
          >
            View projects
          </Link>
        </p>
      </header>
      {group.can_manage ? (
        <>
          {!agents && <PullRequestSettings group={group} />}
          {!agents && <h2 className="text-title2 text-ink-primary">Git and merge settings</h2>}
          <ConfigurationEditor
            scope={group}
            surface={surface}
            project={null}
            effectiveConfig={null}
            canEdit
            onDirtyChange={onDirtyChange}
          />
        </>
      ) : (
        <p className="max-w-prose text-body text-ink-muted">
          An administrator manages shared settings. Open a project to see the values it uses.
        </p>
      )}
    </div>
  );
}

export function SettingsPage({ scope }: { scope: SettingsScope }) {
  const navigate = useNavigate();
  const {
    organization,
    owner: requestedOwner,
    project: namedProject,
  } = useSearch({ strict: false });
  const { activeProject, activeWorkspace } = useActiveProject();
  const { initQuery, daemonStatusQuery, maintenanceReason, workspaceReady } = useMaintenanceState();
  const isAdmin = hasMinimumRole(initQuery.data?.role, "admin");
  const hostReady = workspaceReady && daemonStatusQuery.data !== undefined;
  const accessProject = useCheckout(activeProject, scope === "access" && hostReady).label;
  const canLink = hostReady && initQuery.data?.can_link_accounts === true;
  const { query: orgs, permissions, canManage } = useOrganizationAccess(hostReady);
  const serverAdmin = isAdmin && permissions.canCreate;
  const local = initQuery.data !== undefined && !initQuery.data.capabilities.includes("remote");
  const selection = useSettingsSelection(scope, activeProject, initQuery.data?.actor_id, hostReady);
  const { selected: group, registration } = selection;
  const { setHasUnsavedDraft, blocked, leaveDialog } = useSettingsGuard(
    scope === "project" && !namedProject,
  );
  const page = useRef<HTMLDivElement>(null);
  const destination = JSON.stringify([scope, selection.id, registration]);
  const previousScope = useRef(destination);
  useEffect(() => {
    if (previousScope.current !== destination) page.current?.focus({ preventScroll: true });
    previousScope.current = destination;
  }, [destination]);

  function section() {
    if (scope === "appearance") return <Appearance />;
    if (scope === "access") {
      return (
        <section className="space-y-5">
          <h1>Connection &amp; access</h1>
          <dl className="divide-y divide-border-subtle border-y border-border-subtle text-body">
            {[
              ["Connected to", window.location.host],
              ["Signed in as", initQuery.data?.actor_id],
              ["Role", initQuery.data?.role],
              ["Workspace", activeWorkspace],
              ["Project", accessProject],
            ].map(([key, value]) =>
              value ? (
                <div key={key} className="flex flex-wrap justify-between gap-x-4 gap-y-1 py-3">
                  <dt className="text-ink-muted">{key}</dt>
                  <dd className="font-medium text-ink-primary">{value}</dd>
                </div>
              ) : null,
            )}
          </dl>
          <p className="text-body text-ink-body">
            {isAdmin ? "You can edit configuration." : "Configuration is read only for your role."}
          </p>
          <div className="flex flex-wrap gap-4 text-label">
            <Link to="/daemon" className="text-tone-accent-fg hover:underline">
              Check daemon
            </Link>
            <Link to="/workspace" className="text-tone-accent-fg hover:underline">
              Workspace permissions
            </Link>
          </div>
        </section>
      );
    }
    if (maintenanceReason) return <MaintenanceNotice reason={maintenanceReason} />;
    if (!hostReady) {
      const status = initQuery.isError ? initQuery : daemonStatusQuery;
      return status.isError ? (
        <ErrorBanner error={status.error} onRetry={() => void status.refetch()} />
      ) : (
        <LoadingSkeleton rows={3} label="Loading settings" />
      );
    }
    switch (scope) {
      case "execution":
      case "delivery":
        return group ? (
          <SharedSettings
            key={destination}
            surface={scope}
            group={group}
            onDirtyChange={setHasUnsavedDraft}
          />
        ) : (
          <NoSelection selection={selection} />
        );
      case "person":
        return local ? (
          <ConfigurationEditor
            key="person"
            effectiveConfig={null}
            scope="person"
            project={null}
            canEdit={serverAdmin}
            onDirtyChange={setHasUnsavedDraft}
          />
        ) : (
          <p>Open Yunta locally to manage private settings.</p>
        );
      case "projects":
        return group ? (
          <SettingsProjects
            key={destination}
            group={group}
            canAdd={serverAdmin}
            refresh={selection.query.refetch}
          />
        ) : (
          <NoSelection selection={selection} />
        );
      case "project":
        return group && registration ? (
          <ProjectSettings
            key={destination}
            group={group}
            project={registration}
            isAdmin={isAdmin}
            onDirtyChange={setHasUnsavedDraft}
          />
        ) : (
          <NoSelection selection={selection} />
        );
      case "policy":
        return <ServerPolicy isAdmin={serverAdmin} onDirtyChange={setHasUnsavedDraft} />;
      case "organization":
        if (orgs.isError)
          return <ErrorBanner error={orgs.error} onRetry={() => void orgs.refetch()} />;
        if (!orgs.data) return <LoadingSkeleton rows={2} label="Checking organization access" />;
        if (!canManage && !permissions.canCreate) {
          return (
            <section className="space-y-3">
              <h1>Organization</h1>
              <p className="text-body text-ink-muted">
                You don’t manage any organizations on this server.
              </p>
              <Link to="/workspace" className="text-label text-tone-accent-fg hover:underline">
                View workspaces
              </Link>
            </section>
          );
        }
        return <OrganizationSettings canLink={canLink && canManage} />;
      case "connectors": {
        const standalone = local ? "personal" : "server";
        const owner = requestedOwner ?? selection.id;
        const id =
          organization ??
          (owner?.startsWith("organization:") ? owner.slice("organization:".length) : undefined);
        const target = (org: string | undefined) => (org ? `organization:${org}` : standalone);
        const settingsLink = (next: "projects" | "delivery", org: string | undefined) => {
          const key = target(org);
          if (!selection.groups.some((entry) => ownerKey(entry.owner) === key)) return null;
          return (
            <Link
              to="/settings/$scope"
              params={{ scope: next }}
              search={{ owner: key }}
              className="inline-flex min-h-11 items-center gap-1 text-label font-medium text-tone-accent-fg hover:underline"
            >
              {next === "projects" ? "View projects" : "Pull request settings"}
              <ChevronRight className="size-4" aria-hidden />
            </Link>
          );
        };
        return (
          <Connectors
            key={id ?? ""}
            projectsLink={(org) => settingsLink("projects", org)}
            initialOrganization={id}
            onOrganizationChange={(org) =>
              void navigate({
                to: "/settings/$scope",
                params: { scope: "connectors" },
                search: { owner: target(org) },
                resetScroll: false,
              })
            }
            pullRequestsLink={(org) => settingsLink("delivery", org)}
            onDirtyChange={setHasUnsavedDraft}
            onAccounts={() =>
              void navigate({ to: "/settings/$scope", params: { scope: "accounts" } })
            }
          />
        );
      }
      case "accounts":
        return canLink ? (
          <LinkedAccounts />
        ) : (
          <section>
            <h1>Linked accounts</h1>
            <p className="mt-1.5 text-body text-ink-muted">
              A server admin can link an account for you.
            </p>
          </section>
        );
    }
  }

  return (
    <main className="mx-auto grid w-full min-w-0 max-w-6xl grid-cols-1 gap-3 px-4 py-4 md:px-7 md:py-7 min-[841px]:grid-cols-[13.5rem_minmax(0,1fr)] min-[841px]:gap-10 min-[841px]:py-10 lg:gap-16 lg:px-9 lg:py-12 [overflow-wrap:anywhere] [&_:is(input,select,textarea,button,summary)]:scroll-mt-60 pointer-coarse:[&_button:not([role=switch])]:min-h-[44px]">
      <SettingsNavigation
        scope={scope}
        selection={selection}
        local={local}
        serverAdmin={serverAdmin}
        canLink={canLink}
        canManageOrganization={canManage}
        blocked={blocked}
      />
      <div
        ref={page}
        tabIndex={-1}
        className="min-w-0 focus:outline-none [&_h1]:text-[1.45rem] sm:[&_h1]:text-[1.625rem] [&_h1]:leading-tight [&_h1]:font-semibold [&_h1]:tracking-tight [&_h1]:text-ink-primary"
      >
        {section()}
      </div>
      {leaveDialog}
    </main>
  );
}
