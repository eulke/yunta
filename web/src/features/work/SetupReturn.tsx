import { useQuery, useQueryClient } from "@tanstack/react-query";
import { createContext, lazy, type RefCallback, Suspense, useEffect, useState } from "react";
import { createPortal } from "react-dom";
import { Button } from "../../components/ui";
import type { RunRequest, RunView } from "../../protocol/generated";
import { queryKeys, runDestination } from "../../protocol/queries";
import { requestFor, type StartDraft } from "./startRunForm";

const StartRunDialog = lazy(async () => ({
  default: (await import("./StartRunDialog")).StartRunDialog,
}));

export type SetupDraft = {
  workflow: string;
  draft: StartDraft;
  runners?: RunRequest["runners"];
  askAlways: boolean;
  correction: RunView | undefined;
  optional: Record<string, boolean>;
};
export function setupKey(
  actor: string | undefined,
  project: string | null | undefined,
  workspace: string | null = null,
) {
  return ["pendingRunSetup", actor, workspace, project ?? null] as const;
}

const settingsDraftKey = ["activeSettingsDraft"] as const;
export const SetupReturnTarget = createContext<RefCallback<HTMLDivElement> | null>(null);
export function usePendingSettingsGuard(dirty: boolean) {
  const client = useQueryClient();
  useEffect(() => {
    if (!dirty) return;
    client.setQueryData(settingsDraftKey, true);
    return () => {
      client.setQueryData(settingsDraftKey, false);
    };
  }, [dirty, client]);
}

export function SetupReturn({
  actor,
  project,
  workspace = null,
  target,
}: {
  actor: string;
  project: string | null;
  workspace?: string | null;
  target?: HTMLDivElement | null;
}) {
  const client = useQueryClient();
  const key = setupKey(actor, project, workspace);
  const { data } = useQuery<SetupDraft | null>({
    queryKey: key,
    enabled: false,
    queryFn: async () => null,
    gcTime: Infinity,
  });
  const { data: editing } = useQuery({
    queryKey: settingsDraftKey,
    enabled: false,
    queryFn: async () => false,
  });
  const [open, setOpen] = useState(false);
  if (!data) return null;
  const resume = () => {
    const destination = data.correction
      ? runDestination(data.correction)
      : { activeProject: project, activeWorkspace: workspace };
    void client.invalidateQueries({
      queryKey: queryKeys.preflight(
        requestFor(
          data.draft,
          data.workflow,
          destination.activeProject,
          destination.activeWorkspace,
          data.runners,
        ),
      ),
      refetchType: "none",
    });
    setOpen(true);
  };
  const banner = (
    <aside
      aria-label="Pending workflow setup"
      className={
        target
          ? "flex flex-wrap items-center gap-x-2 text-caption [&_button]:max-sm:px-1.5"
          : "flex flex-wrap items-center justify-center gap-2 border-b border-border-subtle bg-surface-raised px-3 py-2 text-label"
      }
    >
      <span className={target ? "max-w-full truncate font-medium" : "[overflow-wrap:anywhere]"}>
        Setup paused · {data.workflow || "Choose a workflow"}
      </span>
      {editing ? (
        <span className="text-tone-warning-fg" role="status">
          {target
            ? "Save or discard edits to continue."
            : "Save or discard your settings changes before continuing."}
        </span>
      ) : null}
      <Button size="sm" variant="secondary" disabled={editing} onClick={resume}>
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
  return target ? createPortal(banner, target) : banner;
}
