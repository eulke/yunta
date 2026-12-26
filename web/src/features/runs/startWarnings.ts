import { type QueryClient, useQuery } from "@tanstack/react-query";

const keyOf = (runId: string) => ["startWarnings", runId] as const;

/**
 * Keeps what the start of a run warned of and nobody has read yet, for the page of that run. No
 * other answer of the daemon carries it, so nothing reads it again.
 */
export function keepStartWarnings(
  queries: QueryClient,
  runId: string,
  warnings: readonly string[],
): void {
  if (warnings.length > 0) queries.setQueryData(keyOf(runId), warnings);
}

export function useStartWarnings(runId: string): readonly string[] {
  const { data } = useQuery<readonly string[]>({
    queryKey: keyOf(runId),
    enabled: false,
    queryFn: async () => [],
    gcTime: Infinity,
  });
  return data ?? [];
}
