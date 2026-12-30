import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import {
  ArrowLeft,
  ArrowRight,
  ChevronRight,
  CircleCheck,
  History,
  MessageSquare,
  Workflow,
} from "lucide-react";
import { useEffect, useRef, useState } from "react";
import ox from "../../brand/buey.svg?no-inline";
import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { Button } from "../../components/ui";
import { counted } from "../../lib/words";
import { hasMinimumRole, yuntaClient } from "../../protocol/client";
import type { RunRequest, RunView } from "../../protocol/generated";
import {
  queryKeys,
  runDestination,
  useAdminMutations,
  useProject,
  useRuns,
  useWorkspaces,
} from "../../protocol/queries";
import { latest } from "../../protocol/toldRuns";
import { EXAMPLE_RUN, WORKFLOW_BUILDER, workflowExample } from "../workflowBuilder";
import type { useWorkflowCatalog } from "./workflowCatalog";
import "./workflow-creation.css";

export type Creation = "task" | "choose-run" | { run: string };
type Catalog = ReturnType<typeof useWorkflowCatalog>;

function example(run: RunView) {
  const { id, workflow, steps, choices } = workflowExample(run);
  const visited = steps.map(({ path, visits }) =>
    visits > 1 ? `${path} (${counted(visits, "visit", "visits")})` : path,
  );
  const answers = choices.map(({ node, option }) => `${node} → ${option}`);
  return [
    `Build a reusable workflow from ${workflow} (run ${id}).`,
    `Visited steps · ${visited.join(", ") || "None recorded"}`,
    `Choices · ${answers.join(", ") || "None recorded"}`,
  ].join("\n");
}

function FinishedRuns({
  choices,
  onSelect,
}: {
  choices: RunView[];
  onSelect: (id: string) => void;
}) {
  if (!choices.length) {
    return (
      <p role="status">No finished runs in this project. Describe a task to start a workflow.</p>
    );
  }
  return (
    <>
      <p>Choose a run to review its steps and decisions.</p>
      <ul className="creation-runs">
        {choices.map((run) => (
          <li key={run.id}>
            <button type="button" onClick={() => onSelect(run.id)}>
              <CircleCheck size={18} className="text-tone-success-fg" />
              <span>
                <strong>{run.workflow}</strong>
                <small>{run.id}</small>
              </span>
              <ChevronRight size={16} />
            </button>
          </li>
        ))}
      </ul>
    </>
  );
}

function InstallBuilder({ catalog }: { catalog: Catalog }) {
  const { addPack } = useAdminMutations();
  const { role, activeProject } = catalog.access;
  const admin = hasMinimumRole(role, "admin");
  const workspaces = useWorkspaces(admin);
  const canInstall = admin && workspaces.isSuccess && workspaces.data.can_manage;
  return (
    <>
      <p>This project needs the Workflow Builder pack for guided runs.</p>
      {canInstall && (
        <Button
          variant="primary"
          size="sm"
          className="self-start"
          disabled={addPack.isPending || (addPack.isSuccess && catalog.workflowsQuery.isFetching)}
          onClick={() =>
            addPack.mutate({
              source: "workflow-builder",
              global: false,
              ...(activeProject ? { project: activeProject } : {}),
            })
          }
        >
          {addPack.isPending ? "Installing…" : "Install Workflow Builder"}
        </Button>
      )}
      {addPack.isError && <ErrorBanner error={addPack.error} />}
      {((!canInstall && !workspaces.isLoading) || addPack.isError) && (
        <p>
          Ask an administrator to run <code>yunta pack add workflow-builder</code> in the project.
        </p>
      )}
    </>
  );
}

