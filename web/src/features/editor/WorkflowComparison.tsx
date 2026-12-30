import { ChevronDown, History } from "lucide-react";
import type { WasmWorkflowGraph } from "../../lib/domainWasm";
import { shortRunId } from "../../lib/format";
import { RunLink } from "../runs/thread/RunLink";
import type { WorkflowExample } from "../workflowBuilder";
import { times } from "./draftPath";

export function WorkflowComparison({
  example,
  graph,
}: {
  example: WorkflowExample;
  graph: WasmWorkflowGraph;
}) {
  const previous = example.steps.map(({ path, visits }) =>
    visits === 1 ? path : `${path} × ${visits}`,
  );
  const choices = example.choices.map(({ node, option }) => `${node} → ${option}`);
  const offered = graph.nodes.flatMap((node) =>
    node.options.map((option) =>
      option.max == null ? option.label : `${option.label} up to ${times(option.max)}`,
    ),
  );
  return (
    <details className="draft-comparison flex-none max-h-[42%] overflow-auto border-t border-border-default text-caption">
      <summary className="flex min-h-11 items-center gap-2 px-4 font-medium">
        <History size={15} aria-hidden />
        Compare with {example.workflow}
        <ChevronDown className="ml-auto" size={15} aria-hidden />
      </summary>
      <dl className="grid gap-3 px-4 pb-4">
        <div>
          <dt className="font-semibold">
            Visited steps <RunLink run={example.id}>Run {shortRunId(example.id)}</RunLink>
          </dt>
          <dd>{previous.join(" · ")}</dd>
          {choices.length > 0 && (
            <dd className="text-ink-muted">Choices made · {choices.join(", ")}</dd>
          )}
        </div>
        <div>
          <dt className="font-semibold text-tone-accent-fg">Draft steps</dt>
          <dd>{graph.nodes.map((node) => node.id).join(" · ")}</dd>
          <dd className="text-ink-muted">
            {offered.length ? `Available choices · ${offered.join(", ")}` : "No gate choices"}
          </dd>
        </div>
      </dl>
    </details>
  );
}
