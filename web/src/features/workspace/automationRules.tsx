import { ArrowRight, Plus, X } from "lucide-react";
import { type ReactNode, useId } from "react";
import { Button, TonePill } from "../../components/ui";
import { Words } from "../../components/Words";
import {
  bridgeChoice,
  isBridgeName,
  NAMED_BY_HAND,
  sourceTitle,
  WRITTEN_IN_YUNTA,
} from "../../lib/bridges";
import { byteLength, isKebabId, isOneLine, isSlug } from "../../lib/names";
import type {
  AutomationRule,
  BridgeField,
  KnownBridge,
  WorkspaceWorkflowEntry,
} from "../../protocol/generated";
import { RuleFactInput } from "./RuleFactInput";
import { type FactChoice, useRuleSources } from "./ruleSources";
import { FORM_FIELD_CLASS, FORM_HINT_CLASS, FORM_LABEL_CLASS } from "./workspaceForms";

/** The longest text a rule can look for, in a request or in a fact, as the daemon limits it. */
const MAX_TEXT_BYTES = 256;

/** The longest name of a workflow in a rule, as the daemon limits it. */
const MAX_WORKFLOW_BYTES = 128;

interface LabelRow {
  readonly key: number;
  readonly label: string;
}

interface FactRow {
  readonly key: number;
  readonly name: string;
  readonly value: string;
  /** Whether the person writes the name too, because no bridge describes the fact. */
  readonly named: boolean;
}

/** A rule while somebody edits it. An empty text is a part the rule leaves out. */
export interface AutomationRuleDraft {
  id: string;
  source: string;
  /** Whether the person writes the name of the source, instead of picking one the server knows. */
  sourceNamed: boolean;
  pattern: string;
  labels: LabelRow[];
  facts: FactRow[];
  project: string;
  workflow: string;
  enabled: boolean;
}

export function createEmptyAutomationDraft(defaultProject = ""): AutomationRuleDraft {
  return {
    id: "",
    source: "",
    sourceNamed: false,
    pattern: "",
    labels: [],
    facts: [],
    project: defaultProject,
    workflow: "",
    enabled: true,
  };
}

export function toAutomationDraft(rule: AutomationRule): AutomationRuleDraft {
  const { labels = [], facts = {} } = rule.conditions ?? {};
  return {
    id: rule.id,
    source: rule.source ?? "",
    sourceNamed: false,
    pattern: rule.pattern,
    labels: labels.map((label, key) => ({ key, label })),
    facts: Object.entries(facts).map(([name, value], key) => ({ key, name, value, named: false })),
    project: rule.project ?? "",
    workflow: rule.workflow ?? "",
    enabled: rule.enabled ?? true,
  };
}

export function toAutomationRulePayload(draft: AutomationRuleDraft): AutomationRule {
  const source = draft.source.trim();
  const project = draft.project.trim();
  const workflow = draft.workflow.trim();
  const labels = draft.labels.map(({ label }) => label.trim());
  const facts = Object.fromEntries(
    draft.facts.map(({ name, value }) => [name.trim(), value.trim()]),
  );
  const conditions = {
    ...(labels.length > 0 ? { labels } : {}),
    ...(draft.facts.length > 0 ? { facts } : {}),
  };
  return {
    id: draft.id.trim(),
    ...(source ? { source } : {}),
    pattern: draft.pattern.trim(),
    ...(project ? { project } : {}),
    ...(workflow ? { workflow } : {}),
    enabled: draft.enabled,
    ...(Object.keys(conditions).length > 0 ? { conditions } : {}),
  };
}

/** Whether `rule` starts nothing by itself. It says where a request goes that no other rule takes. */
export function isDefaultRule(rule: AutomationRule): boolean {
  return !rule.workflow;
}

/**
 * Why the daemon would not save this rule in a workspace of `projects`, or `null`. It refuses what
 * `validate_automations` in `crates/domain/src/routing.rs` does and nothing else. Whether another
 * rule has the same ID is for the workspace to say.
 */
