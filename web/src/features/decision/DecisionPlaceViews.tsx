import { AlertTriangle, ChevronRight, Eye, FileCode2, MessageSquare, Trash2 } from "lucide-react";
import { useState } from "react";
import { CodeDiffViewer } from "../../components/CodeDiffViewer";
import { OperationInputs } from "../../components/OperationInputs";
import { EmptyState } from "../../components/StateNotice";
import { Button, TonePill } from "../../components/ui";
import { splitNumberedLines } from "../../lib/diff";
import { formatPartLabel, formatPassage, formatRunnerChange, partKey } from "../../lib/format";
import type {
  ConfigDriftView,
  DecisionView,
  NoteView,
  Part,
  Passage,
  TaskItem,
} from "../../protocol/generated";
import { findingRelatesToTask, notesForPart } from "./DecisionPlaces";

export type SubmitNoteFn = (
  part: Part,
  passage: Passage | null,
  text: string,
  onSuccess?: () => void,
) => void;

function InlineAttachedNotes({
  notes,
  canDelete,
  onDelete,
}: {
  notes: readonly NoteView[];
  canDelete: boolean;
  onDelete: (note: NoteView) => void;
}) {
  if (notes.length === 0) {
    return null;
  }
  return (
    <div className="space-y-1.5 border-t border-border-subtle pt-2.5">
      {notes.map((n) => (
        <div
          key={`${n.index}-${n.author}`}
          className="flex items-start justify-between gap-2 rounded-sm bg-tone-warning-bg/50 px-3 py-2 text-body"
        >
          <div className="min-w-0">
            <strong className="text-caption text-ink-muted mr-2">{n.author}:</strong>
            <span className="whitespace-pre-wrap text-ink-primary">{n.text}</span>
          </div>
          {canDelete ? (
            <button
              type="button"
              aria-label={`Remove note ${n.index}`}
              onClick={() => onDelete(n)}
              className="rounded-sm p-1 text-ink-muted hover:bg-ctrl-highlight hover:text-tone-danger-fg cursor-pointer shrink-0"
            >
              <Trash2 className="h-3.5 w-3.5" />
            </button>
          ) : null}
        </div>
      ))}
    </div>
  );
}

/** What changed in the person's configuration since the run started, in the engine's words. */
function ConfigDriftBlock({ drift }: { drift: ConfigDriftView }) {
  const runners = drift.runners ?? [];
  return (
    <div className="rounded-md border border-tone-warning-border bg-tone-warning-bg/50 p-4 space-y-1.5">
      <p className="text-label font-medium text-tone-warning-fg">{drift.heading}</p>
      {runners.length > 0 ? (
        <ul className="space-y-0.5">
          {runners.map((change) => (
            <li
              key={change.runner}
              className="whitespace-pre-wrap break-words font-mono text-code text-ink-primary"
            >
              {formatRunnerChange(change)}
            </li>
          ))}
        </ul>
      ) : null}
      {drift.kept ? <p className="text-caption text-ink-body">{drift.kept}</p> : null}
    </div>
  );
}

