import {
  CircleCheck,
  CircleHelp,
  CirclePause,
  FileText,
  GitFork,
  MessagesSquare,
  Workflow,
} from "lucide-react";
import { createContext, lazy, type ReactNode, Suspense } from "react";
import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import type { RunView } from "../../protocol/generated";
import { useRunScreen } from "./runScreen";
import { useRun, useWindow } from "./useLiveRun";
import { useWorkflowDraft } from "./useWorkflowDraft";
import "./workflow-builder.css";

const Preview = lazy(() =>
  import("../editor/WorkflowDraftPreview").then((module) => ({
    default: module.WorkflowDraftPreview,
  })),
);

export type Builder = ReturnType<typeof useWorkflowDraft>;
export const BuilderContext = createContext<Builder | null>(null);

export function WorkflowBuilder({ children }: { children: ReactNode }) {
  const { live } = useRunScreen();
  const run = useRun(live);
  return run ? <DraftWorkspace run={run}>{children}</DraftWorkspace> : children;
}

function DraftWorkspace({ run, children }: { run: RunView; children: ReactNode }) {
  const builder = useWorkflowDraft(run);
  return (
    <BuilderContext value={builder}>
      {children}
      <aside id="workflow-draft" className="builder-draft" aria-label="Workflow draft">
        <DraftPanel builder={builder} />
      </aside>
    </BuilderContext>
  );
}

export const DRAFT_SWITCH = "switch-workflow-draft";

export function DraftSwitch({ showing, toggle }: { showing: boolean; toggle: () => void }) {
  const Icon = showing ? MessagesSquare : Workflow;
  return (
    <button
      type="button"
      id={DRAFT_SWITCH}
      className="run-button run-small builder-switch"
      aria-controls="workflow-draft"
      aria-expanded={showing}
      onClick={toggle}
    >
      <Icon aria-hidden />
      {showing ? "Conversation" : "View draft"}
    </button>
  );
}

function DraftPanel({ builder }: { builder: Builder }) {
  const { query, ready, draft, run } = builder;
  if (!ready) return <Outline run={run} />;
  const retry = () => void query.refetch();
  if (query.isError) return <ErrorBanner error={query.error} onRetry={retry} />;
  if (!query.data) return <LoadingSkeleton rows={4} label="Loading the draft" />;
  if (!draft) {
    const reason =
      query.data.kind === "stale"
        ? "The run changed during review."
        : query.data.kind === "invalid" && query.data.reason === "receipt"
          ? "Yunta cannot verify the receipt for this run."
          : "This run has no workflow source to review.";
    return (
      <section className="builder-brief">
        <h2>Draft unavailable</h2>
        <p role="alert">{reason}</p>
        <button className="run-button" type="button" onClick={retry}>
          Retry
        </button>
      </section>
    );
  }
  const { check, source } = draft;
  const status = (
    <button
      className="builder-status"
      type="button"
      data-valid={check.ok}
      onClick={retry}
      disabled={query.isFetching}
      title="Check the draft again"
    >
      {check.ok ? <CircleCheck aria-hidden /> : <CirclePause aria-hidden />}
      {query.isFetching ? "Checking…" : check.ok ? "Valid" : "Check failed"}
    </button>
  );
  return (
    <>
      <Suspense fallback={<LoadingSkeleton rows={4} label="Opening workflow preview" />}>
        <Preview
          key={source}
          source={source}
          status={status}
          example={builder.example ?? null}
          name={builder.saved?.name ?? builder.name.trim()}
        />
      </Suspense>
      {!check.ok ? (
        <section className="builder-issues" aria-label="Draft issues">
          <h3>What needs to change</h3>
          {check.diagnostics.map((issue) => (
            <p key={`${issue.rule}:${issue.line}:${issue.column}:${issue.message}`}>
              {issue.line ? <strong>Line {issue.line}. </strong> : null}
              {issue.message} {issue.fix}
            </p>
          ))}
          {draft.kind === "review" && (
            <p>
              Describe the fix in the conversation and choose <strong>Request changes</strong>.
            </p>
          )}
        </section>
      ) : null}
    </>
  );
}

function Outline({ run }: { run: RunView }) {
  const { live } = useRunScreen();
  const model = useWindow(live);
  const question = run.decisions.find((d) => d.open && d.kind === "questions");
  const card = question && model.questions(question.id);
  const drafting = run.route.nodes.some((node) => node.path === "draft" && node.visits > 0);
  const paused = run.status === "stopped" || run.status === "held" || run.status === "closed";
  const state = paused
    ? "Draft paused"
    : question
      ? "Your choices"
      : drafting
        ? "Building the draft"
        : "Understanding the task";
  return (
    <section className="builder-brief">
      <h2>
        <Workflow aria-hidden /> Workflow outline
      </h2>
      <ol>
        <li>
          <FileText aria-hidden />
          <div>
            <h3>Your task</h3>
            <p>{run.request}</p>
          </div>
        </li>
        <li>
          <CircleHelp aria-hidden />
          <div>
            <h3>{state}</h3>
            {card ? (
              <dl>
                {card.rows.map((row) => (
                  <div key={row.id}>
                    <dt>{row.text}</dt>
                    <dd data-empty={!row.answer}>{row.answer || "Open"}</dd>
                  </div>
                ))}
              </dl>
            ) : (
              <p>
                {paused
                  ? "Check the run for details."
                  : drafting
                    ? "The builder is turning the brief into steps."
                    : "The builder checks your project and asks about the decisions you need to make."}
              </p>
            )}
          </div>
        </li>
        <li>
          <GitFork aria-hidden />
          <div>
            <h3>Review the workflow</h3>
            <p>The map, steps and YAML appear here when the draft is ready.</p>
          </div>
        </li>
      </ol>
    </section>
  );
}
