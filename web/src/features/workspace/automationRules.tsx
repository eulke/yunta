import { TonePill } from "../../components/ui";
import type {
  AutomationConditions,
  AutomationRule,
  AutomationSource,
  Channel,
  WorkspaceWorkflowEntry,
} from "../../protocol/generated";
import { FORM_FIELD_CLASS, FORM_HINT_CLASS, FORM_LABEL_CLASS } from "./workspaceForms";

export const AUTOMATION_SOURCES: readonly AutomationSource[] = ["slack", "github", "jira"];

export function isAutomationSource(value: string | undefined): value is AutomationSource {
  return value === "slack" || value === "github" || value === "jira";
}

export interface AutomationRuleDraft {
  id: string;
  source: AutomationSource;
  pattern: string;
  project: string;
  workflow: string;
  enabled: boolean;
  channelId: string;
  repository: string;
  issueKeyPrefix: string;
  siteId: string;
  labelsText: string;
  issueType: string;
}

export function createEmptyAutomationDraft(defaultProject = ""): AutomationRuleDraft {
  return {
    id: "",
    source: "github",
    pattern: "",
    project: defaultProject,
    workflow: "",
    enabled: true,
    channelId: "",
    repository: "",
    issueKeyPrefix: "",
    siteId: "",
    labelsText: "",
    issueType: "",
  };
}

export function toAutomationDraft(rule: AutomationRule): AutomationRuleDraft {
  const cond = rule.conditions;
  return {
    id: rule.id,
    source: isAutomationSource(rule.source) ? rule.source : "github",
    pattern: rule.pattern,
    project: rule.project,
    workflow: rule.workflow,
    enabled: rule.enabled ?? true,
    channelId: cond?.channel_id ?? "",
    repository: cond?.repository ?? "",
    issueKeyPrefix: cond?.issue_key_prefix ?? "",
    siteId: cond?.site_id ?? "",
    labelsText: (cond?.labels ?? []).join(", "),
    issueType: cond?.issue_type ?? "",
  };
}

export function parseDistinctLabels(raw: string): string[] {
  const seen = new Set<string>();
  const labels: string[] = [];
  for (const part of raw.split(",")) {
    const trimmed = part.trim();
    if (!trimmed) continue;
    const key = trimmed.toLowerCase();
    if (seen.has(key)) continue;
    seen.add(key);
    labels.push(trimmed);
  }
  return labels;
}

export function buildAutomationConditions(
  draft: AutomationRuleDraft,
): AutomationConditions | undefined {
  const cond: AutomationConditions = {};
  if (draft.source === "slack") {
    const channelId = draft.channelId.trim();
    if (channelId) cond.channel_id = channelId;
  } else if (draft.source === "github") {
    const repository = draft.repository.trim();
    const labels = parseDistinctLabels(draft.labelsText);
    const issueType = draft.issueType.trim();
    if (repository) cond.repository = repository;
    if (labels.length > 0) cond.labels = labels;
    if (issueType) cond.issue_type = issueType;
  } else if (draft.source === "jira") {
    const prefix = draft.issueKeyPrefix.trim();
    const siteId = draft.siteId.trim();
    const labels = parseDistinctLabels(draft.labelsText);
    const issueType = draft.issueType.trim();
    if (prefix) cond.issue_key_prefix = prefix;
    if (siteId) cond.site_id = siteId;
    if (labels.length > 0) cond.labels = labels;
    if (issueType) cond.issue_type = issueType;
  }
  return Object.keys(cond).length > 0 ? cond : undefined;
}

export function toAutomationRulePayload(draft: AutomationRuleDraft): AutomationRule {
  const conditions = buildAutomationConditions(draft);
  return {
    id: draft.id.trim(),
    source: draft.source,
    pattern: draft.pattern.trim(),
    project: draft.project,
    workflow: draft.workflow.trim(),
    enabled: draft.enabled,
    ...(conditions ? { conditions } : {}),
  };
}

