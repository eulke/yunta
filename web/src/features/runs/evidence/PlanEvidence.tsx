import { memo, type ReactNode, useLayoutEffect, useMemo, useRef } from "react";
import { rowsOfPlannedCode } from "../../../lib/diff";
import type { Part, PlanShape, RunPlan, ThreadEntry } from "../../../protocol/generated";
import { useRunPlan } from "../../../protocol/queries";
import { PlainText } from "../PlainText";
import { useRunScreen } from "../runScreen";
import type { Plan } from "../thread/PlanCard";
import { ChoiceWords } from "./ChoiceWords";
import { type Chosen, type PlanSection, proofsOf } from "./evidence";
import { NotesOn, PlaceActs } from "./PlaceActs";
import { QuotableCode } from "./QuotableCode";
import { Reading } from "./Reading";

/** What a plan says besides its tasks: how it works, what it leaves out, what can go wrong. */
export const PlanEvidence = memo(function PlanEvidence({
  plan: { document, choices, tasks },
  preparedBy,
  section,
  chosen,
}: {
  plan: Plan;
  preparedBy: string | null;
  /** The one the person asked for, which comes into sight. */
  section: PlanSection | null;
  chosen: Chosen | null;
}) {
  const { live } = useRunScreen();
  const query = useRunPlan(live.model.id, document, proofsOf(tasks));
  return (
    <Reading query={query} what="the plan">
      {({ plan, ...proofs }) => {
        const { design, description, shapes = [], risks = [], out_of_scope: left = [] } = plan;
        const asked = (one: PlanSection) => one === section;
        const items = (one: "risks" | "out_of_scope", all: readonly string[]) => (
          <Items
            document={document}
            section={one}
            items={all}
            chosen={section === one && !chosen?.block ? chosen : null}
          />
        );
        return (
          <>
            <Section title="How it works" asked={asked("design")} empty={!design && !description}>
              {[description, design].map((text) =>
                text ? (
                  <p key={text}>
                    <PlainText text={text} />
                  </p>
                ) : null,
              )}
              <NotesOn part={{ kind: "plan" }} />
              <PlaceActs
                place={{
                  part: { kind: "plan" },
                  passage: null,
                  document,
                  removed: false,
                  words: design || description || plan.summary,
                }}
              />
            </Section>
            <Section title="Shapes" empty={shapes.length === 0}>
              {shapes.map((shape) => (
                <Shape key={shape.name} document={document} shape={shape} chosen={chosen} />
              ))}
            </Section>
            <Section
              title="Choices made for you"
              asked={asked("choices")}
              empty={choices.length === 0}
            >
              {choices.map((choice) => (
                <div key={choice.id} className="run-choice-whole">
                  <small>{choice.question}</small>
                  <strong>{choice.choice}</strong>
                  <ChoiceWords document={document} choice={choice} />
                </div>
              ))}
            </Section>
            <Section title="Out of scope" asked={asked("out_of_scope")} empty={left.length === 0}>
              {items("out_of_scope", left)}
            </Section>
            <Section title="Risks" asked={asked("risks")} empty={risks.length === 0}>
              {items("risks", risks)}
            </Section>
            <Section title="Its proofs">
              <p>{proofsSay(plan.tasks, proofs)}</p>
            </Section>
            {preparedBy ? <p className="run-quiet">Prepared by {preparedBy}</p> : null}
          </>
        );
      }}
    </Reading>
  );
});

/** Who wrote the plan of `entry`: the last step of its node before it. */
export function preparedBy(entries: readonly ThreadEntry[], plan: Plan): string | null {
  const at = entries.findIndex(({ body }) => body === plan);
  const wrote = entries
    .slice(0, at)
    .findLast(({ body }) => body.kind === "step" && body.node === plan.node);
  return wrote?.body.kind === "step" ? (wrote.body.by ?? null) : null;
}

function proofsSay(tasks: RunPlan["plan"]["tasks"], { base_criteria }: Omit<RunPlan, "plan">) {
  const proven = tasks.filter(({ criteria, unproven }) => criteria.length > 0 && !unproven).length;
  const says = `${proven} of ${tasks.length} ${tasks.length === 1 ? "task has" : "tasks have"} a proof.`;
  const count = (status: string) =>
    base_criteria.filter(({ base_status }) => base_status === status).length;
  const known = [
    [count("red"), "fail before the work"],
    [count("green"), "pass before it"],
    [count("pending"), "wait for somebody to judge them"],
  ] as const;
  const told = known.filter(([some]) => some > 0).map(([some, words]) => `${some} ${words}`);
  return told.length > 0 ? `${says} Of their checks, ${told.join(", ")}.` : says;
}

function Section({
  title,
  asked = false,
  empty = false,
  children,
}: {
  title: string;
  asked?: boolean;
  empty?: boolean;
  children: ReactNode;
}) {
  const section = useRef<HTMLElement>(null);
  useLayoutEffect(() => {
    if (asked) section.current?.scrollIntoView?.({ block: "start" });
  }, [asked]);
  if (empty) return null;
  return (
    <section ref={section}>
      <h3>{title}</h3>
      {children}
    </section>
  );
}

/** What a plan lists, one line each. The one a person points at offers what to do with it. */
function Items({
  document,
  section,
  items,
  chosen,
}: {
  document: string;
  section: "risks" | "out_of_scope";
  items: readonly string[];
  chosen: Chosen | null;
}) {
  const { open } = useRunScreen();
  const part: Part = { kind: section };
  return (
    <ul className="run-items">
      {items.map((item, at) => {
        const passage = { start: at + 1, end: at + 1 };
        const isChosen = chosen?.passage.start === at + 1;
        return (
          <li key={item}>
            <button
              type="button"
              aria-pressed={isChosen}
              onClick={() =>
                open({ kind: "plan", document, section }, isChosen ? null : { block: "", passage })
              }
            >
              <PlainText text={item} />
            </button>
            <NotesOn part={part} passage={passage} />
            {isChosen ? (
              <PlaceActs place={{ part, passage, document, removed: false, words: item }} />
            ) : null}
          </li>
        );
      })}
    </ul>
  );
}

/** A type or a signature the plan fixes, for its tasks to agree on. */
function Shape({
  document,
  shape: { name, file, code },
  chosen,
}: {
  document: string;
  shape: PlanShape;
  chosen: Chosen | null;
}) {
  const rows = useMemo(() => rowsOfPlannedCode(code ?? ""), [code]);
  const block = `shape:${name}`;
  return (
    <>
      <p>
        <b>{name}</b> in <code>{file}</code>
      </p>
      {code ? (
        <QuotableCode
          path={file}
          rows={rows}
          folds="unchanged"
          part={{ kind: "shape", name }}
          document={document}
          block={block}
          chosen={chosen?.block === block ? chosen : null}
        />
      ) : null}
    </>
  );
}
