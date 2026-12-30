// Studio shows the model rule and current version for each agent profile in a project.
// The workflow engine supplies the role bindings. The desktop uses the same projection
// in `crates/render/src/project_agent_profiles.rs`.

import type {
  AgentProfile,
  AgentProfileIcon,
  Config,
  KnownCli,
  Model,
  ProviderModelsView,
  Refresh,
} from "../../protocol/generated";
import {
  effortFor,
  knownCli,
  modelToday,
  modelWords,
  providerName,
  ruleLabel,
  ruleOf,
} from "./model";
import { ModelLists } from "./modelPicker";
import { listed } from "./words";

export interface ProjectAgentProfile {
  readonly name: string;
  readonly icon: AgentProfileIcon | null;
  /** The CLI that runs it, for its mark. `null` for an agent Yunta knows nothing about. */
  readonly cli: KnownCli | null;
  /** `Claude Code`, for who does not see the mark. */
  readonly provider: string;
  /** `Latest Opus · High`. */
  readonly rule: string;
  /** `Opus 5.6 · High`, or the rule when nobody says which version it stands for. */
  readonly runs: string;
  /** `Opus 5.6`, without the effort. */
  readonly model: string;
}

type ProjectConfig = Pick<Config, "agent_profiles" | "providers">;

export class ProjectAgentProfiles {
  private readonly lists = new ModelLists();

  constructor(
    /** `null` for the project the daemon runs in, when it has no name here. */
    private project: string | null,
    /** The settings the project resolves to. `null` until they are read. */
    private config: ProjectConfig | null,
  ) {}

  /** Another project, or other settings of the same one. */
  configRead(project: string | null, config: ProjectConfig | null): void {
    this.project = project;
    this.config = config;
  }

  /** The profiles come on screen. Gives the `provider.models` to send. */
  shown(): Refresh | null {
    return this.lists.opened();
  }

  modelsListed(refresh: Refresh, lists: ReadonlyArray<ProviderModelsView>): Refresh | null {
    return this.lists.listed(refresh, lists);
  }

  modelsUnlisted(refresh: Refresh): void {
    this.lists.unanswered(refresh);
  }

  /** What to call the project in a sentence. */
  place(): string {
    return this.project ?? "this project";
  }

  /** Models for a workflow role, including those listed by a locally named CLI provider. */
  modelsFor(cli: KnownCli): readonly Model[] {
    const list = this.lists.of(cli);
    return list?.models.filter((model) => !list.refused?.includes(model.id)) ?? [];
  }

  /** The profiles, by name. */
  all(): ReadonlyArray<ProjectAgentProfile> {
    return Object.entries(this.config?.agent_profiles ?? {})
      .map(([name, profile]) => this.read(name, profile))
      .sort((a, b) => (a.name < b.name ? -1 : 1));
  }

  /** Whether this project gives `name` to no profile, once its settings are read. */
  lacks(name: string): boolean {
    return this.config !== null && this.find(name) === null;
  }

  /** `null` for a name this project gives to no profile. */
  find(name: string): ProjectAgentProfile | null {
    const profiles = this.config?.agent_profiles ?? {};
    const profile = Object.hasOwn(profiles, name) ? profiles[name] : undefined;
    return profile ? this.read(name, profile) : null;
  }

  /** The models that same-name profiles provide here. Absent if no profile matches. */
  hint(named: ReadonlyArray<string>): string | null {
    const models = new Set(named.flatMap((name) => this.find(name)?.model ?? []));
    if (models.size === 0) {
      return null;
    }
    const runs = named.length > 1 ? "they run" : "it runs";
    return `In ${this.place()} ${runs} ${listed([...models])}. Another project can use other models without touching this workflow.`;
  }

  private read(
    name: string,
    { provider, model, effort = null, icon = null }: AgentProfile,
  ): ProjectAgentProfile {
    const list = this.lists.of(provider);
    const cli = list ? (list.cli ?? null) : this.cliOf(provider);
    const offered = {
      cli,
      defaultModel: list?.default_model ?? null,
      models: list?.models ?? [],
    };
    const rule = ruleOf(model ?? null, offered);
    const today = modelToday(rule, offered);
    const provided = list?.provider_name ?? providerName(provider, cli);
    const label = ruleLabel(rule, provided);
    const level = today ? effortFor(today, effort) : effort;
    const exact = today?.name ?? label;
    return {
      name,
      icon,
      cli,
      provider: provided,
      rule: modelWords({ name: label, effort: level }),
      runs: modelWords({ name: exact, effort: level }),
      model: exact,
    };
  }

  private cliOf(provider: string): KnownCli | null {
    return this.config?.providers?.[provider]?.cli ?? knownCli(provider);
  }
}
