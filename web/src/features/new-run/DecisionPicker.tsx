import { PickerList, RadioRow, RadioRows, SelectOf } from "../../components/Picker";
import type { Draft } from "./draft";
import { DECIDE_EARLY } from "./newRun";

/** When the run asks, and the gates a person can answer before it starts. */
export function DecisionPicker({ draft }: { draft: Draft }) {
  const { whenToAsk, early } = draft.model.decisionPicker();
  return (
    <>
      <h3>Decisions</h3>
      <PickerList>
        <RadioRows label="When to ask">
          {whenToAsk.map(({ atEveryGate, label, detail, picked }) => (
            <RadioRow
              key={label}
              label={label}
              detail={detail}
              picked={picked}
              onPick={() => draft.act({ kind: "ask_at_every_gate", on: atEveryGate })}
            />
          ))}
        </RadioRows>
        {early.length > 0 ? (
          <>
            <hr />
            <p className="picker-heading">{DECIDE_EARLY}</p>
            {early.map(({ gate, question, unanswered, answers, answer, off }) => (
              <div className="picker-set" key={gate}>
                <span>{question}</span>
                <SelectOf
                  label={question}
                  value={answer ?? ""}
                  changed={answer !== null}
                  disabled={off}
                  choices={[
                    { value: "", label: unanswered },
                    ...answers.map(({ id, label }) => ({ value: id, label })),
                  ]}
                  onPick={(id) => draft.act({ kind: "decide", gate, answer: id || null })}
                />
              </div>
            ))}
          </>
        ) : null}
      </PickerList>
    </>
  );
}