export function OverviewPlace({
  decision,
  onJumpPlace,
}: {
  decision: DecisionView;
  onJumpPlace: (placeId: string) => void;
}) {
  const plan = decision.plan;
  const openMajor = (decision.findings ?? []).filter(
    (f) => !f.settled && (f.severity === "major" || f.severity === "blocking"),
  );
  const unprovenTasks = (plan?.tasks ?? []).filter(
    (t) => Boolean(t.unproven) || t.criteria.length === 0,
  );
  const baseCriteria = decision.base_criteria ?? [];
  const proposed = baseCriteria.filter((check) => check.base_status === "pending");
  const failingBase = baseCriteria.filter((c) => !c.is_guard && c.base_status === "red").length;
  const greenGuards = baseCriteria.filter((c) => c.is_guard && c.base_status === "green").length;

  return (
    <div className="space-y-5">
      {(decision.kind === "scope" || decision.kind === "contest") && (
        <section className="rounded-md border border-tone-info-border bg-tone-info-bg/50 p-4 space-y-2">
          <h2 className="text-label font-medium text-tone-info-fg">
            {decision.kind === "scope" ? "Scope request" : "Criterion exception"}
          </h2>
          <p className="whitespace-pre-wrap break-words text-body text-ink-primary">
            {decision.question}
          </p>
        </section>
      )}
      <OperationInputs
        inputs={decision.operation_inputs}
        description="Read-only untrusted values submitted for this operation. Verify before authorizing."
      />
      {(decision.launch_issues ?? []).length > 0 ? (
        <section className="rounded-md border border-tone-warning-border bg-tone-warning-bg/50 p-4 space-y-3">
          <h2 className="text-label font-medium text-tone-warning-fg">Launch refused</h2>
          <ul className="space-y-2">
            {(decision.launch_issues ?? []).map((issue) => (
              <li key={`${issue.code}:${issue.message}`} className="space-y-1">
                <p className="whitespace-pre-wrap break-words text-body text-ink-primary">
                  {issue.message} <span className="font-mono text-ink-muted">({issue.code})</span>
                </p>
                <p className="whitespace-pre-wrap break-words text-caption text-ink-body">
                  fix: {issue.fix}
                </p>
              </li>
            ))}
          </ul>
        </section>
      ) : null}
      {decision.previous_round ? (
        <section className="rounded-md border border-tone-info-border bg-tone-info-bg/50 p-4 space-y-2">
          <h2 className="text-label font-medium text-tone-info-fg">
            Previous round ({decision.previous_round.option_taken})
          </h2>
          {decision.previous_round.answer_text ? (
            <p className="text-body text-ink-primary">“{decision.previous_round.answer_text}”</p>
          ) : null}
          {decision.previous_round.notes.length > 0 ? (
            <ul className="space-y-1.5 text-caption text-ink-body">
              {decision.previous_round.notes.map((n) => (
                <li key={`prev-${n.index}`} className="flex flex-wrap items-center gap-2">
                  <span className="font-mono text-ink-primary">{formatPartLabel(n.part)}</span>
                  <span>— {n.text}</span>
                  {n.passage_status ? <TonePill tone="info">{n.passage_status}</TonePill> : null}
                </li>
              ))}
            </ul>
          ) : null}
        </section>
      ) : null}

      {decision.recommendation ? (
        <section className="rounded-md border border-tone-accent-border bg-tone-accent-bg/55 p-4">
          <div className="flex items-center gap-2 text-label text-tone-accent-fg">
            <span className="font-medium">Recommendation from {decision.recommendation.by}:</span>
            <TonePill tone="accent">{decision.recommendation.option}</TonePill>
          </div>
          <p className="mt-1.5 text-body text-ink-primary">{decision.recommendation.reason}</p>
        </section>
      ) : null}

      {proposed.length > 0 && (
        <section className="space-y-2">
          <h2 className="text-title2 text-ink-primary">Proposed checks</h2>
          {proposed.map((check) => (
            <div key={check.criterion_id} className="space-y-1 text-body text-ink-primary">
              <p>
                <span className="font-mono text-ink-muted">{check.criterion_id}</span> ·{" "}
                {check.proves}
              </p>
              <pre className="whitespace-pre-wrap break-words rounded-md bg-surface-base p-2 font-mono">
                {check.command}
              </pre>
            </div>
          ))}
        </section>
      )}

      {decision.kind === "failure" ? null : (
        <section className="space-y-2">
          <h2 className="text-title2 text-ink-primary">The change</h2>
          <p className="text-body text-ink-body whitespace-pre-wrap">
            {plan?.description || plan?.summary || decision.question}
          </p>
          {plan?.design ? (
            <div className="rounded-md border border-border-subtle bg-surface-base p-4">
              <h3 className="text-label font-medium text-ink-muted">How it works</h3>
              <p className="mt-1.5 text-body text-ink-body whitespace-pre-wrap">{plan.design}</p>
            </div>
          ) : null}
        </section>
      )}
      {decision.config_drift ? <ConfigDriftBlock drift={decision.config_drift} /> : null}

      {openMajor.length > 0 || unprovenTasks.length > 0 || (plan?.choices?.length ?? 0) > 0 ? (
        <section className="rounded-md border border-tone-warning-border bg-surface-base p-4 space-y-2.5">
          <h3 className="text-label font-medium text-ink-primary">Look at these first</h3>
          <ul className="space-y-1.5 text-body">
            {openMajor.map((f) => (
              <li key={f.id}>
                <button
                  type="button"
                  onClick={() => onJumpPlace("findings")}
                  className="flex items-center gap-2 text-left text-tone-danger-fg hover:underline cursor-pointer"
                >
                  <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
                  <span>
                    [{f.severity}] {f.summary}
                  </span>
                </button>
              </li>
            ))}
            {unprovenTasks.map((t) => (
              <li key={t.id}>
                <button
                  type="button"
                  onClick={() => onJumpPlace(`task:${t.id}`)}
                  className="flex items-center gap-2 text-left text-tone-warning-fg hover:underline cursor-pointer"
                >
                  <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
                  <span>
                    Task <span className="font-mono">{t.id}</span> has no automated proof
                    {t.unproven ? `: ${t.unproven}` : ""}
                  </span>
                </button>
              </li>
            ))}
            {(plan?.choices?.length ?? 0) > 0 ? (
              <li>
                <button
                  type="button"
                  onClick={() => onJumpPlace("choices")}
                  className="flex items-center gap-2 text-left text-tone-accent-fg hover:underline cursor-pointer"
                >
                  <ChevronRight className="h-3.5 w-3.5 shrink-0" />
                  <span>{plan?.choices?.length} design choices made on your behalf</span>
                </button>
              </li>
            ) : null}
          </ul>
        </section>
      ) : null}

      {baseCriteria.length > 0 ? (
        <section className="rounded-md border border-border-subtle bg-surface-base px-4 py-3 text-label text-ink-body">
          Base proof status:{" "}
          <strong className="text-tone-danger-fg">{failingBase} failing on base</strong> ·{" "}
          <strong className="text-tone-success-fg">{greenGuards} green guards</strong>
        </section>
      ) : null}

      {plan && plan.tasks.length > 0 ? (
        <section className="space-y-2">
          <h3 className="text-label font-medium text-ink-muted">Tasks ({plan.tasks.length})</h3>
          <ul className="divide-y divide-border-subtle rounded-md border border-border-subtle bg-surface-base">
            {plan.tasks.map((task, idx) => (
              <li key={task.id}>
                <button
                  type="button"
                  onClick={() => onJumpPlace(`task:${task.id}`)}
                  className="flex w-full items-center justify-between gap-3 px-4 py-2.5 text-left hover:bg-ctrl-highlight cursor-pointer"
                >
                  <div className="min-w-0">
                    <span className="font-mono text-caption text-ink-muted mr-2">{idx + 1}.</span>
                    <span className="font-mono text-code text-ink-primary mr-2">{task.id}</span>
                    <span className="text-body text-ink-body">{task.title}</span>
                  </div>
                  <ChevronRight className="h-4 w-4 text-ink-muted shrink-0" />
                </button>
              </li>
            ))}
          </ul>
        </section>
      ) : null}

      {Object.keys(decision.document_deliverers ?? {}).length > 0 ? (
        <section className="text-caption text-ink-muted">
          Prepared by:{" "}
          {Object.entries(decision.document_deliverers ?? {})
            .map(([doc, del]) => `${doc} (${del.node}${del.model ? ` · ${del.model}` : ""})`)
            .join(", ")}
        </section>
      ) : null}
    </div>
  );
}