export function WorkflowCreation({
  catalog,
  source,
  onChange,
  onScratch,
  onClose,
}: {
  catalog: Catalog;
  source: Creation;
  onChange: (source: Creation) => void;
  onScratch: () => void;
  onClose: () => void;
}) {
  const navigate = useNavigate();
  const queries = useQueryClient();
  const heading = useRef<HTMLHeadingElement>(null);
  const field = useRef<HTMLTextAreaElement>(null);
  const [task, setTask] = useState("");
  const [intent, setIntent] = useState("");
  const { activeProject, activeWorkspace } = catalog.access;
  const builder = catalog.items.find(({ name }) => name === WORKFLOW_BUILDER);
  const installed = Boolean(builder);
  const picking = source !== "task";
  const project = useProject(null, picking && !activeProject);
  const projectName = activeProject ?? project.data?.name;
  const runs = useRuns(true, picking && !!projectName, projectName, activeWorkspace);
  const choices =
    picking && runs.data
      ? runs.data.items.filter((run) => {
          const destination = runDestination(run);
          return (
            run.status === "finished" &&
            (destination.activeProject ?? "default") === projectName &&
            destination.activeWorkspace === activeWorkspace
          );
        })
      : [];
  const selected =
    typeof source === "object" ? choices.find((run) => run.id === source.run) : undefined;
  const context = selected ? example(selected) : "";
  const request = selected ? [context, intent.trim()].filter(Boolean).join("\n\n") : task.trim();
  const previous = useRef<{ request: string; key: string } | null>(null);
  const start = useMutation({
    mutationFn: async (request: string) => {
      const params: RunRequest = {
        workflow: WORKFLOW_BUILDER,
        request,
        ...(selected && builder?.inputs?.some(({ name }) => name === EXAMPLE_RUN)
          ? { inputs: { [EXAMPLE_RUN]: selected.id } }
          : {}),
        ...(activeProject ? { project: activeProject } : {}),
        ...(activeWorkspace ? { workspace: activeWorkspace } : {}),
      };
      const [report, { liveRunsOf }] = await Promise.all([
        yuntaClient.call("run.preflight", { ...params, mode: "readiness" }),
        import("../runs/liveRuns"),
      ]);
      if (!report.ok) {
        throw new Error(
          report.issues.map(({ message, fix }) => `${message} ${fix}`).join(" ") ||
            "Check the project settings and retry.",
        );
      }
      const actor = catalog.initQuery.data?.actor_id;
      if (!field.current || !actor) return;
      const sent = JSON.stringify(params);
      if (previous.current?.request !== sent) {
        previous.current = {
          request: sent,
          key: crypto.getRandomValues(new Uint32Array(4)).join("-"),
        };
      }
      const windows = liveRunsOf(queries, actor);
      const { warnings = [], ...run } = await yuntaClient.call("run.start", {
        ...params,
        idempotency_key: previous.current.key,
        return_after_commit: true,
      });
      windows.began(run.id, warnings);
      queries.setQueryData<RunView>(queryKeys.run(run.id), (held) => latest(run, held));
      void queries.invalidateQueries({ queryKey: ["runs"] });
      return run.id;
    },
  });
  const launch = () => {
    if (!request || start.isPending) return;
    start.mutate(request, {
      onSuccess: (runId) => {
        if (runId) void navigate({ to: "/runs/$runId", params: { runId } });
      },
    });
  };
  useEffect(() => {
    if (installed && (source === "task" || selected)) field.current?.focus();
    else heading.current?.focus();
  }, [source, selected, installed]);

  const unread = !activeProject && project.isError ? project : runs.isError ? runs : null;
  return (
    <section
      className="workflow-creation"
      aria-label="New workflow"
      onKeyDown={(event) => {
        if (event.key === "Escape" && !event.nativeEvent.isComposing) onClose();
      }}
    >
      <div className="creation-main">
        {picking && (
          <Button
            variant="ghost"
            size="sm"
            className="self-start"
            disabled={start.isPending}
            aria-label="Back to new workflow"
            onClick={() => onChange("task")}
          >
            <ArrowLeft size={14} /> New workflow
          </Button>
        )}
        <h2 ref={heading} tabIndex={-1}>
          {!picking && <img src={ox} alt="" width={24} height={24} />}
          {picking ? "Build from a run" : "Create with Workflow Builder"}
        </h2>
        {picking && unread ? (
          <ErrorBanner error={unread.error} onRetry={() => void unread.refetch()} />
        ) : picking && (!projectName || runs.isLoading) ? (
          <LoadingSkeleton rows={2} label="Loading finished runs" />
        ) : picking && !selected ? (
          <>
            {typeof source === "object" && (
              <p role="alert">This run is unavailable or unfinished in this project.</p>
            )}
            <FinishedRuns
              choices={choices}
              onSelect={(run) => {
                setIntent("");
                onChange({ run });
              }}
            />
          </>
        ) : (
          <>
            {selected ? (
              <>
                <p>Only the steps and choices below go to the builder with your instructions.</p>
                <output aria-label="What the builder sees" className="whitespace-pre-wrap">
                  {context}
                </output>
                <Button
                  size="sm"
                  variant="ghost"
                  className="self-start"
                  disabled={start.isPending}
                  onClick={() => onChange("choose-run")}
                >
                  Choose another run
                </Button>
              </>
            ) : (
              <p>Describe a task you repeat. We can map it out together.</p>
            )}
            {installed ? (
              <form
                className="creation-editor"
                onSubmit={(event) => {
                  event.preventDefault();
                  launch();
                }}
              >
                <textarea
                  ref={field}
                  rows={2}
                  aria-label={
                    selected ? "What should change? (optional)" : "What task do you repeat?"
                  }
                  placeholder={
                    selected
                      ? "What should change? (optional)"
                      : "Run the project tests and let me decide if we need another check."
                  }
                  value={selected ? intent : task}
                  onChange={(event) => (selected ? setIntent : setTask)(event.target.value)}
                  readOnly={start.isPending}
                />
                <div className="studio-catalog-row">
                  <span className="inline-flex items-center gap-1.5 text-caption text-ink-muted">
                    <MessageSquare size={14} /> {selected ? "Run example" : "Your task"}
                  </span>
                  <Button
                    type="submit"
                    variant="primary"
                    size="sm"
                    disabled={!request || start.isPending}
                  >
                    {start.isPending ? "Starting…" : "Start guided run"} <ArrowRight size={15} />
                  </Button>
                </div>
              </form>
            ) : (
              <InstallBuilder catalog={catalog} />
            )}
            {start.isError && start.variables === request && (
              <ErrorBanner error={start.error} onRetry={launch} />
            )}
          </>
        )}
      </div>
      {!picking && (
        <div className="creation-options">
          <button
            type="button"
            aria-label="Build from a run"
            disabled={start.isPending}
            onClick={() => onChange("choose-run")}
          >
            <History size={20} />
            <span>
              <strong>Build from a run</strong>
              <small>Reuse decisions from a past run.</small>
            </span>
            <ChevronRight size={16} />
          </button>
          <button
            type="button"
            aria-label="Start from scratch"
            disabled={start.isPending}
            onClick={onScratch}
          >
            <Workflow size={20} />
            <span>
              <strong>Start from scratch</strong>
              <small>Open a blank workflow in Studio.</small>
            </span>
            <ChevronRight size={16} />
          </button>
        </div>
      )}
    </section>
  );
}
