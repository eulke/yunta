import { stepStands } from "../features/runs/runView";
import type { RunView } from "../protocol/generated";
import { Sign } from "./count/Sign";
import { Visits } from "./count/Visits";

/** Show the part of the actual route around a decision. The map holds the full graph. */
export function RunStages({ run, node }: { run: RunView; node: string }) {
  const walk = run.route?.nodes.filter((step) => step.in_walk || step.path === node) ?? [];
  const current = walk.findIndex((step) => step.path === node);
  if (current < 0 || walk.length < 2) return null;
  const start = Math.max(0, Math.min(current - 1, walk.length - 4));
  const steps = walk.slice(start, start + 4);
  return (
    <ol
      aria-label="Workflow progress"
      className="flex flex-wrap items-center gap-x-1.5 gap-y-2 text-caption text-ink-muted"
    >
      {start > 0 && <li>+{start}</li>}
      {steps.map((step, i) => {
        const active = step.path === node;
        const { mark, word } = stepStands(run, step.path, step.standing);
        return (
          <li
            key={step.path}
            aria-current={active ? "step" : undefined}
            className="flex min-w-0 max-w-full items-center gap-1.5"
          >
            {i > 0 && (
              <span aria-hidden="true" className="w-2 sm:w-5 border-t border-border-default" />
            )}
            <span
              className={`inline-flex min-w-0 items-center gap-1.5 py-1 ${active ? "rounded-sm px-1.5 font-medium" : ""}`}
              data-ground={active}
              data-mark={mark}
              data-toned="true"
              title={`${step.path} · ${word}`}
            >
              <Sign of={mark} plain />
              <span className="truncate capitalize">{step.path.replaceAll("_", " ")}</span>
              <span className="sr-only">, {word}</span>
            </span>
            <Visits sign={step.sign} />
          </li>
        );
      })}
      {walk.length > start + steps.length && <li>+{walk.length - start - steps.length}</li>}
    </ol>
  );
}
