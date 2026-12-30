import {
  ArrowDown,
  ArrowUp,
  ChevronDown,
  ChevronRight,
  Plus,
  Search,
  Trash2,
  X,
} from "lucide-react";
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
import { AgentName } from "../models/AgentName";
import {
  ADD_PROFILE,
  type AgentProfileRow,
  type AgentProfilesAction,
  ANOTHER_MODEL,
  FALLBACKS_IN_ORDER,
  type FallbackList,
  type FallbackModels,
  type FallbackRow,
  IF_IT_CANNOT_RUN,
  type OpenView,
  RULE_TABS,
  type RulePicker,
  type RuleTab,
  SEARCH_OR_TYPE,
  sameAgentProfile,
} from "../models/agentProfileSettings";
import { LookForNew, ModelList, ModelSection } from "../models/ModelList";
import { CHOOSE_A_MODEL, type PickerAction, SEARCH_MODELS, shownRows } from "../models/modelPicker";
import { ProviderMark } from "../models/ProviderMark";
import { AgentProfileIdentity } from "./AgentProfileIdentity";
import { SettingsGroupHeading } from "./SettingsGroupHeading";
import type { AgentProfilesOfLayer } from "./useAgentProfileSettings";
import "../models/profile-control.css";
import "./profiles.css";

type Act = (action: AgentProfilesAction) => void;