export function validateAutomationDraft(
  draft: AutomationRuleDraft,
  projects: readonly string[],
): string | null {
  const { id, source, pattern, project, workflow, conditions } = toAutomationRulePayload(draft);
  if (!isSlug(id)) {
    return "Give the rule an ID of lowercase letters, digits, `-` or `_`.";
  }
  if (source ? source !== WRITTEN_IN_YUNTA && !isBridgeName(source) : draft.sourceNamed) {
    return "Name the source with lowercase letters, digits or `-`, starting with a letter.";
  }
  if (!isShortText(pattern)) {
    return "Write the text to look for. `*` alone holds for any.";
  }
  if (project && !projects.includes(project)) {
    return "Choose a project of this workspace.";
  }
  if (workflow) {
    if (!isOneLine(workflow) || byteLength(workflow) > MAX_WORKFLOW_BYTES) {
      return "Choose a workflow by its name.";
    }
    if (!project) {
      return "A rule that starts work needs the project it starts in.";
    }
    if (/^[*?\s]+$/.test(pattern) && !conditions) {
      return "A rule that starts work asks for a word, a label or a fact.";
    }
  }
  const labels = conditions?.labels ?? [];
  if (!labels.every(isOneLine)) {
    return "Write each label, or remove it.";
  }
  if (new Set(labels.map(inLowercase)).size < labels.length) {
    return "Ask for each label once.";
  }
  const facts = draft.facts.map(({ name, value }) => ({ name: name.trim(), value: value.trim() }));
  for (const { name, value } of facts) {
    if (!isKebabId(name)) {
      return "Name each fact with lowercase letters, digits or `-`, starting with a letter.";
    }
    if (!isShortText(value)) {
      return `Enter a value for \`${name}\` or remove the filter.`;
    }
  }
  if (new Set(facts.map(({ name }) => name)).size < facts.length) {
    return "Ask for each fact once.";
  }
  return null;
}

function isShortText(text: string): boolean {
  return isOneLine(text) && byteLength(text) <= MAX_TEXT_BYTES;
}

/** Labels are the same in any case of the letters of ASCII, and only of those. */
function inLowercase(label: string): string {
  return label.replace(/[A-Z]/g, (letter) => letter.toLowerCase());
}

/** What a rule does that leaves out where the work starts, or `null` when it leaves out nothing. */
function whatIsLeftOut({ project, workflow }: AutomationRuleDraft): string | null {
  if (workflow.trim()) return null;
  return project
    ? `Matching requests go to ${project}. Choose a workflow to start runs automatically.`
    : "The requester chooses the project. Runs start only on request.";
}

/** What a saved rule asks for and where it leads, in one line. */
export function AutomationRuleLine({
  rule,
  bridges,
}: {
  rule: AutomationRule;
  bridges: readonly KnownBridge[];
}) {
  const { labels = [], facts = {} } = rule.conditions ?? {};
  const described = bridges.find(({ name }) => name === rule.source)?.facts ?? {};
  return (
    <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 text-caption text-ink-muted">
      <span className="font-mono text-label font-medium text-ink-primary break-all">{rule.id}</span>
      {(rule.enabled ?? true) ? null : <TonePill tone="neutral">Disabled</TonePill>}
      <TonePill tone="info">
        {rule.source ? sourceTitle(rule.source, bridges) : "Anywhere"}
      </TonePill>
      <span className="font-mono text-ink-body break-all">{rule.pattern}</span>
      {labels.map((label) => (
        <Asked key={`label ${label}`} name="label" value={label} />
      ))}
      {Object.entries(facts).map(([name, value]) => (
        <Asked key={name} name={name} value={value} title={described[name]?.title} />
      ))}
      <ArrowRight className="h-3 w-3 shrink-0" aria-hidden="true" />
      <span className="sr-only">goes to</span>
      <span className="font-mono text-ink-primary break-all">
        {[rule.project, rule.workflow].filter(Boolean).join(" / ") || "this workspace"}
      </span>
      {isDefaultRule(rule) ? (
        <TonePill tone="neutral">
          <span title="Starts nothing by itself. It takes requests that no other rule does.">
            Default
          </span>
        </TonePill>
      ) : null}
    </div>
  );
}

function Asked({
  name,
  value,
  title,
}: {
  name: string;
  value: string;
  title?: string | undefined;
}) {
  return (
    <TonePill tone="neutral">
      <span className="font-mono whitespace-normal break-all" title={title}>
        {name}: {value}
      </span>
    </TonePill>
  );
}

