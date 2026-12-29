import { useQuery } from "@tanstack/react-query";
import { loadDomainWasm } from "../../lib/domainWasm";
import type { ProtocolError } from "../../protocol/generated";

const unavailable: ProtocolError = {
  code: "unavailable",
  rule: "workflow_engine_unavailable",
  problem: "Workflow engine unavailable.",
  fix: "Your YAML is still available. Retry to load the workflow map.",
};

export function useStudioEngine() {
  const { data, isError, refetch } = useQuery({
    queryKey: ["studio-engine"],
    queryFn: loadDomainWasm,
    staleTime: Infinity,
    networkMode: "always",
    retry: false,
  });
  return { data, error: isError ? unavailable : null, refetch };
}