/** The profiles of a layer, each with the model that plays it and what takes over from it. */
export function AgentProfiles({
  profiles: { settings, act },
  search = "",
  canEdit,
  onAdd,
}: {
  profiles: AgentProfilesOfLayer;
  /** What the person looks for among the settings, in lowercase. */
  search?: string;
  canEdit: boolean;
  /** An agent profile is being added, which a search would leave out. */
  onAdd?: (() => void) | undefined;
}) {
  const now = useNow();
  const { data: providers } = useProviders(canEdit);
  const add = useRef<HTMLButtonElement>(null);
  const name = useRef<HTMLInputElement>(null);
  /** What takes the focus once the step is on screen. */
  const lands = useRef<"add" | "name" | null>(null);
  const [removing, setRemoving] = useState<AgentProfileRow | null>(null);
  useEffect(() => settings.ask((model) => model.shown()), [settings]);
  useEffect(() => {
    if (providers) settings.change((model) => model.providersRead(providers));
  }, [settings, providers]);
  useEffect(() => {
    if (lands.current) (lands.current === "add" ? add : name).current?.focus();
    lands.current = null;
  });

  const { model } = settings;
  const rows = model.profiles();
  const found = search ? rows.filter(isFoundBy(search)) : rows;
  const open = model.openView(now);
  const remove = (row: AgentProfileRow) => {
    lands.current = "add";
    setRemoving(null);
    act({ kind: "remove_agent_profile", profile: row.name });
  };
  return (
    <div className="profiles">
      <SettingsGroupHeading
        id="profiles"
        title="Agent profiles"
        intro={<span className="profiles-lead">{model.lead()}</span>}
      >
        {canEdit ? (
          <Button
            ref={add}
            size="sm"
            onClick={() => {
              lands.current = "name";
              onAdd?.();
              act({ kind: "add_agent_profile" });
            }}
          >
            <Plus className="size-3.5" />
            {ADD_PROFILE}
          </Button>
        ) : null}
      </SettingsGroupHeading>
      {rows.length === 0 ? (
        <p className="profiles-none">No agent profiles yet.</p>
      ) : (
        <div className="profiles-table">
          {/* Each control says it again, for who does not see the column it is in. */}
          <div className="profiles-titles" aria-hidden>
            <span>Agent profile</span>
            <span>Model</span>
            <span>{IF_IT_CANNOT_RUN}</span>
          </div>
          <ul>
            {(found.length > 0 ? found : rows).map((row) => (
              <Profile
                key={row.profile.kind === "new" ? "" : row.name}
                row={row}
                open={open && isOf(open, row) ? open : null}
                canEdit={canEdit}
                nameField={name}
                act={act}
                onCancel={() => {
                  lands.current = "add";
                  act({ kind: "cancel_agent_profile" });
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

/** Whether an agent profile reads every word of `search`: `opus 5.6` is `Latest Opus` and, beside it, `5.6`. */
export function isFoundBy(search: string): (row: AgentProfileRow) => boolean {
  const words = search.split(/\s+/);
  return ({ name, icon, model }) => {
    const reads = [name, icon, model?.label, model?.provider, model?.state?.words].join(" ");
    return words.every((word) => reads.toLowerCase().includes(word));
  };
}

/** Whether `open` is the model or the fallbacks of the profile in `row`. */
function isOf(open: OpenView, { profile }: AgentProfileRow): boolean {
  return open.kind === "rule"
    ? sameAgentProfile(open.profile, profile)
    : profile.kind === "named" && profile.name === open.profile;
}

function Profile({
  row,
  open,
  canEdit,
  nameField,
  act,
  onCancel,
  onRemove,
}: {
  row: AgentProfileRow;
  open: OpenView | null;
  canEdit: boolean;
  nameField: React.RefObject<HTMLInputElement | null>;
  act: Act;
  onCancel: () => void;
  onRemove: () => void;
}) {
  const id = useId();
  const { profile, name, model, fallbacks, namedBy, problem } = row;
  const isNew = profile.kind === "new";
  const said = model
    ? `${model.label}, ${model.provider}.${model.state ? ` ${model.state.words}` : ""}`
    : CHOOSE_A_MODEL;
  // What a picker closes is what it opened, whatever took its place since.
  const toggle = (kind: OpenView["kind"], step: AgentProfilesAction) => (opens: boolean) => {
    if (opens) act(step);
    else if (open?.kind === kind) act({ kind: "close" });
  };
  return (
    <li>
      <div
        className="profile-name"
        data-setting-path={isNew ? JSON.stringify(["agent_profiles", ""]) : undefined}
      >
        <AgentProfileIdentity row={row} act={act} canEdit={canEdit} />
        {isNew ? (
          <input
            ref={nameField}
            aria-label="Profile name"
            placeholder="name"
            autoCapitalize="off"
            autoComplete="off"
            spellCheck={false}
            value={name}
            aria-invalid={problem !== null}
            aria-describedby={`${id}-problem`}
            onChange={(event) => act({ kind: "name_agent_profile", name: event.target.value })}
            onKeyDown={(event) => {
              if (event.key !== "Enter" || event.nativeEvent.isComposing) return;
              event.preventDefault();
              act({ kind: "open_model", profile });
            }}
          />
        ) : null}
      </div>
      <div
        className="profile-rule"
        data-setting-path={isNew ? undefined : JSON.stringify(["agent_profiles", name])}
      >
        <Picker
          label={open?.kind === "rule" ? open.title : name}
          sheetTitle={open?.kind === "rule" ? open.title : name}
          open={open?.kind === "rule"}
          onOpenChange={toggle("rule", { kind: "open_model", profile })}
          trigger={
            <button
              type="button"
              className="profile-control"
              disabled={!canEdit}
              aria-label={`Model for ${name || "the new agent profile"}: ${said}`}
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
        <Button size="sm" variant="ghost" className="profile-cancel" onClick={onCancel}>
          Cancel
        </Button>
      ) : (
        <div
          className="profile-fallbacks"
          data-setting-path={JSON.stringify(["agent_profiles", name, "fallback"])}
        >
          <Picker
            label={`If ${name} can't run`}
            sheetTitle={`If ${name} can't run`}
            open={open?.kind === "fallbacks"}
            onOpenChange={toggle("fallbacks", { kind: "open_fallbacks", profile: name })}
            trigger={
              <button
                type="button"
                className="profile-control"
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
      {isNew || row.inherited || !canEdit ? null : (
        <button
          type="button"
          className="profile-remove"
          aria-label={`Remove ${name}`}
          title={namedBy ?? undefined}
          onClick={onRemove}
        >
          <Trash2 aria-hidden />
        </button>
      )}
      <p id={`${id}-problem`} className="profile-problem" aria-live="polite">
        {problem}
      </p>
    </li>
  );
}

/** The rule of an agent profile: what it follows, or the version it stays on. */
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

/** The control of a `FallbackList` that opens its models. */
const OPENS_MODELS = "models";

/** What takes over from an agent profile, in order. */
function Fallbacks({ view, act }: { view: FallbackList; act: Act }) {
  const id = useId();
  const list = useRef<HTMLDivElement>(null);
  /** The controls one of which takes the focus once the step is on screen, best first. */
  const lands = useRef<string[]>([]);
  const find = (which: string) =>
    list.current?.querySelector<HTMLElement>(`[data-control=${JSON.stringify(which)}]`) ?? [];
  useLayoutEffect(() => {
    const [control] = lands.current.flatMap(find);
    lands.current = [];
    control?.focus();
    // The models open under it, where the edge of the picker would hide them.
    if (control?.ariaExpanded === "true") control.scrollIntoView?.({ block: "start" });
  });
  const { title, entries, moves, empty, add, others, models } = view;
  const last = entries.length - 1;
  /** The button of the entry that comes in last. */
  const added = `remove ${entries.length}`;
  const take = (action: AgentProfilesAction, ...controls: (string | undefined)[]) => {
    lands.current = controls.filter((which) => which !== undefined);
    act(action);
  };
  // The buttons of an entry go by its place, because two entries of a list can read the same.
  const control = (
    at: number,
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
      data-control={`${what} ${at}`}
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
                  {entry.kind === "agent_profile" ? (
                    <b>
                      <AgentName name={entry.name} icon={entry.icon} />
                    </b>
                  ) : null}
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
                      at,
                      "up",
                      `Move ${entry.name} up`,
                      <ArrowUp aria-hidden />,
                      at > 0,
                      () => take({ kind: "move_fallback_up", at }, `up ${at - 1}`),
                    )}
                    {control(
                      at,
                      "down",
                      `Move ${entry.name} down`,
                      <ArrowDown aria-hidden />,
                      at < last,
                      () => take({ kind: "move_fallback_down", at }, `down ${at + 1}`),
                    )}
                  </>
                ) : null}
                {control(at, "remove", `Remove ${entry.name}`, <X aria-hidden />, true, () =>
                  take(
                    { kind: "remove_fallback", at },
                    // The next one takes its place. The last one leaves the one before it.
                    `remove ${at}`,
                    `remove ${at - 1}`,
                    `add ${entry.name}`,
                    others[0] && `add ${others[0].name}`,
                    OPENS_MODELS,
                  ),
                )}
              </li>
            ))}
          </ol>
          {empty === null ? null : <p className="picker-heading">{empty}</p>}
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
                      { kind: "add_fallback", profile: other.name },
                      next && `add ${next.name}`,
                      added,
                    )
                  }
                >
                  <b>
                    <AgentName name={other.name} icon={other.icon} />
                  </b>{" "}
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
            <button
              type="button"
              className="fallback-another"
              data-control={OPENS_MODELS}
              aria-expanded={models !== null}
              onClick={() => take({ kind: "another_model" }, OPENS_MODELS)}
            >
              {ANOTHER_MODEL}
              <ChevronRight aria-hidden />
            </button>
          </div>
          {models === null ? null : (
            <ModelsToAdd
              models={models}
              onAct={(action) => act({ kind: "fallback_models", action })}
              onAdd={(action) => take({ kind: "fallback_models", action }, added, OPENS_MODELS)}
            />
          )}
        </div>
      </PickerList>
      <p className="picker-foot">{FALLBACKS_IN_ORDER}</p>
    </>
  );
}

/** The models a list can take, under the row that opened them. The arrows walk them and add none. */
function ModelsToAdd({
  models: { search, sections, noMatch },
  onAct,
  onAdd,
}: {
  models: FallbackModels;
  onAct: (action: PickerAction) => void;
  /** The person takes one, and the models close. */
  onAdd: (action: PickerAction) => void;
}) {
  const box = useRef<HTMLDivElement>(null);
  const [held, setHeld] = useState<number>();
  const enters = sections.flatMap(shownRows).find((row) => row.forbidden === null);
  const keys = (event: KeyboardEvent<HTMLDivElement>) => {
    if (event.nativeEvent.isComposing || event.metaKey || event.ctrlKey || event.altKey) return;
    const at = event.target as HTMLElement;
    const field = box.current?.querySelector("input");
    const step = { ArrowDown: 1, ArrowUp: -1 }[event.key];
    if (event.key === "/" && at !== field) {
      field?.focus();
      field?.select();
    } else if (event.key === "Enter" && at === field) {
      if (enters && search.trim()) onAdd({ kind: "take_first_match" });
    } else if (step) {
      const rows = [...(box.current?.querySelectorAll<HTMLElement>("[role=radio]") ?? [])];
      const next = rows.indexOf(at) + step;
      rows[at === field ? 0 : (next + rows.length) % rows.length]?.focus();
    } else return;
    event.preventDefault();
  };
  return (
    // biome-ignore lint/a11y/noStaticElementInteractions: it hears the keys of the controls in it
    <div ref={box} className="fallback-models" style={{ minHeight: held }} onKeyDown={keys}>
      <div className="picker-search">
        <Search aria-hidden />
        <input
          aria-label={SEARCH_MODELS}
          placeholder={SEARCH_MODELS}
          autoComplete="off"
          spellCheck={false}
          value={search}
          onChange={(event) => {
            const text = event.target.value;
            // What a search leaves out would move the field under the hand that types.
            if (!text) setHeld(undefined);
            else if (!search && box.current) setHeld(heightToHold(box.current));
            onAct({ kind: "search", text });
          }}
        />
      </div>
      <div role="radiogroup" aria-label="Model">
        {sections.map((section) => (
          <ModelSection
            key={section.provider}
            section={section}
            enters={enters}
            adds
            onFold={() => onAct({ kind: "fold_older", provider: section.provider })}
            onPick={(picks) => onAdd({ kind: "pick", picks })}
          />
        ))}
        {noMatch === null ? null : <p className="picker-empty">{noMatch}</p>}
      </div>
    </div>
  );
}

/** How tall `models` is, up to what its picker shows of it at once. */
function heightToHold(models: HTMLElement): number {
  const shows = models.closest(".picker-list")?.clientHeight ?? 0;
  return Math.min(models.offsetHeight, shows);
}

/** How many entries before `at` have its name, which a list can hold twice. */
function countBefore(entries: ReadonlyArray<FallbackRow>, at: number): number {
  return entries.slice(0, at).filter(({ name }) => name === entries[at]?.name).length;
}
