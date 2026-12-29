import { GitBranch, GitFork, Layers } from "lucide-react";
import { counted } from "../lib/words";
import type { RunView } from "../protocol/generated";

type RunTargetDetails = NonNullable<RunView["target"]>;

function formatReadContext(target: RunTargetDetails): string | null {
  const parts: string[] = [];
  const readPaths = target.read_paths ?? [];
  const knowledge = target.knowledge_sources ?? [];
  if (readPaths.length) {
    parts.push(readPaths.join(", "));
  }
  if (knowledge.length) {
    parts.push(`knowledge: ${knowledge.join(", ")}`);
  }
  if (!parts.length && !target.read_mode) {
    return null;
  }
  if (!parts.length && target.read_mode) {
    return `repository (${target.read_mode})`;
  }
  return target.read_mode ? `${parts.join(" · ")} (${target.read_mode})` : parts.join(" · ");
}

/** What people call the repository a run works in: its address, or part of its id when it has none. */
export function repositoryName(target: RunTargetDetails): string {
  return (
    target.repository || `Local · ${target.repository_id.replace(/^sha256:/, "").slice(0, 12)}`
  );
}

export function RunTarget({
  target,
  project,
  branch,
  compact = false,
}: Pick<RunView, "target" | "project" | "branch"> & { compact?: boolean }) {
  const details = target;
  const projectId = details?.project_id ?? project;
  if (!projectId && !branch && !details) return null;
  const writable = details?.writable_paths ?? [];
  const protectedPaths = details?.protected_paths ?? [];
  const delivery = details?.delivery_conditions ?? [];
  const changed = details?.changed_paths ?? [];
  const rejected = details?.rejected_paths ?? [];
  const readContext = details ? formatReadContext(details) : null;

  return (
    <div
      className={`space-y-1 text-caption text-ink-muted ${compact ? "" : "border-l-2 border-border-default pl-3 py-1"}`}
    >
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
        {details?.workspace ? (
          <span className="inline-flex items-center gap-1">
            <Layers aria-hidden className="h-3.5 w-3.5 shrink-0" />
            <span className="sr-only">Workspace</span>
            <span className="break-all">{details.workspace}</span>
          </span>
        ) : null}
        {projectId ? (
          <span>
            Project <strong className="font-medium text-ink-primary break-all">{projectId}</strong>
          </span>
        ) : null}
        {details ? (
          <span className="inline-flex items-center gap-1">
            <GitFork aria-hidden className="h-3.5 w-3.5 shrink-0" />
            <span className="sr-only">Repository</span>
            <span className="break-all font-mono" title={details.repository_id}>
              {repositoryName(details)}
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
        {!compact && details?.work_item ? (
          <span>
            Work item <span className="font-mono break-all">{details.work_item}</span>
          </span>
        ) : null}
      </div>
      {details ? (
        compact ? (
          <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1">
            <span>
              Writable paths{" "}
              <span className="font-mono break-all text-ink-body">
                {writable.length
                  ? writable.slice(0, 2).join(", ")
                  : details.dynamic_scope
                    ? "Selected at runtime"
                    : "Read only"}
                {writable.length && details.dynamic_scope ? " + runtime paths" : null}
                {writable.length > 2 ? ` +${writable.length - 2}` : null}
              </span>
            </span>
            {protectedPaths.length ? <span>{protectedPaths.length} protected</span> : null}
            {delivery.length ? (
              <span>{counted(delivery.length, "delivery check", "delivery checks")}</span>
            ) : null}
            {changed.length ? (
              <span title="Observed by tree audits; not guaranteed delivered">
                {changed.length} audited
              </span>
            ) : null}
            {rejected.length ? (
              <span className="text-tone-warning-fg">{rejected.length} rejected</span>
            ) : null}
          </div>
        ) : (
          <div className="space-y-1">
            {readContext ? (
              <div>
                Read context{" "}
                <span className="font-mono break-all text-ink-body">{readContext}</span>
              </div>
            ) : null}
            <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1">
              <span>
                Writable paths{" "}
                <span className="font-mono break-all text-ink-body">
                  {writable.length
                    ? writable.join(", ")
                    : details.dynamic_scope
                      ? "Selected at runtime"
                      : "Read only"}
                  {writable.length && details.dynamic_scope ? " + runtime paths" : null}
                </span>
              </span>
              {protectedPaths.length ? (
                protectedPaths.length <= 4 ? (
                  <span>
                    Protected{" "}
                    <span className="font-mono break-all text-ink-body">
                      {protectedPaths.join(", ")}
                    </span>
                  </span>
                ) : (
                  <details className="min-w-0">
                    <summary className="cursor-pointer text-ink-body">
                      Protected paths ({protectedPaths.length})
                    </summary>
                    <ul className="mt-1 max-h-40 space-y-1 overflow-auto font-mono">
                      {protectedPaths.map((path) => (
                        <li className="break-all" key={path}>
                          {path}
                        </li>
                      ))}
                    </ul>
                  </details>
                )
              ) : null}
            </div>
            {delivery.length ? (
              <div>
                Delivery conditions{" "}
                <span className="font-mono break-all text-ink-body">{delivery.join(", ")}</span>
              </div>
            ) : null}
            {changed.length || rejected.length ? (
              <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1">
                {changed.length ? (
                  <details className="min-w-0">
                    <summary className="cursor-pointer text-ink-body">
                      Audited paths ({changed.length})
                    </summary>
                    <p className="mt-1 text-ink-muted">
                      Observed during tree audits; delivery is confirmed separately by the run
                      outcome and receipt.
                    </p>
                    <ul className="mt-1 max-h-48 space-y-1 overflow-auto font-mono">
                      {changed.map((path) => (
                        <li className="break-all" key={path}>
                          {path}
                        </li>
                      ))}
                    </ul>
                  </details>
                ) : null}
                {rejected.length ? (
                  <details className="min-w-0">
                    <summary className="cursor-pointer text-tone-warning-fg">
                      Rejected attempts ({rejected.length})
                    </summary>
                    <ul className="mt-1 max-h-40 space-y-1 overflow-auto font-mono text-tone-warning-fg">
                      {rejected.map((path) => (
                        <li className="break-all" key={path}>
                          {path}
                        </li>
                      ))}
                    </ul>
                  </details>
                ) : null}
              </div>
            ) : null}
          </div>
        )
      ) : null}
    </div>
  );
}
