import { useState } from "react";
import type { ThreadEntryBody } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { useRunScreen } from "../runScreen";
import { ANSWER, decisionSays, type QuestionRow } from "../runWindow";
import { useWindow } from "../useLiveRun";
import { Fact } from "./Fact";
import { AnswerBubble } from "./PersonSays";

type Decision = Extract<ThreadEntryBody, { kind: "decision" }>;

/**
 * A decision of the run. What an open one asks stands in the box, so the thread shows only its
 * questions, how to recover from a failure, or the way to it while another one is in the box.
 */
export function DecisionEntry({ decision }: { decision: Decision }) {
  const { state } = decision;
  if (state.kind === "answered" && (state.text || state.notes.length > 0)) {
    return <AnswerBubble state={state} />;
  }
  if (state.kind !== "open") {
    return (
      <Fact
        text={decisionSays(state) ?? ""}
        tone={state.kind === "answered" ? "good" : "neutral"}
        {...(state.kind === "answered" ? { name: state.answer } : {})}
      />
    );
  }
  return (
    <>
      <WaitingRow decision={decision} />
      {decision.decision_kind === "questions" ? <Questions decision={decision.decision} /> : null}
      {decision.decision_kind === "failure" ? <RecoveryGuide /> : null}
    </>
  );
}

/** How to go on while a failure waits, and where to try it without spending anything. */
function RecoveryGuide() {
  return (
    <details className="run-guide">
      <summary>How to recover</summary>
      <p>To change the code, answer with what should change, or stop the run and start over.</p>
      <p>
        <code>yunta practice --failure</code> practices it in a project of its own, with no
        provider.
      </p>
    </details>
  );
}

function WaitingRow({ decision: { decision, question, detail, caution } }: { decision: Decision }) {
  const { live } = useRunScreen();
  const model = useWindow(live);
  if (!model.waiting().some((one) => one.decision === decision)) return null;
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
      </div>
      <button
        type="button"
        className="run-button"
        onClick={() => live.act({ kind: "go_to", decision })}
      >
        {ANSWER}
      </button>
    </div>
  );
}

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
        <span>{card.answered}</span>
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
