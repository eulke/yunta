// The runners of a project, for who writes a workflow. `crates/render/src/project_runners.rs` is
// the twin that the desktop reads.
//
// A workflow names a runner and never a model, so the same one works in every project. Whoever
// writes it still wants to know what a step runs, so each runner says its rule and the version that
// rule stands for in one project.

import type {
  Config,
  KnownCli,
  ProviderModelsView,
  Refresh,
  RunnerConfig,
  RunnerIcon,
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

export interface ProjectRunner {
  readonly name: string;
  readonly icon: RunnerIcon | null;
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

type RunnersConfig = Pick<Config, "runners" | "providers">;

export class ProjectRunners {
  private readonly lists = new ModelLists();

  constructor(
    /** `null` for the project the daemon runs in, when it has no name here. */
    private project: string | null,
    /** The settings the project resolves to. `null` until they are read. */
    private config: RunnersConfig | null,
  ) {}

  /** Another project, or other settings of the same one. */
  configRead(project: string | null, config: RunnersConfig | null): void {
    this.project = project;
    this.config = config;
  }

  /** The runners come on screen. Gives the `provider.models` to send. */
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

  /** The runners, by name. */
  all(): ReadonlyArray<ProjectRunner> {
    return Object.entries(this.config?.runners ?? {})
      .map(([name, runner]) => this.read(name, runner))
      .sort((a, b) => (a.name < b.name ? -1 : 1));
  }

  /** Whether this project gives `name` to no runner, once its settings are read. */
  lacks(name: string): boolean {
    return this.config !== null && this.find(name) === null;
  }

  /** `null` for a name this project gives to no runner. */
  find(name: string): ProjectRunner | null {
    const runners = this.config?.runners ?? {};
    const runner = Object.hasOwn(runners, name) ? runners[name] : undefined;
    return runner ? this.read(name, runner) : null;
  }

  /**
   * What the runners `named` by a step run here, and that it is only here. `null` when this project
   * has none of them.
   */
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
    { provider, model, effort = null, icon = null }: RunnerConfig,
  ): ProjectRunner {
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
