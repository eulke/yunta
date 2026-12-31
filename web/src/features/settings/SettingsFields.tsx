import { Link, useLocation, useNavigate, useSearch } from "@tanstack/react-router";
import { ChevronDown } from "lucide-react";
import {
  type ReactNode,
  useEffect,
  useEffectEvent,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import type { Config, ConfigField, ConfigForm } from "../../protocol/generated";
import { IF_IT_CANNOT_RUN } from "../models/agentProfileSettings";
import { AgentProfiles, isFoundBy } from "./AgentProfiles";
import { type Group as ExecutionGroup, ExecutionSettings, groups } from "./ExecutionSettings";
import { OutsidePlanSetting } from "./OutsidePlanSetting";
import { RoleAssignments } from "./RoleAssignments";
import { linesOf, SettingRow } from "./SettingRow";
import { SettingsTabs } from "./SettingsTabs";
import { ExtraValues, SettingValue } from "./SettingsValues";
import { displayValue } from "./settingsChoices";
import {
  type SettingsSurface,
  type SettingsTopic,
  sectionSurface,
  topicOf,
  topicsFor,
} from "./settingsTopics";
import type { AgentProfilesOfLayer } from "./useAgentProfileSettings";
import { at, type Change, record, samePath } from "./useSettingsForm";

/** What the configuration names one by one, each in a section of its own. */
type Group = "agent_profiles" | "assignments" | ExecutionGroup;

export type { SettingsSurface } from "./settingsTopics";

export const named: Group[] = [
  "agent_profiles",
  "assignments",
  ...(Object.keys(groups) as ExecutionGroup[]),
];

export function titleOf(group: Group) {
  if (group === "agent_profiles") return "Agent profiles";
  return group === "assignments" ? "Workflow roles" : groups[group].title;
}

export const nestedLabels: Record<Group, Record<string, string>> = {
  assignments: {},
  agent_profiles: {
    icon: "Icon",
    personality: "Personality",
    provider: "Provider",
    model: "Model",
    effort: "Reasoning effort",
    fallback: "Fallback profiles",
  },
  providers: {
    cli: "CLI",
    acp: "ACP executable and arguments",
    command: "Launch command override",
    hosts: "Allowed hosts",
    loads: "Load settings from",
    gateway: "Gateway access",
  },
  commands: {
    cmd: "Command text",
    environment: "Environment",
    network: "Network hosts",
    secrets: "Secret names",
    report: "Test report",
    repeatable: "Repeatable",
    flake_sensitive: "Sensitive to flaky results",
  },
};

function executionTerms(group: ExecutionGroup, values: unknown) {
  const terms = Object.values(nestedLabels[group]);
  if (group === "providers") terms.push("Launch with");
  for (const [name, spec] of Object.entries(record(at(values, [group])))) {
    terms.push(name);
    const data = record(spec);
    const keys = group === "commands" ? ["environment", "report"] : ["cli", "loads"];
    for (const key of keys) if (typeof data[key] === "string") terms.push(data[key]);
  }
  return terms;
}

const LIMIT_SECTIONS = [
  "Cost and tokens",
  "Concurrency",
  "Execution",
  "Timeouts",
  "Storage",
] as const;

function limitSection(field: ConfigField): (typeof LIMIT_SECTIONS)[number] {
  const key = field.path[1] ?? "";
  if (field.row || key === "strict_budget") return "Cost and tokens";
  if (key.startsWith("parallel_") || key === "max_concurrent_runs_per_repo") return "Concurrency";
  if (
    field.rules?.quantity === "duration" ||
    ["session_idle", "session_wall", "judgment_timeout"].includes(key)
  )
    return "Timeouts";
  if (
    field.rules?.quantity === "bytes" ||
    [
      "tool_output_inline",
      "inline_context",
      "session_memory",
      "disk",
      "object_size",
      "artifact_size",
      "checkpoint_size",
    ].includes(key)
  )
    return "Storage";
  return "Execution";
}

function remaining(values: unknown, known: string[][]): Record<string, unknown> {
  const other: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(record(values))) {
    const matches = known.filter((path) => path[0] === key);
    if (matches.some((path) => path.length === 1)) continue;
    const child = matches.length
      ? remaining(
          value,
          matches.map((path) => path.slice(1)),
        )
      : value;
    if (!matches.length || Object.keys(record(child)).length)
      Object.defineProperty(other, key, { value: child, enumerable: true });
  }
  return other;
}

