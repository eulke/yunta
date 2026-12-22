import { useQuery, useQueryClient } from "@tanstack/react-query";
import { lazy, Suspense, useState } from "react";
import { Button } from "../../components/ui";
import type { RunView } from "../../protocol/generated";
import { queryKeys } from "../../protocol/queries";
import { requestFor, type StartDraft } from "./startRunForm";

const StartRunDialog = lazy(async () => ({
  default: (await import("./StartRunDialog")).StartRunDialog,
}));

export type SetupDraft = {
  workflow: string;
  draft: StartDraft;
  askAlways: boolean;
  correction: RunView | undefined;
  optional: Record<string, boolean>;
};
export function setupKey(actor: string | undefined, project: string | null | undefined) {
  return ["pendingRunSetup", actor, project ?? null] as const;
}

export function SetupReturn({ actor, project }: { actor: string; project: string | null }) {
  const client = useQueryClient();
  const key = setupKey(actor, project);
  const { data } = useQuery<SetupDraft | null>({
    queryKey: key,
    enabled: false,
    queryFn: async () => null,
    gcTime: Infinity,
  });
  const [open, setOpen] = useState(false);
  if (!data) return null;
  const resume = () => {
    void client.invalidateQueries({
      queryKey: queryKeys.preflight(
        requestFor(data.draft, data.workflow, data.correction?.project ?? project),
      ),
      refetchType: "none",
    });
    setOpen(true);
  };
  return (
    <aside
      aria-label="Pending workflow setup"
      className="flex flex-wrap items-center justify-center gap-2 border-b border-border-subtle bg-surface-raised px-3 py-2 text-label"
    >
      <span className="[overflow-wrap:anywhere]">
        Setup paused · {data.workflow || "Choose a workflow"}
      </span>
      <Button size="sm" variant="secondary" onClick={resume}>
        Recheck and continue
      </Button>
      <Button size="sm" variant="ghost" onClick={() => client.setQueryData(key, null)}>
        Discard setup
      </Button>
      {open ? (
        <Suspense fallback={<span role="status">Rechecking…</span>}>
          <StartRunDialog
            open
            onOpenChange={setOpen}
            resume={data}
            {...(data.correction ? { correction: data.correction } : {})}
          />
        </Suspense>
      ) : null}
    </aside>
  );
}
