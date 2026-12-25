import { memo, type ReactNode } from "react";
import { repositoryName } from "../../../components/RunTarget";
import type { RunView } from "../../../protocol/generated";
import { CopyValue } from "../CopyValue";
import { useRunScreen } from "../runScreen";
import { Paths } from "./Receipt";

/** Where the run works, what it may touch, and who may control it. */
export const Details = memo(function Details({ run }: { run: RunView }) {
  const { live } = useRunScreen();
  const { target } = run;
  const controls = live.model.role !== "viewer";
  const decides = run.decisions.some(({ open, can_resolve: can }) => open && can !== false);
  const facts: readonly (readonly [string, ReactNode])[] = [
    ["Project", target?.project_id ?? run.project],
    ["Workspace", target?.workspace],
    [
      "Repository",
      target ? (
        <span key="repository" title={target.repository_id}>
          {repositoryName(target)}
        </span>
      ) : null,
    ],
    ["Work item", target?.work_item],
    ["Workflow", run.workflow],
    ["Branch", run.branch ? <code key="branch">{run.branch}</code> : null],
    ["Base", <code key="base">{run.base_sha}</code>],
    ["Commit", <code key="head">{run.head_commit}</code>],
    ["Run", <code key="run">{run.id}</code>],
    ["Revision", run.revision],
    ["Control", controls ? "You can control this run" : "You can read this run"],
    [
      "Decisions",
      decides ? "You can answer the ones that wait" : "An approver of the project signs them",
    ],
    ["Reads", readsSay(target)],
    ["Writes", writesSay(target)],
  ];
  return (
    <>
      <dl className="run-facts">
        {facts.map(([name, value]) =>
          value == null || value === "" ? null : (
            <div key={name}>
              <dt>{name}</dt>
              <dd>{value}</dd>
            </div>
          ),
        )}
      </dl>
      <div className="run-acts">
        <CopyValue label="Copy run id" value={run.id} />
      </div>
      <Paths title="Protected paths" paths={target?.protected_paths} />
      <Paths title="Delivery conditions" paths={target?.delivery_conditions} />
      <Paths title="Paths it audited" paths={target?.changed_paths} />
      <Paths title="Attempts it rejected" paths={target?.rejected_paths} />
    </>
  );
});

type Target = RunView["target"];

function readsSay(target: Target): string {
  if (!target) return "";
  const { read_paths: paths = [], knowledge_sources: knowledge = [], read_mode: mode } = target;
  const parts = [...paths, ...(knowledge.length > 0 ? [`knowledge: ${knowledge.join(", ")}`] : [])];
  const says = parts.join(", ") || (mode ? "The repository" : "");
  return mode ? `${says} (${mode})` : says;
}

function writesSay(target: Target): string {
  if (!target) return "";
  const { writable_paths: paths, dynamic_scope: dynamic } = target;
  if (paths.length === 0) return dynamic ? "Chosen as it runs" : "Nothing";
  return `${paths.join(", ")}${dynamic ? ", and paths chosen as it runs" : ""}`;
}