export function TaskPlace({
  decision,
  taskId,
  showProof,
  onToggleProof,
  selectedBlockKey,
  selectedRange,
  noteDrafts,
  canComment,
  savingNote,
  onSelectBlockRange,
  onDraftChange,
  onSubmitNote,
  onDeleteNote,
  onOpenProofDrawer,
}: {
  decision: DecisionView;
  taskId: string;
  showProof: boolean;
  onToggleProof: () => void;
  selectedBlockKey: string | null;
  selectedRange: Passage | null;
  noteDrafts: Record<string, string>;
  canComment: boolean;
  savingNote: boolean;
  onSelectBlockRange: (blockKey: string, range: Passage | null) => void;
  onDraftChange: (key: string, text: string) => void;
  onSubmitNote: SubmitNoteFn;
  onDeleteNote: (note: NoteView) => void;
  onOpenProofDrawer: (taskId: string, path: string, content: string) => void;
}) {
  const task: TaskItem | undefined = decision.plan?.tasks.find((t) => t.id === taskId);
  if (!task) {
    return (
      <EmptyState title="Task not found" description={`Task ${taskId} is not in this plan.`} />
    );
  }

  const taskFindings = (decision.findings ?? []).filter(
    (f) => !f.settled && findingRelatesToTask(f, task),
  );
  const taskBaseCriteria = (decision.base_criteria ?? []).filter((c) => c.task_id === task.id);
  const proofPaths = new Set<string>();
  for (const c of task.criteria) {
    if ("proof" in c && Array.isArray(c.proof)) {
      for (const p of c.proof) proofPaths.add(p);
    }
  }
  for (const bc of taskBaseCriteria) {
    for (const p of bc.proof_files ?? []) proofPaths.add(p);
  }
  const availableProofFiles = Array.from(proofPaths).filter(
    (p) => decision.proof_files && p in decision.proof_files,
  );

  // When arriving from a deep link `?place=task:<id>&lines=a-b` without an explicit
  // block selection, target the first planned change (or first proof file).
  const firstChangeKey = task.changes?.[0]
    ? partKey({ kind: "change", task: task.id, path: task.changes[0].at })
    : null;
  const firstProofKey = availableProofFiles[0]
    ? partKey({ kind: "proof_file", task: task.id, path: availableProofFiles[0] })
    : null;
  const effectiveSelectedBlockKey =
    selectedBlockKey ?? (selectedRange ? (firstChangeKey ?? firstProofKey) : null);
  const effectiveShowProof =
    showProof || Boolean(effectiveSelectedBlockKey?.startsWith(`proof_file:${task.id}:`));

  return (
    <div className="space-y-5">
      <div>
        <div className="flex flex-wrap items-center gap-2">
          <span className="font-mono text-code text-ink-muted">{task.id}</span>
          {task.depends_on && task.depends_on.length > 0 ? (
            <span className="text-caption text-ink-muted">
              depends on {task.depends_on.join(", ")}
            </span>
          ) : null}
        </div>
        <h2 className="mt-1 text-title2 text-ink-primary">{task.title}</h2>
      </div>

      {taskFindings.length > 0 ? (
        <div className="rounded-md border border-tone-danger-border bg-tone-danger-bg/60 p-3.5 space-y-1.5">
          {taskFindings.map((f) => (
            <div key={f.id} className="flex items-start gap-2 text-body text-tone-danger-fg">
              <AlertTriangle className="h-4 w-4 shrink-0 mt-0.5" />
              <span>
                <strong>[{f.severity}]</strong> {f.summary}
              </span>
            </div>
          ))}
        </div>
      ) : null}

      {/* Folded 1-line proof summary toggled by click or `p` */}
      <section className="rounded-md border border-border-subtle bg-surface-base p-3.5 space-y-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex flex-wrap items-center gap-2 text-label">
            <span className="font-medium text-ink-primary">Proof:</span>
            {task.criteria.length === 0 || task.unproven ? (
              <TonePill tone="warning">
                Unproven{task.unproven ? ` — ${task.unproven}` : ""}
              </TonePill>
            ) : (
              <span className="text-ink-body">
                {task.criteria.length} {task.criteria.length === 1 ? "criterion" : "criteria"}
                {availableProofFiles.length > 0
                  ? ` · ${availableProofFiles.length} proof ${availableProofFiles.length === 1 ? "file" : "files"}`
                  : ""}
              </span>
            )}
          </div>
          {task.criteria.length > 0 || availableProofFiles.length > 0 ? (
            <Button variant="ghost" size="sm" onClick={onToggleProof}>
              <Eye className="h-3.5 w-3.5" />
              {effectiveShowProof ? "Hide proof (p)" : "Show proof (p)"}
            </Button>
          ) : null}
        </div>

        {effectiveShowProof ? (
          <div className="space-y-3 border-t border-border-subtle pt-3">
            <ul className="space-y-1.5 text-body">
              {task.criteria.map((c) => {
                const expr =
                  "cmd" in c ? c.cmd : "run" in c ? `run: ${c.run}` : `gone: ${c.gone} in ${c.in}`;
                return (
                  <li
                    key={`${c.proves}:${expr}`}
                    className="rounded-sm bg-surface-subtle px-3 py-2"
                  >
                    <p className="text-ink-primary">{c.proves}</p>
                    <p className="mt-0.5 font-mono text-caption text-ink-muted">{expr}</p>
                  </li>
                );
              })}
            </ul>

            {availableProofFiles.map((path) => {
              const content = decision.proof_files?.[path] ?? "";
              const pPart: Part = { kind: "proof_file", task: task.id, path };
              const bKey = partKey(pPart);
              return (
                <div key={path} className="space-y-1">
                  <div className="flex justify-end">
                    <Button
                      variant="ghost"
                      size="sm"
                      onClick={() => onOpenProofDrawer(task.id, path, content)}
                    >
                      <FileCode2 className="h-3.5 w-3.5" />
                      Open in drawer
                    </Button>
                  </div>
                  <CodeDiffViewer
                    key={bKey}
                    path={path}
                    lines={splitNumberedLines(content)}
                    part={pPart}
                    notes={notesForPart(
                      decision.notes ?? [],
                      (p) => p.kind === "proof_file" && p.task === task.id && p.path === path,
                    )}
                    foldProofHelpers
                    selectedRange={effectiveSelectedBlockKey === bKey ? selectedRange : null}
                    draftText={noteDrafts[bKey] ?? ""}
                    canComment={canComment}
                    savingNote={savingNote}
                    onSelectRange={(range) => onSelectBlockRange(bKey, range)}
                    onDraftChange={(text) => onDraftChange(bKey, text)}
                    onSubmitNote={onSubmitNote}
                    onDeleteNote={onDeleteNote}
                  />
                </div>
              );
            })}
          </div>
        ) : null}
      </section>

      {/* Planned changes with Shiki highlighting & inline commenting */}
      {task.changes && task.changes.length > 0 ? (
        <section className="space-y-3">
          <h3 className="text-label font-medium text-ink-muted">Planned changes</h3>
          {task.changes.map((change) => {
            const cPart: Part = { kind: "change", task: task.id, path: change.at };
            const bKey = partKey(cPart);
            const numbered = splitNumberedLines(change.code ?? change.what);
            return (
              <div key={`${task.id}:${change.at}`} className="space-y-1.5">
                <p className="text-body text-ink-body">{change.what}</p>
                <CodeDiffViewer
                  key={bKey}
                  path={change.at}
                  lines={numbered}
                  part={cPart}
                  notes={notesForPart(
                    decision.notes ?? [],
                    (p) => p.kind === "change" && p.task === task.id && p.path === change.at,
                  )}
                  selectedRange={effectiveSelectedBlockKey === bKey ? selectedRange : null}
                  draftText={noteDrafts[bKey] ?? ""}
                  canComment={canComment}
                  savingNote={savingNote}
                  onSelectRange={(range) => onSelectBlockRange(bKey, range)}
                  onDraftChange={(text) => onDraftChange(bKey, text)}
                  onSubmitNote={onSubmitNote}
                  onDeleteNote={onDeleteNote}
                />
              </div>
            );
          })}
        </section>
      ) : null}

      {task.invariants && task.invariants.length > 0 ? (
        <section className="space-y-1.5">
          <h3 className="text-label font-medium text-ink-muted">Keeps true</h3>
          <ul className="list-disc pl-5 text-body text-ink-body space-y-1">
            {task.invariants.map((inv) => (
              <li key={inv}>{inv}</li>
            ))}
          </ul>
        </section>
      ) : null}

      {task.scope.length > 0 ? (
        <section className="space-y-1.5">
          <h3 className="text-label font-medium text-ink-muted">May write</h3>
          <div className="flex flex-wrap gap-1.5">
            {task.scope.map((s) => (
              <span
                key={s}
                className="rounded-xs border border-border-subtle bg-surface-subtle px-2 py-0.5 font-mono text-caption text-ink-body"
              >
                {s}
              </span>
            ))}
          </div>
        </section>
      ) : null}
    </div>
  );
}

