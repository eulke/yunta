import {
  Bot,
  CheckCircle2,
  ChevronDown,
  ChevronLeft,
  Code2,
  GitPullRequest,
  Hand,
  Layers,
  List,
  Pause,
  Play,
  Terminal,
  Workflow,
} from "lucide-react";
import {
  Fragment,
  lazy,
  type ReactNode,
  Suspense,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { LoadingSkeleton } from "../../components/StateNotice";
import { Button } from "../../components/ui";
import type { WasmGraphNode, WasmWorkflowGraph } from "../../lib/domainWasm";
import { CopyValue } from "../runs/CopyValue";
import type { WorkflowExample } from "../workflowBuilder";
import {
  type DraftPath,
  defaultsAsk,
  draftPath,
  failureRule,
  stepTitle,
  type Trial,
  times,
  tryCase,
} from "./draftPath";
import { propertyName } from "./StudioProperties";
import { DownloadSource } from "./StudioToolbar";
import { useStudioEngine } from "./studioEngine";
import { WorkflowComparison } from "./WorkflowComparison";
import "./workflow-draft-preview.css";

const StudioMap = lazy(async () => {
  const [{ WorkflowCanvas }] = await Promise.all([
    import("./WorkflowCanvas"),
    import("./studio.css"),
  ]);
  return { default: WorkflowCanvas };
});

const views = [
  ["map", Workflow, "Map"],
  ["steps", List, "Steps"],
  ["yaml", Code2, "YAML"],
] as const;

type View = (typeof views)[number][0];

export function WorkflowDraftPreview({
  source,
  status,
  issues,
  example,
  name,
}: {
  source: string;
  status: ReactNode;
  issues?: ReactNode;
  example?: WorkflowExample | null;
  name?: string;
}) {
  const [view, setView] = useState<View>("map");
  const engine = useStudioEngine();
  const result = useMemo(() => {
    try {
      return engine.data?.parseAndCheckWorkflow(source);
    } catch {
      return null;
    }
  }, [engine.data, source]);
  const graph = result?.graph;
  const issue = result?.diagnostics[0];

  return (
    <section
      aria-label="Workflow preview"
      className="draft-preview flex flex-col flex-1 min-w-0 min-h-0 overflow-hidden rounded-lg bg-surface-canvas text-ink-primary text-body"
    >
      <div className="draft-tools flex flex-wrap items-center justify-between flex-none gap-2 p-3">
        <fieldset
          aria-label="Preview as"
          className="flex items-center gap-0.5 rounded-md border border-border-default bg-surface-base p-0.5"
        >
          {views.map(([key, Icon, label]) => (
            <Button
              key={key}
              size="sm"
              variant="ghost"
              aria-pressed={view === key}
              onClick={() => setView(key)}
            >
              <Icon aria-hidden size={14} />
              {label}
            </Button>
          ))}
        </fieldset>
        {status}
      </div>
      {view === "yaml" ? (
        <>
          <textarea
            className="draft-source resize-none font-mono text-code"
            aria-label="Workflow YAML"
            readOnly
            spellCheck={false}
            value={source}
          />
          <div className="draft-actions">
            <CopyValue key={source} value={source} label="Copy YAML" />
            <DownloadSource source={source} name={name || "workflow"} />
          </div>
        </>
      ) : graph?.nodes.length ? (
        <DraftGraph
          key={source}
          graph={graph}
          steps={view === "steps"}
          showYaml={() => setView("yaml")}
        />
      ) : engine.error ? (
        <div className="p-4 space-y-2">
          <p role="status">
            {engine.error.problem} {engine.error.fix}
          </p>
          <Button size="sm" onClick={() => void engine.refetch()}>
            Retry
          </Button>
        </div>
      ) : !engine.data ? (
        <LoadingSkeleton label="Loading workflow map" />
      ) : issues ? null : (
        <p className="p-4" role="status">
          {issue
            ? `Line ${issue.start_line}, column ${issue.start_col}. ${issue.message}. ${issue.fix}`
            : "No steps to display."}{" "}
          Open YAML to inspect the draft.
        </p>
      )}
      {issues}
      {example && graph && view !== "yaml" ? (
        <WorkflowComparison example={example} graph={graph} />
      ) : null}
    </section>
  );
}

function StepIcon({ node }: { node: WasmGraphNode }) {
  const Icon =
    {
      agent: Bot,
      tasks: Layers,
      command: Terminal,
      gate: Hand,
      pull_request: GitPullRequest,
    }[node.kind] ?? Workflow;
  return (
    <span
      className="draft-glyph shrink-0 grid place-items-center size-10 rounded-md bg-tone-accent-bg text-tone-accent-fg"
      data-kind={node.kind}
    >
      <Icon aria-hidden size={21} />
    </span>
  );
}

const detailFields = new Set([
  "message",
  "description",
  "run",
  "script",
  "prompt",
  "title",
  "workflow",
]);

function Properties({ data }: { data: WasmGraphNode | WasmWorkflowGraph }) {
  return data.properties?.map(([key, value]) =>
    value && !detailFields.has(key) ? (
      <p key={key}>
        {propertyName(key)} <code>{value}</code>
      </p>
    ) : null,
  );
}

function Steps({ graph }: { graph: WasmWorkflowGraph }) {
  return (
    // biome-ignore lint/a11y/noNoninteractiveTabindex: the keyboard scrolls step details here.
    <section className="draft-steps" aria-label="Step details" tabIndex={0}>
      {graph.description && <h3>{graph.description}</h3>}
      <ol className="grid gap-6 my-4" aria-label="Workflow steps">
        {graph.nodes.map((node) => (
          <li key={node.id} className="flex items-start gap-3">
            <StepIcon node={node} />
            <div>
              <h4>
                {node.id} <span>· {node.kind.replace("_", " ")}</span>
              </h4>
              {node.description && <p>{node.description}</p>}
              {node.detail &&
                (node.kind === "command" ? <code>{node.detail}</code> : <p>{node.detail}</p>)}
              {node.after.length > 0 && <p>After {node.after.join(", ")}</p>}
              <Properties data={node} />
              {node.options.map((o) => (
                <p key={o.id}>
                  <strong>{o.label}</strong>
                  {o.to && (
                    <>
                      {" "}
                      to <code>{o.to}</code>
                      {o.max !== undefined && ` up to ${times(o.max)}`}
                    </>
                  )}
                  {o.requires && ` · requires ${o.requires}`}
                  {o.fits && ` · fits ${o.fits}`}
                </p>
              ))}
              {node.on_failure.map((r) => (
                <p key={r.pattern}>{failureRule(r)}</p>
              ))}
            </div>
          </li>
        ))}
      </ol>
      <Properties data={graph} />
    </section>
  );
}

function stepRow(index: number) {
  return 1 + (index + 1) * 2;
}

function PathMap({ path, trial }: { path: DraftPath; trial: Trial | null }) {
  const { steps, loop } = path;
  const active = trial && "at" in trial ? trial : null;
  const current = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (active) current.current?.scrollIntoView?.({ block: "nearest" });
  }, [active]);
  const max = loop?.option.max;
  return (
    // biome-ignore lint/a11y/noNoninteractiveTabindex: the keyboard scrolls a tall map here.
    <section className="draft-paper" aria-label="Workflow map" tabIndex={0}>
      <div className="draft-map grid flex-none m-auto" data-loop={!!loop}>
        <span className="draft-end">
          <Play size={16} aria-hidden />
          Start
        </span>
        <div className="draft-line">
          <ChevronDown size={16} aria-hidden />
        </div>
        {steps.map((node, i) => {
          const passes = node.options
            .filter((o) => !o.to)
            .map((o) => o.label)
            .join(" or ");
          const label = node.kind === "command" ? "Pass" : passes;
          return (
            <Fragment key={node.id}>
              <div
                className="draft-node"
                ref={active?.at === i ? current : null}
                aria-current={active?.at === i ? "step" : undefined}
                data-kind={node.kind}
              >
                <StepIcon node={node} />
                <div className="min-w-0">
                  <strong className="block truncate text-title3" title={node.id}>
                    {stepTitle(node)}
                  </strong>
                  <span className="draft-detail line-clamp-2" title={node.detail}>
                    {node.detail ?? node.description ?? node.kind}
                  </span>
                </div>
              </div>
              <div className="draft-line">
                <ChevronDown size={16} aria-hidden />
                {label && (
                  <span className="truncate" title={label}>
                    {label}
                  </span>
                )}
              </div>
            </Fragment>
          );
        })}
        <span className="draft-end">
          <CheckCircle2 size={16} aria-hidden />
          Finish
        </span>
        {loop && (
          <div
            className="draft-return"
            style={{ gridRow: `${stepRow(loop.to)} / ${stepRow(loop.from) + 1}` }}
          >
            <ChevronLeft size={16} aria-hidden />
            <div>
              <strong className="line-clamp-2" title={loop.option.label}>
                {loop.option.label}
              </strong>
              {max !== undefined && (
                <span>{active ? `${max - active.repeats} left` : `Up to ${times(max)}`}</span>
              )}
            </div>
          </div>
        )}
      </div>
    </section>
  );
}