/** The fields of a rule. The form around them says when two rules have the same ID. */
export function AutomationRuleFields({
  draft,
  workspace,
  organization,
  projects,
  workflows,
  datalistId,
  defaultsOnly = false,
  disabled = false,
  onChange,
}: {
  draft: AutomationRuleDraft;
  workspace?: string | undefined;
  organization?: string | null | undefined;
  projects: readonly string[];
  workflows: readonly WorkspaceWorkflowEntry[];
  datalistId: string;
  /** Whether the person may only say where requests go, and not what starts by itself. */
  defaultsOnly?: boolean;
  disabled?: boolean;
  onChange: (patch: Partial<AutomationRuleDraft>) => void;
}) {
  const { bridges, choices } = useRuleSources(
    workspace,
    organization ?? null,
    draft.source,
    draft.project,
  );
  const sourceKnown =
    !draft.source ||
    draft.source === WRITTEN_IN_YUNTA ||
    bridges.some(({ name }) => name === draft.source);
  const sourceNamed = draft.sourceNamed || !sourceKnown;
  const projectWorkflows = workflows.filter(
    (entry) => !draft.project || entry.project === draft.project,
  );
  const leftOut = whatIsLeftOut(draft);
  const validationError =
    draft.id.trim() || draft.pattern.trim() || draft.workflow.trim()
      ? validateAutomationDraft(
          {
            ...draft,
            facts: draft.facts.filter(({ name, value }) => value || !choices.has(name)),
          },
          projects,
        )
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
        <span>Where it comes from</span>
        <select
          className={FORM_FIELD_CLASS}
          disabled={disabled}
          value={sourceNamed ? NAMED_BY_HAND : draft.source}
          onChange={(e) =>
            onChange(
              e.target.value === NAMED_BY_HAND
                ? { source: "", sourceNamed: true }
                : { source: e.target.value, sourceNamed: false },
            )
          }
        >
          <option value="">Anywhere</option>
          <option value={WRITTEN_IN_YUNTA}>Yunta (somebody writes it here)</option>
          {bridges.map((bridge) => (
            <option key={bridge.name} value={bridge.name}>
              {bridgeChoice(bridge, bridges)}
            </option>
          ))}
          <option value={NAMED_BY_HAND}>Another name…</option>
        </select>
      </label>
      {sourceNamed ? (
        <label className={`${FORM_LABEL_CLASS} sm:col-start-2`}>
          <span>Name of the source</span>
          <input
            className={FORM_FIELD_CLASS}
            required
            disabled={disabled}
            maxLength={48}
            placeholder="tracker"
            value={draft.source}
            onChange={(e) => onChange({ source: e.target.value, sourceNamed: true })}
          />
        </label>
      ) : null}
      <div className="space-y-1 sm:col-span-2">
        <label className={FORM_LABEL_CLASS}>
          <span>Text</span>
          <input
            className={FORM_FIELD_CLASS}
            required
            disabled={disabled}
            placeholder="checkout timeout"
            value={draft.pattern}
            onChange={(e) => onChange({ pattern: e.target.value })}
          />
        </label>
        <p className={FORM_HINT_CLASS}>
          Match the request text or its labels. Use <code>*</code> for any text.
        </p>
      </div>
      <Marks
        draft={draft}
        choices={choices}
        offered={bridges.find(({ name }) => name === draft.source)?.facts ?? {}}
        takesFacts={sourceNamed || bridges.length > 0}
        disabled={disabled}
        onChange={onChange}
      />
      <label className={FORM_LABEL_CLASS}>
        <span>Project (optional)</span>
        <select
          className={FORM_FIELD_CLASS}
          disabled={disabled}
          value={draft.project}
          onChange={(e) => onChange({ project: e.target.value })}
        >
          <option value="">Requester chooses</option>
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
      {defaultsOnly ? null : (
        <label className={FORM_LABEL_CLASS}>
          <span>Workflow (optional)</span>
          <input
            className={FORM_FIELD_CLASS}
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
      )}
      {leftOut ? <p className={`${FORM_HINT_CLASS} sm:col-span-2`}>{leftOut}</p> : null}
      <label className="flex items-center gap-2 text-label text-ink-primary cursor-pointer sm:col-span-2">
        <input
          type="checkbox"
          disabled={disabled}
          checked={draft.enabled}
          onChange={(e) => onChange({ enabled: e.target.checked })}
        />
        <span>Enabled</span>
      </label>

      {validationError ? (
        <p role="alert" className="sm:col-span-2 text-caption text-tone-danger-fg">
          <Words of={validationError} />
        </p>
      ) : null}
    </>
  );
}