/** Strips condition fields that are invalid for `nextSource` while keeping compatible fields. */
export function patchAutomationSource(nextSource: AutomationSource): Partial<AutomationRuleDraft> {
  if (nextSource === "slack") {
    return {
      source: nextSource,
      repository: "",
      issueKeyPrefix: "",
      siteId: "",
      labelsText: "",
      issueType: "",
    };
  }
  if (nextSource === "github") {
    return {
      source: nextSource,
      channelId: "",
      issueKeyPrefix: "",
      siteId: "",
    };
  }
  return {
    source: nextSource,
    channelId: "",
    repository: "",
  };
}

function isVacuousWildcard(pattern: string): boolean {
  return pattern.length > 0 && /^[*?\s]+$/.test(pattern);
}

function isValidRepositorySlug(repo: string): boolean {
  if (!repo || /\s/.test(repo)) return false;
  const parts = repo.split("/");
  return parts.length === 2 && Boolean(parts[0]) && Boolean(parts[1]);
}

function isValidIssueKeyPrefix(prefix: string): boolean {
  return prefix.length > 0 && prefix.length <= 32 && /^[A-Za-z0-9_-]+$/.test(prefix);
}

export function validateAutomationDraft(
  draft: AutomationRuleDraft,
  projects: readonly string[],
  channels: readonly Channel[],
): string | null {
  const id = draft.id.trim();
  const pattern = draft.pattern.trim();
  const workflow = draft.workflow.trim();

  if (!id || !/^[a-z0-9_-]{1,64}$/.test(id)) {
    return "Assign a lowercase slug ID (a-z, 0-9, -, _).";
  }
  if (!draft.project || !projects.includes(draft.project)) {
    return "Select a project registered in this workspace.";
  }
  if (!workflow) {
    return "Choose a workflow name.";
  }
  if (!pattern) {
    return "Provide a match pattern.";
  }

  const conditions = buildAutomationConditions(draft);
  if (isVacuousWildcard(pattern) && !conditions) {
    return "Wildcard-only patterns require at least one explicit source condition.";
  }
  if (draft.source === "slack" && conditions?.channel_id) {
    const bound = channels.some((ch) => ch.channel_id === conditions.channel_id);
    if (!bound) {
      return "Slack channel condition must reference a channel bound to this workspace.";
    }
  }
  if (draft.source === "github" && conditions?.repository) {
    if (!isValidRepositorySlug(conditions.repository)) {
      return "GitHub repository condition must use owner/repo format.";
    }
  }
  if (draft.source === "jira" && conditions?.issue_key_prefix) {
    if (!isValidIssueKeyPrefix(conditions.issue_key_prefix)) {
      return "Jira issue key prefix must use letters, digits, hyphens, or underscores.";
    }
  }
  return null;
}

/** Renders concise condition badges for a saved automation rule. */
export function AutomationConditionBadges({
  conditions,
}: {
  conditions: AutomationConditions | undefined;
}) {
  if (!conditions) return null;
  const items: Array<{ key: string; label: string }> = [];
  if (conditions.channel_id) {
    items.push({ key: "channel", label: `channel ${conditions.channel_id}` });
  }
  if (conditions.repository) {
    items.push({ key: "repo", label: `repo ${conditions.repository}` });
  }
  if (conditions.issue_key_prefix) {
    items.push({ key: "prefix", label: `key ${conditions.issue_key_prefix}` });
  }
  if (conditions.site_id) {
    items.push({ key: "site", label: `site ${conditions.site_id}` });
  }
  if (conditions.issue_type) {
    items.push({ key: "type", label: `type ${conditions.issue_type}` });
  }
  if (conditions.labels && conditions.labels.length > 0) {
    items.push({ key: "labels", label: `labels: ${conditions.labels.join(", ")}` });
  }
  if (items.length === 0) return null;
  return (
    <div className="flex flex-wrap items-center gap-1.5 pt-0.5">
      {items.map((item) => (
        <TonePill key={item.key} tone="neutral">
          <span className="font-mono">{item.label}</span>
        </TonePill>
      ))}
    </div>
  );
}

