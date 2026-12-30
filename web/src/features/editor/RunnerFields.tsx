import { Link } from "@tanstack/react-router";
import { Check, ChevronDown, Plus, X } from "lucide-react";
import { type ReactNode, useEffect, useLayoutEffect, useState, useSyncExternalStore } from "react";
import { Picker, PickerList, RadioRows } from "../../components/Picker";
import { Button } from "../../components/ui";
import type { WasmGraphNode } from "../../lib/domainWasm";
import type { Config } from "../../protocol/generated";
import { Connected } from "../models/connected";
import { ProviderMark } from "../models/ProviderMark";
import { ProjectRunners } from "../models/projectRunners";
import { RunnerName } from "../models/RunnerName";
import type { ApplyEdit } from "./StudioProperties";
import "../models/runner-control.css";
import "./runner-fields.css";

export type RunnersHere = Connected<ProjectRunners>;

/** The runners of the project a workflow is written in. `config` is `null` until it is read. */
export function useProjectRunners(project: string | null, config: Config | null): RunnersHere {
  const [runners] = useState(() => new Connected(new ProjectRunners(project, config)));
  useLayoutEffect(
    () => runners.change((model) => model.configRead(project, config)),
    [runners, project, config],
  );
  return runners;
}

/** Asks for the lists the runners are read by, and paints when they change. */
function useListsOf(runners: RunnersHere): void {
  useSyncExternalStore(runners.subscribe, runners.version);
  useEffect(() => runners.ask((model) => model.shown()), [runners]);
}

/** The runner of every step that names none. `null` when the workflow does not say one. */
function defaultRunner(properties: [string, string | null][]): string | null {
  const defaults = heldIn(properties, "defaults");
  const runner =
    typeof defaults === "object" && defaults !== null && "runner" in defaults && defaults.runner;
  return typeof runner === "string" ? runner : null;
}

/** What `key` holds. The inspector gets a list or a map as JSON. */
function heldIn(properties: [string, string | null][], key: string): unknown {
  const text = properties.find(([name]) => name === key)?.[1] ?? null;
  try {
    return text === null ? null : JSON.parse(text);
  } catch {
    return null;
  }
}

/** Whether the inspector chooses the runner of `node` here, and not in a field of text. */
export function hasRunner(node: WasmGraphNode): boolean {
  return node.kind === "agent" || node.kind === "tasks";
}

/** Who runs a step: one runner, or the ones that each review the same thing. */
export function StepRunners({
  node,
  workflow,
  runners,
  disabled,
  apply,
}: {
  node: WasmGraphNode;
  /** The properties of the workflow, which can say the runner of a step that names none. */
  workflow: [string, string | null][];
  runners: RunnersHere;
  disabled: boolean;
  apply: ApplyEdit;
}) {
  useListsOf(runners);
  const { properties = [] } = node;
  const runner = properties.find(([key]) => key === "runner")?.[1] ?? null;
  const reviewers = heldIn(properties, "runners");
  const names = Array.isArray(reviewers) ? reviewers.map(String) : [];
  const byDefault = defaultRunner(workflow);
  const used = runner ?? byDefault;
  const edits = properties.find(([key]) => key === "permissions")?.[1] === "edit";
  const review = (next: string[]) => {
    const remove = (key: string) => ({ op: "remove_key", node: node.id, key }) as const;
    if (next.length === 0) return apply(remove("runners"));
    return apply(
      { op: "set_key", node: node.id, key: "runners", value: `[${next.join(", ")}]` },
      runner === null ? undefined : remove("runner"),
    );
  };
  const add =
    disabled || node.kind !== "agent" || edits ? null : (
      <Choose
        label="Add reviewer"
        picked={null}
        runners={runners}
        onPick={(name) => review([...(names.length > 0 ? names : used ? [used] : []), name])}
        trigger={
          <Button size="sm" variant="ghost" className="step-runner-add">
            <Plus aria-hidden /> Add reviewer
          </Button>
        }
      />
    );
  if (names.length > 0) {
    return (
      <Field title="Reviewers" named={names} runners={runners}>
        {names.map((name, at) => (
          // biome-ignore lint/suspicious/noArrayIndexKey: a list can name one runner twice
          <div key={`${at} ${name}`} className="step-reviewer">
            <Control
              label={`Reviewer ${at + 1}`}
              name={name}
              runners={runners}
              disabled={disabled}
              onPick={(next) => review(names.map((each, i) => (i === at ? next : each)))}
            />
            {disabled ? null : (
              <button
                type="button"
                className="step-runner-remove"
                aria-label={`Remove reviewer ${name}`}
                onClick={() => review(names.filter((_, i) => i !== at))}
              >
                <X aria-hidden />
              </button>
            )}
          </div>
        ))}
        {add}
      </Field>
    );
  }
  return (
    <Field title="Runner" named={used === null ? [] : [used]} runners={runners}>
      <Control
        label="Runner"
        name={used}
        isDefault={runner === null}
        empty="Choose a runner"
        runners={runners}
        disabled={disabled}
        none={
          runner === null || byDefault === null
            ? null
            : {
                label: "Workflow default",
                detail: <RunnerName name={byDefault} icon={runners.model.find(byDefault)?.icon} />,
              }
        }
        onNone={() => apply({ op: "remove_key", node: node.id, key: "runner" })}
        onPick={(value) => apply({ op: "set_key", node: node.id, key: "runner", value })}
      />
      {add}
    </Field>
  );
}