function DraftGraph({
  graph,
  steps,
  showYaml,
}: {
  graph: WasmWorkflowGraph;
  steps: boolean;
  showYaml: () => void;
}) {
  const path = useMemo(() => draftPath(graph), [graph]);
  const [trial, setTrial] = useState<Trial | null>(null);
  const [selected, setSelected] = useState<string | null>(null);
  const question = useRef<HTMLParagraphElement>(null);
  const trigger = useRef<HTMLButtonElement>(null);
  const asks = defaultsAsk(graph);
  const turn = trial && tryCase(path, trial, asks);
  const start = () => setTrial({ at: 0, repeats: 0 });
  const commands = graph.nodes.filter((n) => n.kind === "command");
  const note =
    commands.length === 1 &&
    commands[0]?.on_failure.length === 1 &&
    commands[0].on_failure.some(
      (r) => r.action === "ask" && (r.pattern === "command" || r.pattern === "*"),
    )
      ? "If the command fails, Yunta asks for help."
      : asks
        ? "By default, Yunta asks for help on failure."
        : null;

  useEffect(() => {
    if (trial) question.current?.focus();
  }, [trial]);

  return (
    <>
      {steps ? (
        <Steps graph={graph} />
      ) : path ? (
        <PathMap path={path} trial={trial} />
      ) : (
        <div className="min-h-0 flex-1">
          <Suspense fallback={<LoadingSkeleton label="Loading workflow map" />}>
            <StudioMap
              graph={graph}
              diagnostics={[]}
              selectedNodeId={selected}
              focusEnabled={false}
              focusRequest={null}
              readOnly
              onSelectNode={setSelected}
              onShowYaml={showYaml}
            />
          </Suspense>
        </div>
      )}
      {!turn ? (
        <div className="draft-actions">
          {!steps && note && (
            <span>
              <Pause aria-hidden size={14} />
              {note}
            </span>
          )}
          <Button size="sm" ref={trigger} onClick={start}>
            <Play aria-hidden size={14} />
            Try a case
          </Button>
        </div>
      ) : (
        <div className="draft-case flex-none max-h-[55%] overflow-auto border-t border-border-default px-3 pt-2 pb-3">
          <div className="flex items-center justify-between gap-2">
            <span>Local preview. No commands or agents run.</span>
            <Button
              size="sm"
              variant="ghost"
              onClick={() => {
                setTrial(null);
                requestAnimationFrame(() => trigger.current?.focus());
              }}
            >
              Close
            </Button>
          </div>
          <p className="mb-2 font-semibold" ref={question} tabIndex={-1}>
            {turn.question}
          </p>
          <div className="flex flex-wrap gap-2">
            {turn.choices.map(({ id, label, next }) => (
              <Button
                key={id}
                size="sm"
                aria-disabled={!next}
                onClick={() => next && setTrial(next)}
              >
                {label}
              </Button>
            ))}
            {path && (
              <Button size="sm" variant="ghost" onClick={start}>
                Start over
              </Button>
            )}
          </div>
        </div>
      )}
    </>
  );
}