/** Shared form controls for an `AutomationRule` including source-scoped `.conditions`. */
export function AutomationRuleFields({
  draft,
  projects,
  channels,
  workflows,
  datalistId,
  disabled = false,
  onChange,
}: {
  draft: AutomationRuleDraft;
  projects: readonly string[];
  channels: readonly Channel[];
  workflows: readonly WorkspaceWorkflowEntry[];
  datalistId: string;
  disabled?: boolean;
  onChange: (patch: Partial<AutomationRuleDraft>) => void;
}) {
  const boundChannels = Array.from(
    new Set(channels.map((ch) => ch.channel_id).filter((chId) => chId.length > 0)),
  );
  const projectWorkflows = workflows.filter(
    (entry) => !draft.project || entry.project === draft.project,
  );
  const validationError =
    draft.id.trim() || draft.pattern.trim() || draft.workflow.trim()
      ? validateAutomationDraft(draft, projects, channels)
      : null;

  return (
    <>
      <label className={FORM_LABEL_CLASS}>
        <span>Automation ID</span>
        <input
          className={FORM_FIELD_CLASS}
          required
          disabled={disabled}
          maxLength={64}
          pattern="[a-z0-9_\-]+"
          placeholder="triage-bugs"
          value={draft.id}
          onChange={(e) => onChange({ id: e.target.value })}
        />
      </label>
      <label className={FORM_LABEL_CLASS}>
        <span>Source</span>
        <select
          className={FORM_FIELD_CLASS}
          required
          disabled={disabled}
          value={draft.source}
          onChange={(e) => {
            if (isAutomationSource(e.target.value)) {
              onChange(patchAutomationSource(e.target.value));
            }
          }}
        >
          {AUTOMATION_SOURCES.map((src) => (
            <option key={src} value={src}>
              {src}
            </option>
          ))}
        </select>
      </label>
      <label className={FORM_LABEL_CLASS}>
        <span>Pattern</span>
        <input
          className={FORM_FIELD_CLASS}
          required
          disabled={disabled}
          placeholder={draft.source === "slack" ? "checkout timeout" : "bug*"}
          value={draft.pattern}
          onChange={(e) => onChange({ pattern: e.target.value })}
        />
      </label>
      <label className={FORM_LABEL_CLASS}>
        <span>Project</span>
        <select
          className={FORM_FIELD_CLASS}
          required
          disabled={disabled}
          value={draft.project}
          onChange={(e) => onChange({ project: e.target.value })}
        >
          <option value="">Choose a project</option>
          {draft.project && !projects.includes(draft.project) ? (
            <option value={draft.project}>{draft.project} (removed)</option>
          ) : null}
          {projects.map((proj) => (
            <option key={proj} value={proj}>
              {proj}
            </option>
          ))}
        </select>
      </label>
      <label className={FORM_LABEL_CLASS}>
        <span>Workflow</span>
        <input
          className={FORM_FIELD_CLASS}
          required
          disabled={disabled}
          list={projectWorkflows.length > 0 ? datalistId : undefined}
          placeholder="triage"
          value={draft.workflow}
          onChange={(e) => onChange({ workflow: e.target.value })}
        />
        {projectWorkflows.length > 0 ? (
          <datalist id={datalistId}>
            {projectWorkflows.map((item) => (
              <option key={`${item.project}:${item.workflow}`} value={item.workflow} />
            ))}
          </datalist>
        ) : null}
      </label>
      <label className="flex items-center gap-2 pt-5 text-label text-ink-primary cursor-pointer">
        <input
          type="checkbox"
          disabled={disabled}
          checked={draft.enabled}
          onChange={(e) => onChange({ enabled: e.target.checked })}
        />
        <span>Enabled</span>
      </label>

      {draft.source === "slack" ? (
        <div className="space-y-1 sm:col-span-2">
          <label className={FORM_LABEL_CLASS}>
            <span>Slack channel condition (optional)</span>
            <select
              className={FORM_FIELD_CLASS}
              disabled={disabled}
              value={draft.channelId}
              onChange={(e) => onChange({ channelId: e.target.value })}
            >
              <option value="">Any bound workspace channel</option>
              {draft.channelId && !boundChannels.includes(draft.channelId) ? (
                <option value={draft.channelId}>{draft.channelId} (unbound)</option>
              ) : null}
              {boundChannels.map((chId) => (
                <option key={chId} value={chId}>
                  {chId}
                </option>
              ))}
            </select>
          </label>
          {boundChannels.length === 0 ? (
            <p className={FORM_HINT_CLASS}>
              Bind a Slack channel on this workspace to scope rules to a specific channel.
            </p>
          ) : null}
        </div>
      ) : null}

      {draft.source === "github" ? (
        <>
          <label className={FORM_LABEL_CLASS}>
            <span>GitHub repository (optional)</span>
            <input
              className={FORM_FIELD_CLASS}
              disabled={disabled}
              placeholder="owner/repo"
              value={draft.repository}
              onChange={(e) => onChange({ repository: e.target.value })}
            />
          </label>
          <label className={FORM_LABEL_CLASS}>
            <span>Issue type (optional)</span>
            <input
              className={FORM_FIELD_CLASS}
              disabled={disabled}
              placeholder="Bug or Issue"
              value={draft.issueType}
              onChange={(e) => onChange({ issueType: e.target.value })}
            />
          </label>
          <div className="space-y-1 sm:col-span-2">
            <label className={FORM_LABEL_CLASS}>
              <span>Required labels (optional)</span>
              <input
                className={FORM_FIELD_CLASS}
                disabled={disabled}
                placeholder="bug, checkout"
                value={draft.labelsText}
                onChange={(e) => onChange({ labelsText: e.target.value })}
              />
            </label>
            <p className={FORM_HINT_CLASS}>
              Comma-separated; every listed label must match case-insensitively.
            </p>
          </div>
        </>
      ) : null}

      {draft.source === "jira" ? (
        <>
          <label className={FORM_LABEL_CLASS}>
            <span>Jira issue key prefix (optional)</span>
            <input
              className={FORM_FIELD_CLASS}
              disabled={disabled}
              placeholder="PAY-"
              value={draft.issueKeyPrefix}
              onChange={(e) => onChange({ issueKeyPrefix: e.target.value })}
            />
          </label>
          <label className={FORM_LABEL_CLASS}>
            <span>Jira site ID (optional)</span>
            <input
              className={FORM_FIELD_CLASS}
              disabled={disabled}
              placeholder="acme-cloud"
              value={draft.siteId}
              onChange={(e) => onChange({ siteId: e.target.value })}
            />
          </label>
          <label className={FORM_LABEL_CLASS}>
            <span>Issue type (optional)</span>
            <input
              className={FORM_FIELD_CLASS}
              disabled={disabled}
              placeholder="Bug"
              value={draft.issueType}
              onChange={(e) => onChange({ issueType: e.target.value })}
            />
          </label>
          <label className={FORM_LABEL_CLASS}>
            <span>Required labels (optional)</span>
            <input
              className={FORM_FIELD_CLASS}
              disabled={disabled}
              placeholder="urgent, payments"
              value={draft.labelsText}
              onChange={(e) => onChange({ labelsText: e.target.value })}
            />
          </label>
        </>
      ) : null}

      {validationError ? (
        <p role="alert" className="sm:col-span-2 text-caption text-tone-danger-fg">
          {validationError}
        </p>
      ) : null}
    </>
  );
}
