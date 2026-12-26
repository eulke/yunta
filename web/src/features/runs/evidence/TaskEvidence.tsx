import { memo } from "react";
import type {
  FindingView,
  RunPlan,
  TaskChange,
  TaskItem,
  ThreadTask,
} from "../../../protocol/generated";
import { useRunPlan } from "../../../protocol/queries";
import { isAbout, proofFilesOf, proofSays, provesOf, SENTENCES, waitsFor } from "../evidenceWords";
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
        {(plan) =>
          planned ? (
            <Planned
              document={document}
              task={planned}
              plan={plan}
              chosen={chosen}
              findings={findings}
            />
          ) : (
            <p className="run-quiet">{SENTENCES.no_task}</p>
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

function Planned({
  document,
  task,
  plan,
  chosen,
  findings,
}: {
  document: string;
  task: TaskItem;
  plan: RunPlan;
  chosen: Chosen | null;
  findings: readonly FindingView[];
}) {
  const { id, changes = [], invariants = [], uses = [] } = task;
  const proves = provesOf(task, plan);
  const proved = proofFilesOf(task, plan);
  const blocks = [
    ...changes.map(({ at }) => blockOf("change", at)),
    ...proved.map((path) => blockOf("proof_file", path)),
  ];
  // Lines with no block are of the first one.
  const chosenIn = (block: string) =>
    chosen && (chosen.block || blocks[0]) === block ? chosen : null;
  const about = findings.filter(({ settled, location }) => !settled && isAbout(location, task));
  return (
    <>
      {proves.length > 0 ? (
        <section>
          <h3>What proves it</h3>
          <ul className="run-items">
            {proves.map(({ proves: says, how, before }) => (
              <li key={`${says}:${how}`}>
                <PlainText text={says} />
                <small>
                  <code>{how}</code>
                </small>
                <small>{before}</small>
              </li>
            ))}
          </ul>
          {proved.map((path) => (
            <CodeOf
              key={path}
              part={{ kind: "proof_file", task: id, path }}
              text={plan.proof_files[path] ?? ""}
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
      <Items title="What it waits for" items={waitsFor(task, plan)} />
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
  return (
    <QuotableCode
      path={path}
      code={{ kind: kind === "change" ? "planned" : "proof", text }}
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
