import { memo, useMemo } from "react";
import { rowsOfPlannedCode, rowsOfText } from "../../../lib/diff";
import { shortCommit } from "../../../lib/format";
import type {
  BaseCriterionView,
  FindingView,
  RunPlan,
  TaskChange,
  TaskItem,
  ThreadTask,
} from "../../../protocol/generated";
import { useRunPlan } from "../../../protocol/queries";
import { PlainText } from "../PlainText";
import { useRunScreen } from "../runScreen";
import { FindingRow } from "../thread/FindingRow";
import { SessionTalk } from "../thread/SessionTalk";
import { blockOf, type Chosen } from "./evidence";
import { NotesOn, PlaceActs } from "./PlaceActs";
import { QuotableCode } from "./QuotableCode";
import { Reading } from "./Reading";

/** One task of a plan: how it is proved, what it changes, and what its agent said. */
export const TaskEvidence = memo(function TaskEvidence({
  document,
  proofs,
  task,
  chosen,
  findings,
}: {
  document: string;
  proofs: string;
  task: ThreadTask;
  chosen: Chosen | null;
  /** What the reviewers of the run found. */
  findings: readonly FindingView[];
}) {
  const { live } = useRunScreen();
  const query = useRunPlan(live.model.id, document, proofs);
  const part = { kind: "task", task: task.id } as const;
  const planned = query.data?.plan.tasks.find(({ id }) => id === task.id);
  return (
    <>
      <p>{proofSays(task)}</p>
      {planned?.unproven ? <p className="run-quiet">{planned.unproven}</p> : null}
      <NotesOn part={part} />
      <PlaceActs place={{ part, passage: null, document, removed: false, words: task.title }} />
      <Reading query={query} what="the plan">
        {({ plan, ...judged }) =>
          planned ? (
            <Planned
              document={document}
              task={planned}
              proofs={judged}
              chosen={chosen}
              findings={findings}
              titles={new Map(plan.tasks.map(({ id, title }) => [id, title]))}
            />
          ) : (
            <p className="run-quiet">This plan does not have the task.</p>
          )
        }
      </Reading>
      {task.sessions.length > 0 ? (
        <section className="run-inside">
          <h3>What its agent said</h3>
          {task.sessions.map((session, at) => (
            <SessionTalk
              key={session}
              session={session}
              working={task.state === "working" && at === task.sessions.length - 1}
            />
          ))}
        </section>
      ) : null}
    </>
  );
});

function proofSays({ proof, commit }: ThreadTask): string {
  switch (proof) {
    case "no proof":
      return "It has no proof. Nothing but a reader can tell whether it is done.";
    case "with a proof":
      return "Nobody has judged its proof yet. The task closes when it passes.";
    case "proof fails today":
      return "Its proof fails today. The task closes when it passes.";
    case "proof passes":
      return `Its proof passes${commit ? ` since commit ${shortCommit(commit)}` : ""}.`;
    default:
      return `Its ${proof}${commit ? `, at commit ${shortCommit(commit)}` : ""}.`;
  }
}