export function otherSettings(values: unknown, fields: ConfigField[], hidden: string[][] = []) {
  return remaining(values, [
    ...fields.map((field) => field.path),
    ...named.map((group) => [group]),
    ["version"],
    ...hidden,
  ]);
}

export function SettingsFields({
  surface,
  ownerName,
  showPersonal,
  form,
  focusPath,
  values,
  profiles,
  effective,
  personal,
  canEdit,
  change,
  workspacePreview,
  projectAccess,
  shared = false,
  overview,
}: {
  surface: SettingsSurface;
  showPersonal: boolean;
  ownerName?: string | undefined;
  form: ConfigForm;
  focusPath: string[] | undefined;
  values: unknown;
  profiles: AgentProfilesOfLayer;
  effective: Config | null;
  personal: boolean;
  canEdit: boolean;
  change: Change;
  projectAccess?: ReactNode;
  shared?: boolean;
  overview?: ReactNode;
  workspacePreview: (branch: string | undefined, worktree: string | undefined) => ReactNode;
}) {
  const delivery = form.fields.filter((field) => field.section === "Delivery");
  const execution = surface === "execution";
  const fields =
    surface === "general"
      ? form.fields
      : form.fields.filter((field) => sectionSurface(field.section) === surface);
  const categories = named.filter(
    (group) =>
      surface === "general" ||
      (sectionSurface(titleOf(group)) === surface && (!shared || group !== "providers")),
  );
  const extra = otherSettings(values, form.fields, [
    ["forge", "connector"],
    ["forge", "remote"],
  ]);
  const sections = Array.from(
    new Set([
      ...(execution ? [] : fields.slice(0, 1).map((f) => f.section)),
      ...categories.map(titleOf),
      ...fields.map((f) => f.section),
      ...(!execution && Object.keys(extra).length ? ["Other settings"] : []),
    ]),
  );
  const hash = useLocation({ select: (location) => location.hash });
  const { takes_over_from: profile, owner, project } = useSearch({ strict: false });
  const leadsToAgentProfiles = hash === "profiles" || profile !== undefined;
  const sectionRef = useRef<HTMLDivElement>(null);
  const topics = topicsFor(sections, surface === "general");
  const [otherOpen, showOther] = useState(false);
  const [expanded, expand] = useState<Partial<Record<ExecutionGroup, string>>>({});
  const requested = profile !== undefined ? "profiles" : hash;
  const selected =
    topics.find((topic) => topic.key === requested || topic.related.includes(requested))?.key ??
    topics.find((t) => t.sections.includes(sections[0] ?? ""))?.key ??
    topics[0]?.key ??
    "general";
  const localTab = useRef(false);
  const [filter, setFilter] = useState("");
  const navigate = useNavigate();
  // The form is read by the time an effect runs, so the list of an agent profile can open.
  const openList = useEffectEvent((name: string) => {
    if (canEdit) profiles.act({ kind: "open_fallbacks", profile: name });
    return profiles.settings.model.openView(0) !== null;
  });
  // The list opens beside its control, which can be under the edge of the window. The address stops
  // naming it, or it would open again each time these fields come back on screen.
  const showList = useEffectEvent((name: string) => {
    // Consuming the link keeps focus inside the fallback dialog and on its opener after Escape.
    localTab.current = true;
    const path = JSON.stringify(["agent_profiles", name, "fallback"]);
    [...(sectionRef.current?.querySelectorAll<HTMLElement>("[data-setting-path]") ?? [])]
      .find((control) => control.dataset.settingPath === path)
      ?.scrollIntoView?.({ block: "center" });
    void navigate({
      to: ".",
      search: { ...(owner && { owner }), ...(project && { project }) },
      hash: "profiles",
      replace: true,
      resetScroll: false,
    });
  });
  useEffect(() => {
    if (!leadsToAgentProfiles || (localTab.current && profile === undefined)) return;
    setFilter("");
    const opened = profile !== undefined && openList(profile) ? profile : undefined;
    // The rows are on screen by the next frame.
    const frame = requestAnimationFrame(() => {
      if (opened !== undefined) return showList(opened);
      sectionRef.current
        ?.querySelector<HTMLElement>("[data-group-title=profiles]")
        ?.focus({ preventScroll: true });
      sectionRef.current?.scrollIntoView?.({ block: "start" });
    });
    return () => cancelAnimationFrame(frame);
  }, [leadsToAgentProfiles, profile]);
  const query = filter.trim().toLowerCase();
  const searching = query !== "";
  // A search finds an agent profile by what it runs today, which the lists say.
  useEffect(() => {
    if (searching) profiles.settings.ask((model) => model.shown());
  }, [searching, profiles.settings]);
  const selectTopic = (key: SettingsTopic["key"]) => {
    localTab.current = true;
    setFilter("");
    if (hash !== key) {
      void navigate({ to: ".", hash: key, search: true, resetScroll: false });
    }
    if (key === "profiles" || key === "roles" || key === "providers") {
      requestAnimationFrame(() =>
        sectionRef.current
          ?.querySelector<HTMLElement>(`[data-group-title="${key}"]`)
          ?.scrollIntoView?.({ block: "nearest" }),
      );
    }
    const panel = sectionRef.current;
    if (panel && panel.getBoundingClientRect().top < 0) panel.scrollIntoView({ block: "start" });
  };
  const pick = (section: string) => selectTopic(topicOf(section));
  const pendingFocus = useRef<string[]>(undefined);
  const lastRequest = useRef<string[]>(undefined);
  useLayoutEffect(() => {
    if (!focusPath || lastRequest.current === focusPath) return;
    lastRequest.current = focusPath;
    const group = named.find((key) => key === focusPath[0]);
    const field = fields.find((item) => samePath(focusPath, item.path));
    pendingFocus.current = focusPath;
    const entry = focusPath[1];
    if ((group === "commands" || group === "providers") && entry) {
      expand((current) => ({ ...current, [group]: entry }));
    }
    const section = group ? titleOf(group) : (field?.section ?? "Other settings");
    const to = topicOf(section);
    if (hash !== to) {
      void navigate({ to: ".", hash: to, search: true, resetScroll: false });
    }
    if (section === "Other settings") showOther(true);
    setFilter("");
  }, [focusPath, fields, navigate, hash]);
  useLayoutEffect(() => {
    const path = pendingFocus.current;
    if (!path) return;
    const rows = Array.from(
      sectionRef.current?.querySelectorAll<HTMLElement>("[data-setting-path]") ?? [],
    );
    const rowOf = (length: number) =>
      rows.find((el) => el.dataset.settingPath === JSON.stringify(path.slice(0, length)));
    // One control writes the provider, the model and the effort of an agent profile.
    const row = rowOf(path.length) ?? (path[0] === "agent_profiles" ? rowOf(2) : undefined);
    const control =
      row?.querySelector<HTMLElement>("input[aria-invalid=true]:not(:disabled)") ??
      row?.querySelector<HTMLElement>("input:not(:disabled),select,textarea") ??
      row?.querySelector<HTMLElement>("button");
    if (control) {
      for (let el = control.parentElement; el; el = el.parentElement)
        if (el instanceof HTMLDetailsElement) el.open = true;
      control.focus();
      control.scrollIntoView?.({ block: "center" });
      pendingFocus.current = undefined;
    }
  });
  const matches = (...parts: string[]) => parts.some((part) => part.toLowerCase().includes(query));
  const isFound = (field: ConfigField) =>
    matches(
      field.section,
      field.row ?? "",
      field.label,
      field.description,
      field.path.join("."),
      ...(field.section === "Limits" ? [limitSection(field)] : []),
      ...field.options.flatMap((value) => [value, displayValue(field, value)]),
      ...(field.leeway?.options.map(({ name }) => name) ?? []),
    );
  const showDeliveryLink =
    execution &&
    searching &&
    (delivery.some(isFound) ||
      matches("Delivery", "Pull request settings", "PRs", "forge.connector", "repository"));
  const visible = linesOf(searching ? form.fields : fields)
    .filter((line) => line.some(isFound))
    .flat();
  const nested = (group: Group) =>
    Boolean(query) &&
    (group === "assignments"
      ? matches(
          "assignments",
          ...Object.entries(form.catalog?.assignments ?? {}).flatMap(([role, target]) => [
            role,
            target.agent_profile,
          ]),
        )
      : group === "agent_profiles"
        ? matches("Identity", IF_IT_CANNOT_RUN, ...Object.values(nestedLabels.agent_profiles)) ||
          profiles.settings.model.profiles().some(isFoundBy(query)) ||
          form.catalog?.agent_profiles.some(({ name, provider, model }) =>
            matches(name, provider, model ?? ""),
          ) ||
          Object.entries(record(at(values, ["agent_profiles"]))).some(([name, profile]) => {
            const { provider, model } = record(profile);
            return matches(
              name,
              typeof provider === "string" ? provider : "",
              typeof model === "string" ? model : "",
            );
          })
        : matches(...executionTerms(group, values)));
  const matchesSection = (section: string) => {
    const group = named.find((key) => titleOf(key) === section);
    const intro =
      group === undefined || group === "agent_profiles" || group === "assignments"
        ? ""
        : groups[group].intro;
    if (group && (matches(section, intro) || nested(group))) return true;
    return section === "Other settings"
      ? matches(section, ...Object.keys(extra))
      : visible.some((f) => f.section === section);
  };
  const results = sections.filter((section) =>
    searching
      ? matchesSection(section)
      : topics.find((topic) => topic.key === selected)?.sections.some((name) => name === section),
  );
  function renderField(field: ConfigField) {
    const key = field.path.join(".");
    if (field.leeway) {
      return (
        <OutsidePlanSetting
          key={key}
          field={field}
          leeway={field.leeway}
          values={values}
          change={change}
        />
      );
    }
    const hints =
      key === "guards"
        ? form.catalog?.commands
        : key === "env.pass" && !personal
          ? field.options.length
            ? field.options
            : field.rules?.inherited?.split(", ").filter(Boolean)
          : undefined;
    return (
      <SettingValue
        key={JSON.stringify(field.path)}
        field={{ ...field, hints }}
        values={values}
        change={change}
        inherit
        ownerName={ownerName}
      />
    );
  }
  function renderLine(line: ConfigField[]) {
    const name = line[0]?.row;
    if (!name) return line.map(renderField);
    return (
      <SettingRow
        key={`${line[0]?.section} ${name}`}
        name={name}
        fields={line}
        all={fields}
        values={values}
        change={change}
      />
    );
  }
  const template = (name: string) => {
    const field = fields.find(
      (f) => f.path[0] === "workspace" && f.path[1] === name && f.path[2] !== "edit_template",
    );
    if (!field) return undefined;
    const value = at(values, field.path);
    return typeof value === "string" ? value : (field.effective ?? undefined);
  };
  if (surface === "delivery") {
    return (
      <div ref={sectionRef}>
        <fieldset className="min-w-0 divide-y divide-border-subtle" disabled={!canEdit}>
          <legend className="sr-only">Git and merge settings</legend>
          {linesOf(delivery).map(renderLine)}
        </fieldset>
      </div>
    );
  }
  const showAccess =
    projectAccess &&
    ((!query && selected === "general") ||
      (searching &&
        matches(
          "Pull requests",
          "Repository",
          "Incoming requests",
          "Connect an account",
          "Project connections",
        )));
  return (
    <div ref={sectionRef} className="min-w-0 scroll-mt-40 [overflow-wrap:anywhere]">
      <SettingsTabs
        topics={topics}
        active={selected}
        choose={selectTopic}
        filter={filter}
        setFilter={setFilter}
        matches={results.length + Number(showDeliveryLink) + Number(Boolean(showAccess))}
      >
        <div className="min-w-0 space-y-6">
          {showAccess ? projectAccess : null}
          {showDeliveryLink ? (
            <Link
              to="/settings/$scope"
              params={{ scope: "delivery" }}
              search={owner ? { owner } : {}}
              className="flex min-h-11 items-center text-body font-medium text-tone-accent-fg hover:underline"
            >
              Open delivery settings
            </Link>
          ) : null}
          {results.map((section) => {
            const group = named.find((key) => titleOf(key) === section);
            const sectionFields = visible.filter((field) => field.section === section);
            return (
              <section key={section} aria-label={`${section} settings`} className="min-w-0">
                <fieldset className="min-w-0" disabled={!canEdit && !group}>
                  {group ? (
                    <>
                      {group === "assignments" ? (
                        <RoleAssignments
                          shared={shared}
                          catalog={form.catalog}
                          values={values}
                          personal={personal}
                          canEdit={canEdit}
                          change={change}
                          openProfiles={() => pick(titleOf("agent_profiles"))}
                          query={query}
                        />
                      ) : group === "agent_profiles" ? (
                        <AgentProfiles
                          profiles={profiles}
                          search={query}
                          canEdit={canEdit}
                          onAdd={() => pick(section)}
                        />
                      ) : (
                        <ExecutionSettings
                          group={group}
                          onCreate={() => pick(section)}
                          expanded={expanded[group]}
                          expand={(name) => expand((current) => ({ ...current, [group]: name }))}
                          catalog={form.catalog}
                          query={nested(group) ? query : undefined}
                          values={values}
                          effective={effective}
                          personal={personal}
                          change={change}
                          canEdit={canEdit}
                        />
                      )}
                      {sectionFields.length ? (
                        <fieldset
                          disabled={!canEdit}
                          className="min-w-0 divide-y divide-border-subtle"
                        >
                          {sectionFields.map(renderField)}
                        </fieldset>
                      ) : null}
                    </>
                  ) : (
                    <>
                      {section !== "Other settings" && (
                        <h3
                          className={
                            query ||
                            section === "Workspace" ||
                            section === "Prices" ||
                            (section === "Side chat" && surface === "general") ||
                            (section === "Environment" && sections.includes("Workspace"))
                              ? "text-body font-semibold text-ink-primary"
                              : "sr-only"
                          }
                        >
                          {section === "Workspace"
                            ? "Branches and worktrees"
                            : section === "Prices"
                              ? "Model prices"
                              : section}
                        </h3>
                      )}
                      {section === "Other settings" ? (
                        <>
                          <button
                            type="button"
                            aria-expanded={otherOpen || searching}
                            onClick={() => showOther(!otherOpen)}
                            hidden={searching}
                            className="flex w-full items-center justify-between border-t border-border-subtle py-4 text-body font-medium text-ink-primary"
                          >
                            Other settings
                            <ChevronDown
                              className={`size-4 ${otherOpen ? "rotate-180" : ""}`}
                              aria-hidden
                            />
                          </button>
                          {searching && (
                            <h3 className="text-body font-semibold text-ink-primary">
                              Other settings
                            </h3>
                          )}
                          {otherOpen || searching ? (
                            <ExtraValues values={extra} change={change} />
                          ) : null}
                        </>
                      ) : section === "Limits" ? (
                        <div className="space-y-4 pt-3">
                          {LIMIT_SECTIONS.map((title) => {
                            const limits = linesOf(
                              sectionFields.filter((field) => limitSection(field) === title),
                            );
                            if (!limits.length) return null;
                            const explicit = limits.filter((line) =>
                              line.some((field) => at(values, field.path) !== undefined),
                            ).length;
                            return (
                              <section key={title} aria-label={title}>
                                <div className="flex items-baseline justify-between gap-2 border-b border-border-subtle pb-2">
                                  <h4 className="text-label font-semibold text-ink-primary">
                                    {title}
                                  </h4>
                                  <span className="text-caption text-ink-muted">
                                    {explicit} of {limits.length} set here
                                  </span>
                                </div>
                                <div className="divide-y divide-border-subtle">
                                  {limits.map(renderLine)}
                                </div>
                              </section>
                            );
                          })}
                        </div>
                      ) : (
                        <div className="divide-y divide-border-subtle">
                          {linesOf(sectionFields).map(renderLine)}
                        </div>
                      )}
                    </>
                  )}
                </fieldset>
                {section === "Workspace"
                  ? workspacePreview(template("branch"), template("worktree"))
                  : null}
                {section === "Prices" ? (
                  <p className="border-t border-border-subtle pt-3 text-caption text-ink-muted">
                    To set the price of a model that has none, open{" "}
                    <Link className="text-tone-accent-fg underline" to="/providers">
                      Providers
                    </Link>
                    .
                  </p>
                ) : null}
                {section === "Environment" && !personal && showPersonal ? (
                  <p className="border-t border-border-subtle pt-3 text-caption text-ink-muted">
                    To set the proxy and CA bundle on this machine, open{" "}
                    <Link
                      className="text-tone-accent-fg underline"
                      to="/settings/$scope"
                      params={{ scope: "person" }}
                      hash="environment"
                    >
                      This computer
                    </Link>
                    .
                  </p>
                ) : null}
              </section>
            );
          })}
          {!searching && selected === "general" && overview}
        </div>
      </SettingsTabs>
    </div>
  );
}
