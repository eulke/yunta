import { GitBranch, GitFork, Layers } from "lucide-react";
import type { RunView } from "../protocol/generated";

export function RunTarget({
  target,
  project,
  branch,
  compact = false,
}: Pick<RunView, "target" | "project" | "branch"> & { compact?: boolean }) {
  const projectId = target?.project_id ?? project;
  if (!projectId && !branch && !target) return null;
  const writable = target?.writable_paths ?? [];
  const changed = target?.changed_paths ?? [];

  return (
    <div
      className={`space-y-1 text-caption text-ink-muted ${compact ? "" : "border-l-2 border-border-default pl-3 py-1"}`}
    >
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
        {target?.workspace ? (
          <span className="inline-flex items-center gap-1">
            <Layers aria-hidden className="h-3.5 w-3.5 shrink-0" />
            <span className="sr-only">Workspace</span>
            <span className="break-all">{target.workspace}</span>
          </span>
        ) : null}
        {projectId ? (
          <span>
            Project <strong className="font-medium text-ink-primary break-all">{projectId}</strong>
          </span>
        ) : null}
        {target ? (
          <span className="inline-flex items-center gap-1">
            <GitFork aria-hidden className="h-3.5 w-3.5 shrink-0" />
            <span className="sr-only">Repository</span>
            <span className="break-all font-mono" title={target.repository_id}>
              {target.repository ||
                `Local · ${target.repository_id.replace(/^sha256:/, "").slice(0, 12)}`}
            </span>
          </span>
        ) : null}
        {branch ? (
          <span className="inline-flex items-center gap-1">
            <GitBranch aria-hidden className="h-3.5 w-3.5 shrink-0" />
            <span className="sr-only">Branch</span>
            <span className="break-all font-mono">{branch}</span>
          </span>
        ) : null}
        {!compact && target?.work_item ? (
          <span>
            Work item <span className="font-mono break-all">{target.work_item}</span>
          </span>
        ) : null}
      </div>
      {target ? (
        <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1">
          <span>
            Writable paths{" "}
            <span className="font-mono break-all text-ink-body">
              {writable.length
                ? (compact ? writable.slice(0, 2) : writable).join(", ")
                : target.dynamic_scope
                  ? "Selected at runtime"
                  : "None declared"}
              {writable.length && target.dynamic_scope ? " + runtime paths" : null}
              {compact && writable.length > 2 ? ` +${writable.length - 2}` : null}
            </span>
          </span>
          {changed.length ? (
            compact ? (
              <span>{changed.length} changed</span>
            ) : (
              <details className="min-w-0">
                <summary className="cursor-pointer text-ink-body">
                  Changed paths ({changed.length})
                </summary>
                <ul className="mt-1 max-h-48 space-y-1 overflow-auto font-mono">
                  {changed.map((path) => (
                    <li className="break-all" key={path}>
                      {path}
                    </li>
                  ))}
                </ul>
              </details>
            )
          ) : null}
        </div>
      ) : null}
    </div>
  );
}