function Planned({
  document,
  task,
  proofs: { base_criteria: judged, proof_files: files },
  chosen,
  findings,
  titles,
}: {
  document: string;
  task: TaskItem;
  proofs: Omit<RunPlan, "plan">;
  chosen: Chosen | null;
  findings: readonly FindingView[];
  titles: ReadonlyMap<string, string>;
}) {
  const { id, criteria, changes = [], invariants = [], depends_on: waits = [], uses = [] } = task;
  const base = judged.filter(({ task_id }) => task_id === id);
  const proved = [
    ...new Set([
      ...criteria.flatMap((one) => ("proof" in one && one.proof) || []),
      ...base.flatMap(({ proof_files }) => proof_files ?? []),
    ]),
  ].filter((path) => path in files);
  const blocks = [
    ...changes.map(({ at }) => blockOf("change", at)),
    ...proved.map((path) => blockOf("proof_file", path)),
  ];
  // Lines with no block are of the first one.
  const chosenIn = (block: string) =>
    chosen && (chosen.block || blocks[0]) === block ? chosen : null;
  const about = findings.filter(({ settled, location }) => !settled && isOf(location, task));
  return (
    <>
      {criteria.length > 0 ? (
        <section>
          <h3>What proves it</h3>
          <ul className="run-items">
            {criteria.map((criterion, at) => (
              <li key={`${criterion.proves}:${commandOf(criterion)}`}>
                <PlainText text={criterion.proves} />
                <small>
                  <code>{commandOf(criterion)}</code>
                </small>
                <small>
                  {baseSays(base.find(({ criterion_id }) => criterion_id.endsWith(`:c${at + 1}`)))}
                </small>
              </li>
            ))}
          </ul>
          {proved.map((path) => (
            <CodeOf
              key={path}
              part={{ kind: "proof_file", task: id, path }}
              text={files[path] ?? ""}
              document={document}
              chosen={chosenIn(blockOf("proof_file", path))}
            />
          ))}
        </section>
      ) : null}
      {changes.length > 0 ? (
        <section>
          <h3>What it changes</h3>
          {changes.map((change) => (
            <PlannedChange
              key={change.at}
              task={id}
              change={change}
              document={document}
              chosen={chosenIn(blockOf("change", change.at))}
            />
          ))}
        </section>
      ) : null}
      {about.length > 0 ? (
        <section>
          <h3>Findings</h3>
          {about.map((finding) => (
            <FindingRow key={finding.id} finding={finding} />
          ))}
        </section>
      ) : null}
      <Items title="What it keeps true" items={invariants} />
      <Items title="Where it may write" items={task.scope} code />
      <Items title="What it waits for" items={waits.map((one) => titles.get(one) ?? one)} />
      <Items title="What it uses" items={uses} code />
      {task.notes ? (
        <section>
          <h3>For its agent</h3>
          <p>
            <PlainText text={task.notes} />
          </p>
        </section>
      ) : null}
    </>
  );
}

type Criterion = TaskItem["criteria"][number];

function commandOf(criterion: Criterion): string {
  if ("cmd" in criterion) return criterion.cmd;
  if ("run" in criterion) return criterion.run;
  return `no ${criterion.gone} in ${criterion.in}`;
}

const ON_THE_BASE: Readonly<Record<string, string>> = {
  pending: "Nobody has judged it yet",
  red: "Fails before the work",
  green: "Passes before the work",
  skipped: "Skipped before the work",
  no_result: "Gave no result before the work",
};

function baseSays(judged: BaseCriterionView | undefined): string {
  if (!judged) return "";
  const says = ON_THE_BASE[judged.base_status] ?? judged.base_status;
  return judged.is_guard ? `${says}, and has to keep passing` : says;
}

/** Whether a finding is on the task, or on a file it touches. */
function isOf(location: string | null | undefined, { id, changes = [], scope }: TaskItem): boolean {
  const at = location?.trim();
  if (!at) return false;
  if (at === id || at === `task:${id}`) return true;
  if (at.startsWith(`task:${id}:`) || at.startsWith(`task:${id}/`)) return true;
  const file = at.replace(/:\d+(?:-\d+)?$/, "");
  return changes.some((change) => change.at === file) || scope.includes(file);
}

function PlannedChange({
  task,
  change: { at, code, what },
  document,
  chosen,
}: {
  task: string;
  change: TaskChange;
  document: string;
  chosen: Chosen | null;
}) {
  return (
    <>
      <p>
        <code>{at}</code>
      </p>
      {/* A change with no code is quoted by its own words. */}
      {code ? (
        <p>
          <PlainText text={what} />
        </p>
      ) : null}
      <CodeOf
        part={{ kind: "change", task, path: at }}
        text={code || what}
        document={document}
        chosen={chosen}
      />
    </>
  );
}

function CodeOf({
  part,
  text,
  document,
  chosen,
}: {
  part: { kind: "change" | "proof_file"; task: string; path: string };
  text: string;
  document: string;
  chosen: Chosen | null;
}) {
  const { kind, path } = part;
  const rows = useMemo(
    () => (kind === "change" ? rowsOfPlannedCode(text) : rowsOfText(text)),
    [kind, text],
  );
  return (
    <QuotableCode
      path={path}
      rows={rows}
      folds={kind === "change" ? "unchanged" : "helpers"}
      part={part}
      document={document}
      block={blockOf(kind, path)}
      chosen={chosen}
    />
  );
}

function Items({
  title,
  items,
  code = false,
}: {
  title: string;
  items: readonly string[];
  code?: boolean;
}) {
  if (items.length === 0) return null;
  return (
    <section>
      <h3>{title}</h3>
      <ul className="run-items">
        {items.map((item) => (
          <li key={item}>{code ? <code>{item}</code> : <PlainText text={item} />}</li>
        ))}
      </ul>
    </section>
  );
}
