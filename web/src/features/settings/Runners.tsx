import { ArrowDown, ArrowUp, ChevronDown, Plus, Trash2, X } from "lucide-react";
import {
  type KeyboardEvent,
  type ReactNode,
  useEffect,
  useId,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { Picker, PickerList } from "../../components/Picker";
import { Button } from "../../components/ui";
import { useNow } from "../../lib/useNow";
import { useProviders } from "../../protocol/queries";
import { LookForNew, ModelList } from "../models/ModelList";
import { CHOOSE_A_MODEL } from "../models/modelPicker";
import { ProviderMark } from "../models/ProviderMark";
import {
  ADD_RUNNER,
  FALLBACKS_IN_ORDER,
  type FallbackList,
  type FallbackRow,
  FROM_OTHER_LAYERS,
  IF_IT_CANNOT_RUN,
  type OpenView,
  RULE_TABS,
  type RulePicker,
  type RuleTab,
  type RunnerRow,
  type RunnersAction,
  SEARCH_OR_TYPE,
  sameRunner,
} from "../models/runnerSettings";
import type { RunnersOfLayer } from "./useRunnerSettings";
import "../models/runner-control.css";
import "./runners.css";

type Act = (action: RunnersAction) => void;

/** The runners of a layer, each with the model that plays it and what takes over from it. */
export function Runners({
  runners: { settings, act },
  search = "",
  canEdit,
  onAdd,
}: {
  runners: RunnersOfLayer;
  /** What the person looks for among the settings, in lowercase. */
  search?: string;
  canEdit: boolean;
  /** A runner is being added, which a search would leave out. */
  onAdd?: (() => void) | undefined;
}) {
  const now = useNow();
  const { data: providers } = useProviders(canEdit);
  const add = useRef<HTMLButtonElement>(null);
  const name = useRef<HTMLInputElement>(null);
  /** What takes the focus once the step is on screen. */
  const lands = useRef<"add" | "name" | null>(null);
  const [removing, setRemoving] = useState<RunnerRow | null>(null);
  useEffect(() => settings.ask((model) => model.shown()), [settings]);
  useEffect(() => {
    if (providers) settings.change((model) => model.providersRead(providers));
  }, [settings, providers]);
  useEffect(() => {
    if (lands.current) (lands.current === "add" ? add : name).current?.focus();
    lands.current = null;
  });

  const { model } = settings;
  const rows = model.runners();
  const found = search ? rows.filter(isFoundBy(search)) : rows;
  const open = model.openView(now);
  const remove = (row: RunnerRow) => {
    lands.current = "add";
    setRemoving(null);
    act({ kind: "remove_runner", runner: row.name });
  };
  return (
    <div className="runners">
      <div className="runners-head">
        <h3 tabIndex={-1} data-group-title="runners">
          Runners
        </h3>
        {canEdit ? (
          <Button
            ref={add}
            size="sm"
            onClick={() => {
              lands.current = "name";
              onAdd?.();
              act({ kind: "add_runner" });
            }}
          >
            <Plus className="size-3.5" />
            {ADD_RUNNER}
          </Button>
        ) : null}
      </div>
      <p className="runners-lead">{model.lead()}</p>
      {rows.length === 0 ? (
        <p className="runners-none">There is no runner yet.</p>
      ) : (
        <div className="runners-table">
          {/* Each control says it again, for who does not see the column it is in. */}
          <div className="runners-titles" aria-hidden>
            <span>Runner</span>
            <span>Model</span>
            <span>{IF_IT_CANNOT_RUN}</span>
          </div>
          <ul>
            {(found.length > 0 ? found : rows).map((row) => (
              <Runner
                key={row.runner.kind === "new" ? "" : row.name}
                row={row}
                open={open && isOf(open, row) ? open : null}
                canEdit={canEdit}
                nameField={name}
                act={act}
                onCancel={() => {
                  lands.current = "add";
                  act({ kind: "cancel_runner" });
                }}
                onRemove={() => (row.namedBy === null ? remove(row) : setRemoving(row))}
              />
            ))}
          </ul>
        </div>
      )}
      <ConfirmModal
        open={removing !== null}
        onOpenChange={() => setRemoving(null)}
        title={`Remove ${removing?.name}?`}
        confirmLabel="Remove"
        confirmTone="danger"
        onConfirm={() => removing && remove(removing)}
      >
        <p>{removing?.namedBy}</p>
      </ConfirmModal>
    </div>
  );
}

/** Whether a runner reads every word of `search`: `opus 5.6` is `Latest Opus` and, beside it, `5.6`. */
export function isFoundBy(search: string): (row: RunnerRow) => boolean {
  const words = search.split(/\s+/);
  return ({ name, model }) => {
    const reads = [name, model?.label, model?.provider, model?.state?.words].join(" ");
    return words.every((word) => reads.toLowerCase().includes(word));
  };
}

/** Whether `open` is the model or the fallbacks of the runner in `row`. */
function isOf(open: OpenView, { runner }: RunnerRow): boolean {
  return open.kind === "rule"
    ? sameRunner(open.runner, runner)
    : runner.kind === "named" && runner.name === open.runner;
}

function Runner({
  row: { runner, name, model, fallbacks, inherited, namedBy, problem },
  open,
  canEdit,
  nameField,
  act,
  onCancel,
  onRemove,
}: {
  row: RunnerRow;
  open: OpenView | null;
  canEdit: boolean;
  nameField: React.RefObject<HTMLInputElement | null>;
  act: Act;
  onCancel: () => void;
  onRemove: () => void;
}) {
  const id = useId();
  const isNew = runner.kind === "new";
  const said = model
    ? `${model.label}, ${model.provider}.${model.state ? ` ${model.state.words}` : ""}`
    : CHOOSE_A_MODEL;
  // What a picker closes is what it opened, whatever took its place since.
  const toggle = (kind: OpenView["kind"], step: RunnersAction) => (opens: boolean) => {
    if (opens) act(step);
    else if (open?.kind === kind) act({ kind: "close" });
  };
  return (
    <li>
      <div
        className="runner-name"
        data-setting-path={isNew ? JSON.stringify(["runners", ""]) : undefined}
      >
        {isNew ? (
          <input
            ref={nameField}
            aria-label="Runner name"
            placeholder="name"
            autoCapitalize="off"
            autoComplete="off"
            spellCheck={false}
            value={name}
            aria-invalid={problem !== null}
            aria-describedby={`${id}-problem`}
            onChange={(event) => act({ kind: "name_runner", name: event.target.value })}
            onKeyDown={(event) => {
              if (event.key !== "Enter" || event.nativeEvent.isComposing) return;
              event.preventDefault();
              act({ kind: "open_model", runner });
            }}
          />
        ) : (
          <b>{name}</b>
        )}
        {inherited ? <small>{FROM_OTHER_LAYERS}</small> : null}
      </div>
      <div
        className="runner-rule"
        data-setting-path={isNew ? undefined : JSON.stringify(["runners", name])}
      >
        <Picker
          label={open?.kind === "rule" ? open.title : name}
          sheetTitle={open?.kind === "rule" ? open.title : name}
          open={open?.kind === "rule"}
          onOpenChange={toggle("rule", { kind: "open_model", runner })}
          trigger={
            <button
              type="button"
              className="runner-control"
              disabled={!canEdit}
              aria-label={`Model for ${name || "the new runner"}: ${said}`}
            >
              {model ? <ProviderMark cli={model.cli} /> : null}
              <span>{model?.label ?? CHOOSE_A_MODEL}</span>
              {model?.state ? (
                <small data-state={model.state.kind}>{model.state.words}</small>
              ) : null}
              <ChevronDown aria-hidden />
            </button>
          }
        >
          {open?.kind === "rule" ? <Rule view={open} act={act} /> : null}
        </Picker>
      </div>
      {isNew ? (
        <Button size="sm" variant="ghost" className="runner-cancel" onClick={onCancel}>
          Cancel
        </Button>
      ) : (
        <div
          className="runner-fallbacks"
          data-setting-path={JSON.stringify(["runners", name, "fallback"])}
        >
          <Picker
            label={`If ${name} can't run`}
            sheetTitle={`If ${name} can't run`}
            open={open?.kind === "fallbacks"}
            onOpenChange={toggle("fallbacks", { kind: "open_fallbacks", runner: name })}
            trigger={
              <button
                type="button"
                className="runner-control"
                data-mild
                disabled={!canEdit}
                aria-label={`If ${name} can't run: ${fallbacks?.replaceAll(", ", ", then ")}`}
              >
                <i aria-hidden>{IF_IT_CANNOT_RUN}:</i>
                <span>{fallbacks}</span>
                <ChevronDown aria-hidden />
              </button>
            }
          >
            {open?.kind === "fallbacks" ? <Fallbacks view={open} act={act} /> : null}
          </Picker>
        </div>
      )}
      {isNew || inherited || !canEdit ? null : (
        <button
          type="button"
          className="runner-remove"
          aria-label={`Remove ${name}`}
          title={namedBy ?? undefined}
          onClick={onRemove}
        >
          <Trash2 aria-hidden />
        </button>
      )}
      <p id={`${id}-problem`} className="runner-problem" aria-live="polite">
        {problem}
      </p>
    </li>
  );
}

/** The rule of a runner: what it follows, or the version it stays on. */
function Rule({ view, act }: { view: RulePicker; act: Act }) {
  const id = useId();
  const { tab, search, sections, noMatch, dock, followLatest, yaml, checked, checking } = view;
  const tabs = Object.entries(RULE_TABS) as [RuleTab, string][];
  const step = (event: KeyboardEvent<HTMLDivElement>) => {
    if (event.key !== "ArrowRight" && event.key !== "ArrowLeft") return;
    event.preventDefault();
    const other = tabs.find(([each]) => each !== tab)?.[0];
    if (!other) return;
    act({ kind: "show_tab", tab: other });
    document.getElementById(`${id}-${other}`)?.focus();
  };
  return (
    <>
      <div role="tablist" aria-label="Version" className="rule-tabs" onKeyDown={step}>
        {tabs.map(([each, label]) => (
          <button
            type="button"
            role="tab"
            key={each}
            id={`${id}-${each}`}
            aria-selected={each === tab}
            aria-controls={`${id}-list`}
            tabIndex={each === tab ? 0 : -1}
            onClick={() => act({ kind: "show_tab", tab: each })}
          >
            {label}
          </button>
        ))}
      </div>
      <div role="tabpanel" id={`${id}-list`} aria-labelledby={`${id}-${tab}`} className="rule-list">
        <ModelList
          key={tab}
          view={{ search, sections, noMatch, dock }}
          searchLabel={SEARCH_OR_TYPE}
          aside={
            followLatest === null ? null : (
              <button
                type="button"
                className="picker-link"
                onClick={() => act({ kind: "follow_latest" })}
              >
                {followLatest}
              </button>
            )
          }
          onAct={(action) => act({ kind: "picker", action })}
          onDone={() => act({ kind: "close" })}
        />
      </div>
      <footer className="rule-yaml">
        <span role="status" className="sr-only">
          {checking ? checked : null}
        </span>
        <p>
          {yaml.length === 0
            ? checked
            : yaml.map(([key, value]) => (
                <code key={key}>
                  {key}: <b>{value}</b>{" "}
                </code>
              ))}
        </p>
        <LookForNew
          checking={checking}
          checked={checked}
          onLook={() => act({ kind: "picker", action: { kind: "look_for_new" } })}
        />
      </footer>
    </>
  );
}

/** What takes over from a runner, in order. */
function Fallbacks({ view, act }: { view: FallbackList; act: Act }) {
  const id = useId();
  const list = useRef<HTMLDivElement>(null);
  /** The controls one of which takes the focus once the step is on screen, best first. */
  const lands = useRef<string[]>([]);
  useLayoutEffect(() => {
    const controls = lands.current.flatMap(
      (which) =>
        list.current?.querySelector<HTMLElement>(`[data-control=${JSON.stringify(which)}]`) ?? [],
    );
    controls[0]?.focus();
    lands.current = [];
  });
  const { title, entries, moves, empty, add, others } = view;
  const last = entries.length - 1;
  const take = (action: RunnersAction, ...controls: (string | undefined)[]) => {
    lands.current = controls.filter((which) => which !== undefined);
    act(action);
  };
  const control = (
    { name }: FallbackRow,
    what: "up" | "down" | "remove",
    label: string,
    icon: ReactNode,
    // It keeps the focus while it can do nothing, so moving one to an end leaves the person on it.
    can: boolean,
    press: () => void,
  ) => (
    <button
      type="button"
      className="picker-icon"
      data-control={`${what} ${name}`}
      aria-label={label}
      aria-disabled={!can}
      onClick={() => can && press()}
    >
      {icon}
    </button>
  );
  return (
    <>
      <h3>{title}</h3>
      <PickerList>
        <div ref={list}>
          <ol className="fallbacks">
            {entries.map((entry, at) => (
              <li key={`${entry.name} ${countBefore(entries, at)}`}>
                <span aria-hidden>{at + 1}</span>
                <div>
                  {entry.kind === "runner" ? <b>{entry.name}</b> : null}
                  {entry.model ? (
                    <small className={entry.kind === "model" ? "fallback-model" : undefined}>
                      <ProviderMark cli={entry.model.cli} /> {entry.model.label}
                    </small>
                  ) : null}
                  {entry.problem ? <em>{entry.problem}</em> : null}
                </div>
                {moves ? (
                  <>
                    {control(
                      entry,
                      "up",
                      `Move ${entry.name} up`,
                      <ArrowUp aria-hidden />,
                      at > 0,
                      () => take({ kind: "move_fallback_up", at }, `up ${entry.name}`),
                    )}
                    {control(
                      entry,
                      "down",
                      `Move ${entry.name} down`,
                      <ArrowDown aria-hidden />,
                      at < last,
                      () => take({ kind: "move_fallback_down", at }, `down ${entry.name}`),
                    )}
                  </>
                ) : null}
                {control(entry, "remove", `Remove ${entry.name}`, <X aria-hidden />, true, () => {
                  const next = entries[at + 1] ?? entries[at - 1];
                  take(
                    { kind: "remove_fallback", at },
                    next && `remove ${next.name}`,
                    `add ${entry.name}`,
                    others[0] && `add ${others[0].name}`,
                  );
                })}
              </li>
            ))}
          </ol>
          {empty === null ? null : <p className="picker-heading">{empty}</p>}
          {others.length > 0 ? (
            <>
              <hr />
              {/* biome-ignore lint/a11y/useSemanticElements: a field set is for a form */}
              <div role="group" aria-labelledby={`${id}-add`}>
                <p className="picker-heading" id={`${id}-add`}>
                  {add}
                </p>
                {others.map((other, at) => {
                  const next = others[at + 1] ?? others[at - 1];
                  return (
                    <button
                      type="button"
                      className="fallback-add"
                      key={other.name}
                      data-control={`add ${other.name}`}
                      onClick={() =>
                        take(
                          { kind: "add_fallback", runner: other.name },
                          next && `add ${next.name}`,
                          `remove ${other.name}`,
                        )
                      }
                    >
                      <b>{other.name}</b>{" "}
                      <span>
                        {other.model ? (
                          <>
                            <ProviderMark cli={other.model.cli} /> {other.model.label}
                          </>
                        ) : null}
                      </span>
                      <Plus aria-hidden />
                    </button>
                  );
                })}
              </div>
            </>
          ) : null}
        </div>
      </PickerList>
      <p className="picker-foot">{FALLBACKS_IN_ORDER}</p>
    </>
  );
}

/** How many entries before `at` have its name, which a list can hold twice. */
function countBefore(entries: ReadonlyArray<FallbackRow>, at: number): number {
  return entries.slice(0, at).filter(({ name }) => name === entries[at]?.name).length;
}
