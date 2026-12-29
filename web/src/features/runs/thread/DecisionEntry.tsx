import { useState } from "react";
import { Filled } from "../../../components/count/Total";
import type { Noun } from "../../../lib/breakdown";
import { markOf, wordOf } from "../../../lib/marks";
import { type Decision, recoverySays } from "../evidenceWords";
import { OpensChange } from "../Lines";
import { PlainText } from "../PlainText";
import { useRunScreen } from "../runScreen";
import { ANSWER, decisionSays, type QuestionRow } from "../runWindow";
import { useWindow } from "../useLiveRun";
import { Fact } from "./Fact";
import { AnswerBubble } from "./PersonSays";

/**
 * A decision of the run. What an open one asks stands in the box, so the thread shows only its
 * questions and how to recover from a failure. One that is not in the box says here what it asks.
 */
export function DecisionEntry({ decision }: { decision: Decision }) {
  const { state } = decision;
  if (state.kind === "answered" && (state.text || state.notes.length > 0)) {
    return <AnswerBubble state={state} />;
  }
  if (state.kind !== "open") {
    const says = decisionSays(state) ?? "";
    const answer = state.kind === "answered" ? state.answer : "";
    return (
      <Fact mark={markOf("DecisionState", state)}>
        <b>{answer}</b>
        {says.slice(answer.length)}
      </Fact>
    );
  }
  return (
    <>
      <WaitingRow decision={decision} />
      {decision.decision_kind === "questions" ? <Questions decision={decision.decision} /> : null}
      <RecoveryGuide says={recoverySays(decision)} />
    </>
  );
}

function RecoveryGuide({ says }: { says: readonly string[] }) {
  if (says.length === 0) return null;
  return (
    <details className="run-guide">
      <summary>How to recover</summary>
      {says.map((one) => (
        <p key={one}>
          <PlainText text={one} />
        </p>
      ))}
    </details>
  );
}

function WaitingRow({ decision: { decision } }: { decision: Decision }) {
  const { live } = useRunScreen();
  const waiting = useWindow(live).waiting();
  const asked = waiting.find((one) => one.decision === decision);
  if (!asked) return null;
  const { question, detail, caution, notInThePlan, answerable } = asked;
  return (
    <div className="run-card run-waiting">
      <div>
        <strong>
          <PlainText text={question} />
        </strong>
        {detail ? (
          <small>
            <PlainText text={detail} />
          </small>
        ) : null}
        {caution ? (
          <small data-tone="caution">
            <PlainText text={caution} />
          </small>
        ) : null}
        {notInThePlan ? (
          <small data-tone="caution">
            <OpensChange path={notInThePlan.opens} text={notInThePlan.says} />
          </small>
        ) : null}
      </div>
      {answerable ? (
        <button
          type="button"
          className="run-button"
          onClick={() => live.act({ kind: "go_to", decision })}
        >
          {ANSWER}
        </button>
      ) : null}
    </div>
  );
}

const QUESTIONS: Noun = ["question", "questions"];

/** What the run asks before it goes on, answered here and sent from the box. */
function Questions({ decision }: { decision: string }) {
  const { live } = useRunScreen();
  const card = useWindow(live).questions(decision);
  if (!card) return null;
  const answer = (question: string, words: string | null) =>
    live.act({ kind: "answer_question", decision, question, answer: words });
  return (
    <section className="run-card run-questions" aria-label="Questions">
      <header>
        <h2>Questions</h2>
        <Filled
          alone
          counts={card.answered}
          noun={QUESTIONS}
          done={wordOf("DecisionState", "answered")}
        />
      </header>
      {card.rows.map((row) => (
        <Question key={row.id} decision={decision} row={row} onAnswer={answer} />
      ))}
    </section>
  );
}

/**
 * An answer in the person's words. Without them what the agent assumed stands, and it stays out of
 * the text while they write: emptied to write something else, it would come back under their hand.
 */
function AnswerText({
  id,
  answer,
  onAnswer,
}: {
  id: string;
  answer: string;
  onAnswer: (words: string | null) => void;
}) {
  const [emptied, setEmptied] = useState(false);
  return (
    <input
      id={id}
      type="text"
      value={emptied ? "" : answer}
      placeholder={emptied ? answer : ""}
      onChange={({ target }) => {
        setEmptied(target.value === "");
        onAnswer(target.value || null);
      }}
      onBlur={() => setEmptied(false)}
    />
  );
}

function Question({
  decision,
  row: { id, text, control, answer, says },
  onAnswer,
}: {
  decision: string;
  row: QuestionRow;
  onAnswer: (question: string, words: string | null) => void;
}) {
  const name = `question-${decision}-${id}`;
  if (control.kind === "text") {
    return (
      <div className="run-question">
        <label htmlFor={name}>{text}</label>
        <small>{says}</small>
        <AnswerText id={name} answer={answer} onAnswer={(words) => onAnswer(id, words)} />
      </div>
    );
  }
  const values =
    control.kind === "choice"
      ? control.values.map((value) => [value, value] as const)
      : ([
          ["true", "Yes"],
          ["false", "No"],
        ] as const);
  return (
    <fieldset className="run-question">
      <legend>{text}</legend>
      <small>{says}</small>
      <div className="run-values">
        {values.map(([value, label]) => (
          <label key={value}>
            <input
              type="radio"
              name={name}
              checked={answer === label}
              // A second press on the answer takes it back, as emptying a text does.
              onClick={() => answer === label && onAnswer(id, null)}
              onChange={() => onAnswer(id, value)}
            />
            <span>{label}</span>
          </label>
        ))}
      </div>
    </fieldset>
  );
}