export function ChangedFilePlace({
  decision,
  path,
  selectedRange,
  noteDrafts,
  canComment,
  savingNote,
  onSelectRange,
  onDraftChange,
  onSubmitNote,
  onDeleteNote,
}: {
  decision: DecisionView;
  path: string;
  selectedRange: Passage | null;
  noteDrafts: Record<string, string>;
  canComment: boolean;
  savingNote: boolean;
  onSelectRange: (range: Passage | null) => void;
  onDraftChange: (key: string, text: string) => void;
  onSubmitNote: SubmitNoteFn;
  onDeleteNote: (note: NoteView) => void;
}) {
  const lines = decision.diff_files?.[path] ?? [];
  const part: Part = { kind: "changed_file", path };
  const bKey = partKey(part);

  return (
    <div className="space-y-3">
      <CodeDiffViewer
        key={path}
        path={path}
        lines={lines}
        part={part}
        notes={notesForPart(
          decision.notes ?? [],
          (p) => p.kind === "changed_file" && p.path === path,
        )}
        selectedRange={selectedRange}
        draftText={noteDrafts[bKey] ?? ""}
        canComment={canComment}
        savingNote={savingNote}
        onSelectRange={onSelectRange}
        onDraftChange={(text) => onDraftChange(bKey, text)}
        onSubmitNote={onSubmitNote}
        onDeleteNote={onDeleteNote}
      />
    </div>
  );
}

