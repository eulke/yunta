import { useQuery } from "@tanstack/react-query";
import { useMemo } from "react";
import { yuntaClient } from "../../protocol/client";
import type { BridgeField, ConnectorListResult, KnownBridge } from "../../protocol/generated";
import { useKnownBridges } from "../../protocol/queries";
import { projectsIn, targetKey } from "../connectors/routes";

export type FactChoice = { title: string; value: string };
type Source = { title: string; facts: Record<string, string>; projects: string[] };
type Provider = { name: string; title: string; accounts: string[]; sources: Source[] };

/** Keep only routes into this workspace. A standalone request can resolve to the caller's
 * first organization, which never supplies suggestions for a standalone workspace. */
function connectedSources(
  host: ConnectorListResult,
  organization: string | null,
  workspace: string,
): Provider[] {
  if ((host.organization ?? null) !== organization) return [];
  const targets = new Set(
    host.catalog.targets.filter((t) => t.workspace === workspace).map(targetKey),
  );
  return host.items.flatMap(({ allowed, description, connections }) => {
    if (!allowed) return [];
    const sources: Source[] = [];
    const accounts: string[] = [];
    for (const { id, state, permissions, policy } of connections) {
      if (!permissions.edit_routes && !permissions.manage) continue;
      accounts.push(id);
      if (state !== "running") continue;
      for (const source of policy.sources) {
        const route = Object.hasOwn(policy.routes, source.id) && policy.routes[source.id];
        if (!route) continue;
        const projects = projectsIn(route, host.catalog)
          .filter((t) => targets.has(targetKey(t)))
          .map((t) => t.project);
        if (projects.length) sources.push({ title: source.title, facts: source.facts, projects });
      }
    }
    return accounts.length
      ? [{ name: description.name, title: description.title, accounts, sources }]
      : [];
  });
}

type RuleBridge = Pick<KnownBridge, "name" | "title" | "facts">;

/** Rules match the provider. The account name identifies a listener and its description. */
export function useRuleSources(
  workspace: string | undefined,
  organization: string | null,
  source: string,
  project: string,
) {
  const known = useKnownBridges();
  const catalog = useQuery({
    queryKey: ["ruleSources", organization, workspace],
    enabled: Boolean(workspace),
    retry: false,
    gcTime: 0,
    refetchOnWindowFocus: "always",
    queryFn: async ({ signal }) => {
      if (!workspace) return [];
      const host = await yuntaClient.call("connector.list", organization ? { organization } : {}, {
        signal,
      });
      return connectedSources(host, organization, workspace);
    },
  });
  const providers = catalog.isSuccess ? catalog.data : undefined;
  return useMemo(
    () => ruleSources(known, providers ?? [], source, project),
    [known, providers, source, project],
  );
}

function ruleSources(
  known: readonly KnownBridge[],
  providers: Provider[],
  source: string,
  project: string,
) {
  const accounts = new Set(providers.flatMap((p) => p.accounts));
  const bridges = new Map<string, RuleBridge>(
    known.filter((b) => !accounts.has(b.name)).map((b) => [b.name, b]),
  );
  const choices = new Map<string, Map<string, FactChoice>>();
  for (const provider of providers) {
    const { name, title, sources } = provider;
    if (!sources.length) continue;
    const registered = known.find((b) => provider.accounts.includes(b.name)) ?? bridges.get(name);
    const facts: Record<string, BridgeField> = { ...registered?.facts };
    if (name === source) {
      for (const item of sources) {
        if (project && !item.projects.includes(project)) continue;
        for (const [key, value] of Object.entries(item.facts)) {
          if (!Object.hasOwn(facts, key)) {
            facts[key] = {
              title: key.charAt(0).toUpperCase() + key.slice(1).replaceAll("_", " "),
              example: value,
            };
          }
          const values = choices.get(key) ?? new Map<string, FactChoice>();
          values.set(value, { title: item.title, value });
          choices.set(key, values);
        }
      }
    }
    bridges.set(name, { name, title, facts });
  }
  return { bridges: [...bridges.values()], choices };
}
