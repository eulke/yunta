import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { createContext, type RefCallback, useEffect } from "react";
import { createPortal } from "react-dom";
import { Button } from "../../components/ui";

/** A start a person left to settle, somewhere else, what stops it. Its draft waits as it was. */
export interface PausedSetup {
  readonly workflow: string | null;
  /** The id of the stopped run it corrects. */
  readonly corrects: string | null;
}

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
  const navigate = useNavigate();
  const key = setupKey(actor, project, workspace);
  const { data } = useQuery<PausedSetup | null>({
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
  if (!data) return null;
  const { workflow, corrects } = data;
  const discard = async () => {
    client.setQueryData(key, null);
    // Loaded already by the screen the setup was paused on, and no part of the first page.
    const { draftsOf } = await import("../new-run/drafts");
    draftsOf(client, actor).discard({ project, workspace }, corrects);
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
        Setup paused · {workflow || "Choose a workflow"}
      </span>
      {editing ? (
        <span className="text-tone-warning-fg" role="status">
          {target
            ? "Save or discard edits to continue."
            : "Save or discard your settings changes before continuing."}
        </span>
      ) : null}
      <Button
        size="sm"
        variant="secondary"
        disabled={editing}
        onClick={() => void navigate({ to: "/new", search: corrects ? { corrects } : {} })}
      >
        Recheck and continue
      </Button>
      <Button size="sm" variant="ghost" onClick={() => void discard()}>
        Discard setup
      </Button>
    </aside>
  );
  return target ? createPortal(banner, target) : banner;
}
