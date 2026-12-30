import { useMutation, useQuery } from "@tanstack/react-query";
import { useState } from "react";
import { presentInline } from "../../lib/presentError";
import { hasMinimumRole, YuntaRpcError, yuntaClient } from "../../protocol/client";
import type { RunView, WorkflowPlace } from "../../protocol/generated";
import {
  runDestination,
  useMaintenanceState,
  useWorkflowMutations,
  useWorkflows,
  useWorkspaceAccess,
} from "../../protocol/queries";
import { EXAMPLE_RUN, workflowExample, workflowNameError } from "../workflowBuilder";
import { type WorkflowDraft, workflowDraft } from "./workflowDraft";

type Source = Extract<WorkflowDraft, { source: string }>;
type Save = { run: RunView; draft: Source; name: string };

const reader: Parameters<typeof workflowDraft>[1] = {
  events: (params) => yuntaClient.call("run.events", params),
  verify: (params) => yuntaClient.call("run.verify", params),
};

function destination(run: RunView) {
  const { activeProject, activeWorkspace } = runDestination(run);
  const project = activeProject === "default" ? null : activeProject;
  const place: WorkflowPlace = project ? { kind: "other_project", project } : { kind: "project" };
  return { project, workspace: activeWorkspace, place };
}

async function readDraft(run: RunView) {
  const draft = await workflowDraft(run, reader);
  if (!("source" in draft)) return draft;
  const check = await yuntaClient.call("workflow.check", {
    project: destination(run).project,
    source: draft.source,
  });
  return { ...draft, check };
}

async function readExample(run: RunView) {
  const { items } = await reader.events({ run_id: run.id, limit: 1 });
  const created = items[0];
  if (created?.run !== run.id || created.body.kind !== "run_created") return null;
  const id = created.body.inputs?.[EXAMPLE_RUN];
  if (!id || id === run.id) return null;
  const earlier = await yuntaClient.call("run.get", { run_id: id });
  const here = destination(run);
  const there = destination(earlier);
  if (
    earlier.id !== id ||
    earlier.status !== "finished" ||
    here.project !== there.project ||
    here.workspace !== there.workspace
  )
    return null;
  return workflowExample(earlier);
}

export function useWorkflowDraft(run: RunView) {
  const { project, workspace, place } = destination(run);
  const { workspaceReady, initQuery } = useMaintenanceState();
  const access = useWorkspaceAccess(workspaceReady, { run });
  const canSave =
    workspaceReady && !access.isLoading && access.canStart && hasMinimumRole(access.role, "runner");
  const review = run.decisions.find((d) => d.open && d.kind === "gate" && d.node === "review");
  const ready = (run.status === "waiting" && !!review) || run.status === "finished";
  const query = useQuery({
    queryKey: ["workflowDraft", initQuery.data?.actor_id, run.id, run.revision],
    queryFn: () => readDraft(run),
    enabled: workspaceReady && ready,
    retry: false,
    gcTime: 0,
  });
  const result = ready && !query.isError ? query.data : null;
  const draft = result && "source" in result ? result : null;
  const example = useQuery({
    queryKey: ["workflowExample", initQuery.data?.actor_id, run.id],
    queryFn: () => readExample(run),
    enabled: !!draft && workspaceReady,
    retry: false,
    staleTime: Infinity,
    gcTime: 0,
  });
  const catalog = useWorkflows(canSave && ready, project);
  const [name, setName] = useState("");
  const cleaned = name.trim();
  const taken = catalog.data?.items.some(
    (item) =>
      item.name === cleaned &&
      (item.place.kind === "project" ||
        (item.place.kind === "other_project" && item.place.project === project)),
  );
  const { saveWorkflow } = useWorkflowMutations();
  const save = useMutation({
    retry: false,
    mutationFn: async ({ run: completed, draft: shown, name }: Save) => {
      const target = destination(completed);
      if (completed.id !== run.id || project !== target.project || workspace !== target.workspace) {
        throw new Error("The run or its project changed. Review the draft again.");
      }
      const verified = await workflowDraft(
        completed,
        reader,
        shown.kind === "review" ? shown : undefined,
      );
      if (
        verified.kind !== "verified" ||
        verified.source !== shown.source ||
        (shown.kind === "verified" && shown.digest !== verified.digest)
      ) {
        throw new Error(
          "The receipt does not match this draft. Review the finished run before saving.",
        );
      }
      const { source } = verified;
      const check = await yuntaClient.call("workflow.check", { project, source });
      if (!check.ok) {
        const issue = check.diagnostics[0];
        throw new Error(
          issue ? [issue.message, issue.fix].join(" ") : "The draft fails the project check.",
        );
      }
      return saveWorkflow.mutateAsync({ name, place, source, expected: { kind: "absent" } });
    },
  });
  const conflict = save.error instanceof YuntaRpcError && save.error.rule === "already_exists";
  const nameError = workflowNameError(
    cleaned,
    !!taken || (conflict && save.variables?.name === cleaned),
  );
  const error =
    save.error && !conflict
      ? save.error instanceof YuntaRpcError
        ? presentInline(save.error)
        : save.error.message
      : null;
  const problems =
    draft && !draft.check.ok
      ? draft.check.diagnostics.map(({ line, column, message, fix }) => {
          const at = line ? `Line ${line}${column ? `, column ${column}` : ""}. ` : "";
          return `${at}${message}${fix ? `\n${fix}` : ""}`;
        })
      : [];
  const fixNote =
    draft?.kind === "review" && !query.isFetching && problems[0]
      ? `Fix the draft and keep my choices. Yunta found this error.\n\n${problems[0]}`
      : null;
  const blocked = !ready
    ? null
    : query.isFetching
      ? "Checking the draft…"
      : !draft
        ? "Wait for a verified draft or request changes."
        : !draft.check.ok
          ? "The draft needs a fix before you can accept it."
          : null;
  const maySubmit =
    canSave && !!draft && !blocked && !!cleaned && !nameError && !save.isPending && !save.isSuccess;
  return {
    run,
    project,
    workspace,
    review,
    ready,
    query,
    draft,
    problems,
    fixNote,
    accepted: draft?.kind === "verified",
    example: example.data,
    blocked,
    canSave,
    remote: initQuery.data?.capabilities.includes("remote"),
    name,
    setName,
    nameError,
    error,
    maySubmit,
    saving: save.isPending,
    saved: save.data,
    submit: (completed: RunView) => {
      if (maySubmit) save.mutate({ run: completed, name: cleaned, draft });
    },
  };
}
