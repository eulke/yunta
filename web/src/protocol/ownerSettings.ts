import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { yuntaClient } from "./client";
import type { MethodParams, SettingsOwner } from "./generated";
import { queryKeys } from "./queries";

export function ownerKey(owner: SettingsOwner) {
  return owner.kind === "organization" ? `organization:${owner.id}` : owner.kind;
}

// A directory or review can lose access when a membership or connection changes.
const currentAccess = {
  staleTime: 0,
  gcTime: 0,
  refetchOnWindowFocus: "always",
  retry: false,
} as const;

export function useSettingsDirectory(enabled: boolean) {
  return useQuery({
    ...currentAccess,
    queryKey: ["settings", "list"],
    queryFn: ({ signal }) => yuntaClient.call("settings.list", {}, { signal }),
    enabled,
  });
}

export function useSharedSource(owner: SettingsOwner | undefined) {
  return useQuery({
    ...currentAccess,
    queryKey: ["settings", "get", owner],
    enabled: Boolean(owner),
    queryFn: ({ signal }) => {
      if (!owner) throw new Error("Choose who these settings apply to.");
      return yuntaClient.call("settings.get", { owner }, { signal });
    },
  });
}

export function useDeliveryProvider(owner: SettingsOwner) {
  return useQuery({
    ...currentAccess,
    queryKey: [...queryKeys.pullRequestDelivery, "provider", owner],
    queryFn: ({ signal }) => yuntaClient.call("connector.delivery_provider", { owner }, { signal }),
  });
}

export function useSaveDeliveryProvider() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (params: MethodParams<"connector.set_delivery_provider">) =>
      yuntaClient.call("connector.set_delivery_provider", params),
    onSettled: async () => {
      await Promise.all(
        [queryKeys.pullRequestDelivery, ["preflight"], ["mergeQueue"]].map((queryKey) =>
          qc.invalidateQueries({ queryKey }),
        ),
      );
    },
  });
}