export function ChoicesPlace({
  decision,
  canComment,
  savingNote,
  onSubmitNote,
  onDeleteNote,
}: {
  decision: DecisionView;
  canComment: boolean;
  savingNote: boolean;
  onSubmitNote: SubmitNoteFn;
  onDeleteNote: (note: NoteView) => void;
}) {
  const [composerFor, setComposerFor] = useState<string | null>(null);
  const [text, setText] = useState("");
  const choices = decision.plan?.choices ?? [];

  return (
    <div className="space-y-4">
      <h2 className="text-title2 text-ink-primary">Decided for you</h2>
      {choices.map((choice) => {
        const attached = notesForPart(
          decision.notes ?? [],
          (p) => p.kind === "choice" && p.id === choice.id,
        );
        return (
          <article
            key={choice.id}
            className="rounded-md border border-border-subtle bg-surface-base p-4 space-y-2"
          >
            <div className="flex items-start justify-between gap-2">
              <h3 className="text-title3 text-ink-primary">{choice.question}</h3>
              {canComment ? (
                <Button
                  variant="ghost"
                  size="sm"
                  onClick={() => {
                    setComposerFor(choice.id);
                    setText("");
                  }}
                >
                  + note
                </Button>
              ) : null}
            </div>
            <p className="text-body text-ink-primary">
              <strong>Choice:</strong> {choice.choice}
            </p>
            <p className="text-body text-ink-muted">{choice.why}</p>
            {choice.alternatives && choice.alternatives.length > 0 ? (
              <p className="text-caption text-ink-muted">
                Alternatives considered: {choice.alternatives.join(" · ")}
              </p>
            ) : null}
            <InlineAttachedNotes notes={attached} canDelete={canComment} onDelete={onDeleteNote} />
            {composerFor === choice.id ? (
              <form
                className="mt-2 flex items-center gap-2"
                onSubmit={(e) => {
                  e.preventDefault();
                  if (!text.trim()) return;
                  onSubmitNote({ kind: "choice", id: choice.id }, null, text.trim(), () => {
                    setText("");
                    setComposerFor(null);
                  });
                }}
              >
                <input
                  type="text"
                  value={text}
                  onChange={(e) => setText(e.target.value)}
                  placeholder="Note on this choice…"
                  className="flex-1 rounded-sm border border-border-default bg-surface-base px-2.5 py-1 text-body text-ink-primary"
                />
                <Button
                  type="submit"
                  variant="primary"
                  size="sm"
                  disabled={savingNote || !text.trim()}
                >
                  {savingNote ? "Saving…" : "Keep"}
                </Button>
              </form>
            ) : null}
          </article>
        );
      })}
    </div>
  );
}

