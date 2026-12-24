// What each provider offers, for the page of the providers: its models by family, the one it runs
// by default, how old its list is and why it has none. `crates/render/src/views.rs` holds the twins
// of the words about the default and of the families.

import type { ModelRefresh, ProviderModelsView } from "../../protocol/generated";
import { byFamily, nameOf } from "./model";
import { ModelLists } from "./modelPicker";
import { timeAgo } from "./words";

export interface ProviderList {
  /** `Runs Opus 5.6 by default.` `null` for a provider with no models to run. */
  readonly byDefault: string | null;
  readonly families: ReadonlyArray<ListedFamily>;
  /** `Checked 2 min ago`, or that nobody has. */
  readonly checked: string;
  /** Why there is no list, or why this one is not new. */
  readonly why: string | null;
  /** `Ran out of quota 20 min ago`. */
  readonly ranOut: string | null;
}

export interface ListedFamily {
  readonly name: string;
  /** `5.6, 5.5 (not allowed)`, or `one version` for a model whose name has none. */
  readonly versions: string;
}

export class ProviderLists {
  private readonly lists = new ModelLists();
  private failed = false;

  /** The page comes on screen. Gives the `provider.models` to send. */
  shown(): ModelRefresh | null {
    return this.lists.opened();
  }

  /** A person looks for new models. Gives the `provider.models` to send. */
  lookForNew(): ModelRefresh | null {
    return this.lists.lookForNew();
  }

  modelsListed(
    refresh: ModelRefresh,
    lists: ReadonlyArray<ProviderModelsView>,
  ): ModelRefresh | null {
    this.failed = false;
    return this.lists.listed(refresh, lists);
  }

  modelsUnlisted(refresh: ModelRefresh): void {
    this.failed = true;
    this.lists.unanswered(refresh);
  }

  isChecking(): boolean {
    return this.lists.isChecking();
  }

  /** Whether the last question got no answer. */
  hasFailed(): boolean {
    return this.failed && !this.lists.isChecking();
  }

  /** The providers, with what the daemon says of each. */
  providers(): ReadonlyArray<ProviderModelsView> {
    return this.lists.providers();
  }

  of(provider: string, now: number): ProviderList | null {
    const list = this.lists.of(provider);
    if (!list) {
      return null;
    }
    const { models, checked_at, out_of_quota_at, source, note } = list;
    const observed = source === "observed" ? OBSERVED : null;
    return {
      byDefault: models.length === 0 ? null : defaultWords(list),
      families: familiesOf(list),
      checked: checked_at == null ? "Not checked yet" : `Checked ${timeAgo(checked_at, now)}`,
      why: note ?? (models.length === 0 ? "It lists no models." : observed),
      ranOut: out_of_quota_at == null ? null : `Ran out of quota ${timeAgo(out_of_quota_at, now)}`,
    };
  }
}

const OBSERVED = "Its CLI gives no list. These are the ones its sessions ran.";

function defaultWords({ default_model: id, models, cli }: ProviderModelsView): string {
  if (id == null) {
    return "Doesn't say its default.";
  }
  const name = models.find((model) => model.id === id)?.name ?? nameOf(cli ?? null, id);
  return `Runs ${name} by default.`;
}

function familiesOf({ models, refused = [] }: ProviderModelsView): ReadonlyArray<ListedFamily> {
  return byFamily(models).map((versions) => ({
    name: versions[0]?.family.name ?? "",
    versions: versions
      .map(({ id, version }) => {
        const said = version ?? "one version";
        return refused.includes(id) ? `${said} (not allowed)` : said;
      })
      .join(", "),
  }));
}
