import { ChevronDown } from "lucide-react";
import { useRef } from "react";
import { Filled } from "../../../components/count/Total";
import { breakdownOf, TASKS } from "../../../lib/breakdown";
import { shortCommit } from "../../../lib/format";
import { type Marked, marked, markOf } from "../../../lib/marks";
import type { PlanChoice, ThreadEntry, ThreadTask } from "../../../protocol/generated";
import { useRunPlan } from "../../../protocol/queries";
import { ChoiceWords } from "../evidence/ChoiceWords";
import { proofsOf } from "../evidence/evidence";
import { type Plan, restSays } from "../evidenceWords";
import { PlainText } from "../PlainText";
import { useRunScreen } from "../runScreen";
import { taskStands } from "../runView";
import { planSays } from "../runWindow";
import { useRun } from "../useLiveRun";
import { Fact } from "./Fact";
import { Mark } from "./Mark";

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
  const { live, open } = useRunScreen();
  const run = useRun(live);
  const { standing, round, headline, document, decision } = plan;
  const title = planSays(standing, round);
  if (standing === "replaced" && !stays) {
    return <Fact mark={markOf("PlanStanding", standing)}>{title}</Fact>;
  }
  const tasks = plan.tasks.map((task) => ({
    task,
    stands: run ? taskStands(run, task.state) : marked("TaskState", task.state),
  }));
  const cameBefore = standing !== "replaced" && round > 1 ? decision : null;
  // Once it is being built, how it goes says more than how it reads. What changed in this round
  // stays one press away.
  const isCounted = standing === "building" || standing === "built";
  const says = isCounted ? (cameBefore ? `round ${round}` : null) : headline;
  return (
    <section className="run-card" aria-label={title}>
      <header>
        <h2>{title}</h2>
        {isCounted ? (
          <Filled counts={breakdownOf(tasks.map(({ stands }) => stands))} noun={TASKS} />
        ) : null}
        {standing === "replaced" || says === null ? null : cameBefore ? (
          <button
            type="button"
            className="run-link"
            title="What changed since the round before"
            onClick={() => open({ kind: "round", decision: cameBefore })}
          >
            {says}
          </button>
        ) : (
          <span>{says}</span>
        )}
      </header>
      {plan.summary ? (
        <p>
          <PlainText text={plan.summary} />
        </p>
      ) : null}
      {tasks.map(({ task, stands }, at) => (
        <TaskRow key={task.id} document={document} task={task} of={stands} number={at + 1} />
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
  of,
  number,
}: {
  document: string;
  task: ThreadTask;
  of: Marked;
  number: number;
}) {
  const { open } = useRunScreen();
  const { state, change } = task;
  const worker = state.kind === "running" ? (task.by ?? null) : null;
  const at = task.commit ? shortCommit(task.commit) : worker;
  // `changed` stands where the eye goes for what is new; the rest of what a round did reads after.
  const covers = change && change !== "changed" ? change : null;
  return (
    <button
      type="button"
      className="run-row"
      onClick={() => open({ kind: "task", document, task: task.id })}
    >
      {of.mark === "not_started" ? <span className="run-number">{number}</span> : <Mark of={of} />}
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
  const says = data ? restSays(data) : null;
  if (says === null) return null;
  return (
    <button
      type="button"
      className="run-row run-rest"
      onClick={() => open({ kind: "plan", document, section: null })}
    >
      {says}
    </button>
  );
}
