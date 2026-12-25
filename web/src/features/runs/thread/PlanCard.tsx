import { ChevronDown } from "lucide-react";
import { useRef } from "react";
import { shortCommit } from "../../../lib/format";
import type {
  PlanChoice,
  ThreadEntry,
  ThreadEntryBody,
  ThreadTask,
} from "../../../protocol/generated";
import { useRunPlan } from "../../../protocol/queries";
import { ChoiceWords } from "../evidence/ChoiceWords";
import { proofsOf } from "../evidence/evidence";
import { PlainText } from "../PlainText";
import { useRunScreen } from "../runScreen";
import { planSays } from "../runWindow";
import { Fact } from "./Fact";
import { Mark } from "./Mark";

export type Plan = Extract<ThreadEntryBody, { kind: "plan" }>;

/**
 * A plan with the state of its tasks. One that another round replaced is a line, unless it `stays`
 * for a person who reads it.
 */
export function PlanCard({
  entry,
  plan,
  rows,
  stays,
}: {
  entry: ThreadEntry;
  plan: Plan;
  rows: ReadonlyMap<string, boolean>;
  stays: boolean;
}) {
  const { open } = useRunScreen();
  const { standing, round, headline, document, decision } = plan;
  const title = planSays(standing, round);
  if (standing === "replaced" && !stays) return <Fact text={title} tone="neutral" />;
  return (
    <section className="run-card" aria-label={title}>
      <header>
        <h2>{title}</h2>
        {standing === "replaced" ? null : round > 1 && decision ? (
          <button
            type="button"
            className="run-link"
            title="What changed since the round before"
            onClick={() => open({ kind: "round", decision })}
          >
            {headline}
          </button>
        ) : (
          <span>{headline}</span>
        )}
      </header>
      {plan.summary ? (
        <p>
          <PlainText text={plan.summary} />
        </p>
      ) : null}
      {plan.tasks.map((task, at) => (
        <TaskRow key={task.id} document={document} task={task} number={at + 1} />
      ))}
      {plan.choices.length > 0 ? <h3>Choices made for you</h3> : null}
      {plan.choices.map((choice) => (
        <ChoiceRow
          key={choice.id}
          id={`${entry.id}/choice:${choice.id}`}
          document={document}
          choice={choice}
          open={rows.get(`${entry.id}/choice:${choice.id}`) ?? false}
        />
      ))}
      <RestOfThePlan document={document} proofs={proofsOf(plan.tasks)} />
    </section>
  );
}

function TaskRow({
  document,
  task,
  number,
}: {
  document: string;
  task: ThreadTask;
  number: number;
}) {
  const { open } = useRunScreen();
  const { state, change } = task;
  const worker = state === "working" ? (task.by ?? null) : null;
  const at = task.commit ? shortCommit(task.commit) : worker;
  // `changed` stands where the eye goes for what is new; the rest of what a round did reads after.
  const covers = change && change !== "changed" ? change : null;
  return (
    <button
      type="button"
      className="run-row"
      onClick={() => open({ kind: "task", document, task: task.id })}
    >
      {state === "proposed" || state === "waiting" ? (
        <span className="run-number">{number}</span>
      ) : (
        <Mark state={state} />
      )}
      <strong>{task.title}</strong>
      <em data-changed={at === null && Boolean(change)}>
        {at === null ? (change ? "changed" : "") : at}
      </em>
      <small>
        {task.paths.length > 0 ? <code>{task.paths.join(", ")}</code> : null}
        <span>{[task.proof, covers].filter(Boolean).join(" · ")}</span>
      </small>
    </button>
  );
}

function ChoiceRow({
  id,
  document,
  choice,
  open,
}: {
  id: string;
  document: string;
  choice: PlanChoice;
  open: boolean;
}) {
  const { live, fold } = useRunScreen();
  const row = useRef<HTMLButtonElement>(null);
  const press = () => {
    if (!row.current) return;
    fold(id, row.current, !open);
    // Its reason is all there is to read of it, so it counts as opened here too.
    if (!open) live.act({ kind: "opened", part: { kind: "choice", id: choice.id } });
  };
  return (
    <>
      <button
        ref={row}
        type="button"
        className="run-row run-choice"
        aria-expanded={open}
        onClick={press}
      >
        <small>{choice.question}</small>
        <strong>{choice.choice}</strong>
        <ChevronDown aria-hidden className="run-chevron" />
      </button>
      {open ? <ChoiceWords document={document} choice={choice} /> : null}
    </>
  );
}

/** What else the plan says: how it works, its risks, what it leaves out. */
function RestOfThePlan({ document, proofs }: { document: string; proofs: string }) {
  const { live, open } = useRunScreen();
  const { data } = useRunPlan(live.model.id, document, proofs);
  if (!data) return null;
  const { design, description, risks = [], out_of_scope: left = [] } = data.plan;
  const says = [
    design || description ? "How it works" : null,
    risks.length > 0 ? `${risks.length} ${risks.length === 1 ? "risk" : "risks"}` : null,
    left.length > 0 ? `${left.length} left out` : null,
  ].filter(Boolean);
  if (says.length === 0) return null;
  return (
    <button
      type="button"
      className="run-row run-rest"
      onClick={() => open({ kind: "plan", document, section: null })}
    >
      {says.join(" · ")}
    </button>
  );
}