export function SimpleListPlace({
  title,
  items,
  part,
  notes,
  canComment,
  savingNote,
  onSubmitNote,
  onDeleteNote,
}: {
  title: string;
  items: readonly string[];
  part: Part;
  notes: readonly NoteView[];
  canComment: boolean;
  savingNote: boolean;
  onSubmitNote: SubmitNoteFn;
  onDeleteNote: (note: NoteView) => void;
}) {
  const [composerOpen, setComposerOpen] = useState(false);
  const [text, setText] = useState("");
  return (
    <div className="space-y-4">
      <div className="flex items-center justify-between gap-2">
        <h2 className="text-title2 text-ink-primary">{title}</h2>
        {canComment ? (
          <Button variant="secondary" size="sm" onClick={() => setComposerOpen(true)}>
            + note
          </Button>
        ) : null}
      </div>
      <ul className="list-disc pl-5 space-y-2 text-body text-ink-body">
        {items.map((item) => (
          <li key={item}>{item}</li>
        ))}
      </ul>
      <InlineAttachedNotes notes={notes} canDelete={canComment} onDelete={onDeleteNote} />
      {composerOpen ? (
        <form
          className="flex items-center gap-2"
          onSubmit={(e) => {
            e.preventDefault();
            if (!text.trim()) return;
            onSubmitNote(part, null, text.trim(), () => {
              setText("");
              setComposerOpen(false);
            });
          }}
        >
          <input
            type="text"
            value={text}
            onChange={(e) => setText(e.target.value)}
            placeholder={`Add note on ${title.toLowerCase()}…`}
            className="flex-1 rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 text-body text-ink-primary"
          />
          <Button type="submit" variant="primary" size="sm" disabled={savingNote || !text.trim()}>
            {savingNote ? "Saving…" : "Keep"}
          </Button>
        </form>
      ) : null}
    </div>
  );
}