/** The runner of every step that names none. */
export function DefaultRunner({
  workflow,
  runners,
  disabled,
  apply,
}: {
  workflow: [string, string | null][];
  runners: RunnersHere;
  disabled: boolean;
  apply: ApplyEdit;
}) {
  useListsOf(runners);
  const name = defaultRunner(workflow);
  const set = (runner: string | null) => apply({ op: "set_default_runner", runner });
  return (
    <Field title="Default runner" named={name === null ? [] : [name]} runners={runners}>
      <Control
        label="Default runner"
        name={name}
        empty="None"
        runners={runners}
        disabled={disabled}
        none={name === null ? null : { label: "None", detail: "each step names its own" }}
        onNone={() => set(null)}
        onPick={set}
      />
    </Field>
  );
}

function Field({
  title,
  named,
  runners,
  children,
}: {
  title: string;
  named: ReadonlyArray<string>;
  runners: RunnersHere;
  children: ReactNode;
}) {
  const hint = runners.model.hint(named);
  return (
    <div className="step-runners">
      <h3>{title}</h3>
      {children}
      {hint === null ? null : <p>{hint}</p>}
    </div>
  );
}

interface NoRunner {
  readonly label: string;
  readonly detail: ReactNode;
}

function Control({
  label,
  name,
  isDefault = false,
  empty = "",
  runners,
  disabled,
  none = null,
  onNone,
  onPick,
}: {
  label: string;
  name: string | null;
  /** The step does not name it: it is the one of the workflow. */
  isDefault?: boolean;
  /** What it says while there is none. */
  empty?: string;
  runners: RunnersHere;
  disabled: boolean;
  none?: NoRunner | null;
  onNone?: () => void;
  onPick: (name: string) => void;
}) {
  const { model } = runners;
  const here = name === null ? null : model.find(name);
  const missing = name !== null && model.lacks(name) ? `not in ${model.place()}` : null;
  const said = [
    name ?? empty,
    name !== null && isDefault ? "the workflow's default" : null,
    missing,
    here?.runs,
    here?.provider,
  ].filter((part) => part != null);
  return (
    <Choose
      label={label}
      picked={isDefault ? null : name}
      runners={runners}
      none={none}
      onNone={onNone}
      onPick={(next) => (next === name && !isDefault ? undefined : onPick(next))}
      trigger={
        <button
          type="button"
          className="runner-control"
          disabled={disabled}
          aria-label={`${label}: ${said.join(", ")}`}
        >
          <span data-empty={name === null} title={name ?? undefined}>
            {here ? <RunnerName name={here.name} icon={here.icon} /> : (name ?? empty)}
          </span>
          {missing === null ? null : <small data-state="missing">{missing}</small>}
          {here ? (
            <small>
              <ProviderMark cli={here.cli} size={14} />{" "}
              <span className="truncate">{here.runs}</span>
            </small>
          ) : null}
          <ChevronDown aria-hidden />
        </button>
      }
    />
  );
}

/** The runners of the project, of which one is picked. */
function Choose({
  label,
  picked,
  runners: { model },
  trigger,
  none = null,
  onNone,
  onPick,
}: {
  label: string;
  picked: string | null;
  runners: RunnersHere;
  trigger: ReactNode;
  /** What stands for no runner, when there is one to go back from. */
  none?: NoRunner | null;
  onNone?: (() => void) | undefined;
  onPick: (name: string) => void;
}) {
  const [open, setOpen] = useState(false);
  const all = model.all();
  const missing = picked !== null && model.lacks(picked) ? picked : null;
  const pick = (take: () => void) => () => {
    setOpen(false);
    take();
  };
  return (
    <Picker label={label} sheetTitle={label} open={open} onOpenChange={setOpen} trigger={trigger}>
      <PickerList>
        <RadioRows label={label}>
          {none === null ? null : (
            <Row name={none.label} detail={none.detail} onPick={pick(() => onNone?.())} />
          )}
          {missing === null ? null : (
            <Row
              name={missing}
              detail={`not in ${model.place()}`}
              warns
              picked
              onPick={pick(() => onPick(missing))}
            />
          )}
          {all.map(({ name, icon, cli, rule }) => (
            <Row
              key={name}
              name={<RunnerName name={name} icon={icon} />}
              detail={
                <>
                  <ProviderMark cli={cli} size={14} /> {rule}
                </>
              }
              picked={name === picked}
              onPick={pick(() => onPick(name))}
            />
          ))}
        </RadioRows>
        {all.length > 0 ? null : (
          <p className="picker-empty">{`There is no runner in ${model.place()}.`}</p>
        )}
      </PickerList>
      <footer className="picker-foot">
        <span>Each project sets its models.</span>
        <Link
          to="/settings/$scope"
          params={{ scope: "project" }}
          hash="runners"
          className="picker-link"
        >
          Open Settings
        </Link>
      </footer>
    </Picker>
  );
}

function Row({
  name,
  detail,
  warns = false,
  picked = false,
  onPick,
}: {
  name: ReactNode;
  detail: ReactNode;
  warns?: boolean;
  picked?: boolean;
  onPick: () => void;
}) {
  return (
    // biome-ignore lint/a11y/useSemanticElements: a native radio picks as the arrows walk
    <button
      type="button"
      role="radio"
      aria-checked={picked}
      className="picker-row runner-choice"
      data-warns={warns}
      onClick={onPick}
    >
      <b>{name}</b> <small>{detail}</small> {picked ? <Check aria-hidden /> : null}
    </button>
  );
}