/** The labels and the facts a request has to have, one row for each. */
function Marks({
  draft: { labels, facts },
  offered,
  choices,
  takesFacts,
  disabled,
  onChange,
}: {
  draft: AutomationRuleDraft;
  /** The facts the bridge of the rule describes. */
  offered: Record<string, BridgeField>;
  choices: Map<string, Map<string, FactChoice>>;
  /** Whether a request can have facts: only a bridge says any. */
  takesFacts: boolean;
  disabled: boolean;
  onChange: (patch: Partial<AutomationRuleDraft>) => void;
}) {
  const hasFacts = takesFacts || facts.length > 0;
  const updateFact = (key: number, patch: Partial<FactRow>) =>
    onChange({ facts: facts.map((row) => (row.key === key ? { ...row, ...patch } : row)) });
  const addFact = (name: string, named: boolean) =>
    onChange({ facts: [...facts, { key: nextKey(facts), name, value: "", named }] });
  return (
    <fieldset disabled={disabled} className="min-w-0 space-y-2 sm:col-span-2">
      <legend className="text-label text-ink-primary">
        {hasFacts ? "Labels and facts (optional)" : "Labels (optional)"}
      </legend>
      {labels.map(({ key, label }) => (
        <MarkRow
          key={`label ${key}`}
          name="Label"
          value={label}
          onValue={(next) =>
            onChange({
              labels: labels.map((row) => (row.key === key ? { ...row, label: next } : row)),
            })
          }
          onRemove={() => onChange({ labels: labels.filter((row) => row.key !== key) })}
        />
      ))}
      {facts.map(({ key, name, value, named }) => (
        <MarkRow
          key={`fact ${key}`}
          name={offered[name]?.title ?? name}
          field={offered[name]}
          choices={choices.get(name)}
          nameField={
            named ? (
              <input
                aria-label="Name of the fact"
                className={FORM_FIELD_CLASS}
                required
                maxLength={48}
                placeholder="repository"
                value={name}
                onChange={(e) => updateFact(key, { name: e.target.value })}
              />
            ) : null
          }
          value={value}
          onValue={(next) => updateFact(key, { value: next })}
          onRemove={() => onChange({ facts: facts.filter((row) => row.key !== key) })}
        />
      ))}
      <div className="flex flex-wrap gap-1.5">
        <AddMark
          what="label"
          onAdd={() => onChange({ labels: [...labels, { key: nextKey(labels), label: "" }] })}
        />
        {Object.entries(offered)
          .filter(([name]) => !facts.some((row) => row.name === name))
          .map(([name, { title }]) => (
            <AddMark key={name} what={title} onAdd={() => addFact(name, false)} />
          ))}
        {hasFacts ? <AddMark what="another fact" onAdd={() => addFact("", true)} /> : null}
      </div>
      {labels.length + facts.length > 0 ? (
        <p className={FORM_HINT_CLASS}>
          Every filter must match. Matching ignores case.
          {facts.length > 0 ? (
            <>
              {" "}
              Use <code>*</code> in a fact to match any text.
            </>
          ) : null}
        </p>
      ) : null}
    </fieldset>
  );
}

function nextKey(rows: readonly { readonly key: number }[]): number {
  return Math.max(-1, ...rows.map(({ key }) => key)) + 1;
}

function AddMark({ what, onAdd }: { what: string; onAdd: () => void }) {
  return (
    <Button size="sm" onClick={onAdd}>
      <Plus className="h-3.5 w-3.5" /> Add {what}
    </Button>
  );
}

function MarkRow({
  name,
  nameField = null,
  field,
  choices,
  value,
  onValue,
  onRemove,
}: {
  name: string;
  /** What a person writes the name in, when nothing says it. */
  nameField?: ReactNode;
  /** What the bridge says of this fact. */
  field?: BridgeField | undefined;
  choices?: Map<string, FactChoice> | undefined;
  value: string;
  onValue: (value: string) => void;
  onRemove: () => void;
}) {
  const hintId = useId();
  return (
    <div className="space-y-1">
      <div className="flex items-center gap-2">
        <div className="w-1/3 shrink-0 text-label text-ink-body break-words">
          {nameField ?? name}
        </div>
        <RuleFactInput
          name={nameField ? "Value of the fact" : name}
          hintId={field?.hint ? hintId : undefined}
          choices={choices}
          example={field?.example}
          value={value}
          onValue={onValue}
        />
        <Button
          size="sm"
          variant="ghost"
          aria-label={`Remove ${name || "fact"}`}
          onClick={onRemove}
        >
          <X className="h-4 w-4" />
        </Button>
      </div>
      {field?.hint ? (
        <p id={hintId} className={FORM_HINT_CLASS}>
          {field.hint}
        </p>
      ) : null}
    </div>
  );
}