export function FindingsPlace({
  decision,
  canComment,
  savingNote,
  onSubmitNote,
  onDeleteNote,
}: {
  decision: DecisionView;
  canComment: boolean;
  savingNote: boolean;
  onSubmitNote: SubmitNoteFn;
  onDeleteNote: (note: NoteView) => void;
}) {
  const [composerFor, setComposerFor] = useState<string | null>(null);
  const [text, setText] = useState("");
  const findings = decision.findings ?? [];

  return (
    <div className="space-y-4">
      <h2 className="text-title2 text-ink-primary">Findings ({findings.length})</h2>
      {findings.map((finding) => {
        const attached = notesForPart(
          decision.notes ?? [],
          (p) => p.kind === "finding" && p.id === finding.id,
        );
        return (
          <article
            key={finding.id}
            className="rounded-md border border-border-subtle bg-surface-base p-4 space-y-2"
          >
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div className="flex items-center gap-2">
                <TonePill
                  tone={
                    finding.severity === "blocking" || finding.severity === "major"
                      ? "danger"
                      : finding.severity === "minor"
                        ? "warning"
                        : "neutral"
                  }
                >
                  {finding.severity}
                </TonePill>
                <span className="font-mono text-caption text-ink-muted">{finding.id}</span>
                {finding.location ? (
                  <span className="font-mono text-caption text-ink-muted">{finding.location}</span>
                ) : null}
                {finding.settled ? <TonePill tone="success">settled</TonePill> : null}
              </div>
              {canComment ? (
                <Button
                  variant="ghost"
                  size="sm"
                  onClick={() => {
                    setComposerFor(finding.id);
                    setText("");
                  }}
                >
                  + note
                </Button>
              ) : null}
            </div>
            <p className="text-body text-ink-primary">{finding.summary}</p>
            {finding.answer ? (
              <p className="text-caption text-ink-muted">Answer: {finding.answer}</p>
            ) : null}
            <InlineAttachedNotes notes={attached} canDelete={canComment} onDelete={onDeleteNote} />
            {composerFor === finding.id ? (
              <form
                className="mt-2 flex items-center gap-2"
                onSubmit={(e) => {
                  e.preventDefault();
                  if (!text.trim()) return;
                  onSubmitNote({ kind: "finding", id: finding.id }, null, text.trim(), () => {
                    setText("");
                    setComposerFor(null);
                  });
                }}
              >
                <input
                  type="text"
                  value={text}
                  onChange={(e) => setText(e.target.value)}
                  placeholder="Add note on this finding…"
                  className="flex-1 rounded-sm border border-border-default bg-surface-base px-2.5 py-1 text-body text-ink-primary"
                />
                <Button
                  type="submit"
                  variant="primary"
                  size="sm"
                  disabled={savingNote || !text.trim()}
                >
                  {savingNote ? "Saving…" : "Keep"}
                </Button>
              </form>
            ) : null}
          </article>
        );
      })}
    </div>
  );
}

export function QuestionsPlace({
  decision,
  answers,
  canEdit,
  onChangeAnswer,
}: {
  decision: DecisionView;
  answers: Record<string, unknown>;
  canEdit: boolean;
  onChangeAnswer: (questionId: string, value: unknown) => void;
}) {
  const questions = decision.questions?.questions ?? [];
  return (
    <div className="space-y-4">
      <h2 className="text-title2 text-ink-primary">Questions ({questions.length})</h2>
      {questions.map((q) => {
        const cur = answers[q.id];
        return (
          <fieldset
            key={q.id}
            disabled={!canEdit}
            className="rounded-md border border-border-subtle bg-surface-base p-4 space-y-2.5"
          >
            <div className="flex flex-wrap items-center justify-between gap-2">
              <legend className="text-title3 text-ink-primary">{q.text}</legend>
              <div className="flex items-center gap-1.5">
                {q.required ? <TonePill tone="warning">required</TonePill> : null}
                {q.assumes ? <TonePill tone="info">assumes: {q.assumes}</TonePill> : null}
              </div>
            </div>

            {q.type === "choice" && q.values ? (
              <div className="flex flex-wrap gap-2">
                {q.values.map((val) => {
                  const selected = cur === val;
                  return (
                    <label
                      key={val}
                      className={`inline-flex items-center gap-2 rounded-sm border px-3 py-1.5 text-label transition-colors cursor-pointer ${
                        selected
                          ? "border-ctrl-selected-border bg-ctrl-selected text-ink-primary font-medium"
                          : "border-border-default bg-surface-base text-ink-body hover:bg-ctrl-highlight"
                      }`}
                    >
                      <input
                        type="radio"
                        name={`q-${q.id}`}
                        checked={selected}
                        onChange={() => onChangeAnswer(q.id, val)}
                        className="sr-only"
                      />
                      <span>{val}</span>
                    </label>
                  );
                })}
              </div>
            ) : q.type === "bool" ? (
              <div className="flex items-center gap-2">
                {[
                  { label: "Yes", value: true },
                  { label: "No", value: false },
                ].map((opt) => {
                  const selected = cur === opt.value;
                  return (
                    <label
                      key={opt.label}
                      className={`inline-flex items-center gap-2 rounded-sm border px-3.5 py-1.5 text-label transition-colors cursor-pointer ${
                        selected
                          ? "border-ctrl-selected-border bg-ctrl-selected text-ink-primary font-medium"
                          : "border-border-default bg-surface-base text-ink-body hover:bg-ctrl-highlight"
                      }`}
                    >
                      <input
                        type="radio"
                        name={`q-${q.id}`}
                        checked={selected}
                        onChange={() => onChangeAnswer(q.id, opt.value)}
                        className="sr-only"
                      />
                      <span>{opt.label}</span>
                    </label>
                  );
                })}
              </div>
            ) : (
              <input
                type="text"
                value={typeof cur === "string" ? cur : ""}
                onChange={(e) => onChangeAnswer(q.id, e.target.value)}
                placeholder={q.assumes ? `Default: ${q.assumes}` : "Enter your answer…"}
                className="w-full rounded-sm border border-border-default bg-surface-base px-3 py-1.5 text-body text-ink-primary placeholder:text-ink-muted focus:border-border-focus focus:outline-none"
              />
            )}
          </fieldset>
        );
      })}
    </div>
  );
}

export function NotesPlace({
  notes,
  canDelete,
  onJump,
  onDelete,
}: {
  notes: readonly NoteView[];
  canDelete: boolean;
  onJump: (note: NoteView) => void;
  onDelete: (note: NoteView) => void;
}) {
  return (
    <div className="space-y-4">
      <h2 className="text-title2 text-ink-primary">Your notes ({notes.length})</h2>
      <ul className="space-y-3">
        {notes.map((note) => (
          <li
            key={`${note.index}-${note.author}`}
            className="rounded-md border border-tone-warning-border bg-surface-base p-4 space-y-2"
          >
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div className="flex flex-wrap items-center gap-2 text-caption text-ink-muted">
                <MessageSquare className="h-3.5 w-3.5 text-tone-warning-fg" />
                <span className="font-mono text-ink-primary">{formatPartLabel(note.part)}</span>
                {note.passage ? (
                  <span className="font-mono">{formatPassage(note.passage)}</span>
                ) : null}
                <TonePill tone="warning">{note.state.replaceAll("_", " ")}</TonePill>
              </div>
              <div className="flex items-center gap-2">
                <Button variant="ghost" size="sm" onClick={() => onJump(note)}>
                  Open
                </Button>
                {canDelete ? (
                  <Button variant="ghost" size="sm" onClick={() => onDelete(note)}>
                    Remove
                  </Button>
                ) : null}
              </div>
            </div>
            {note.quoted_lines && note.quoted_lines.length > 0 ? (
              <pre className="overflow-x-auto rounded-sm bg-surface-subtle p-2 font-mono text-caption text-ink-muted">
                {note.quoted_lines.map(([ln, line]) => `${ln}: ${line}`).join("\n")}
              </pre>
            ) : null}
            <p className="text-body text-ink-primary whitespace-pre-wrap">{note.text}</p>
          </li>
        ))}
      </ul>
    </div>
  );
}
