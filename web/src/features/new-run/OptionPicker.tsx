import { PickerList } from "../../components/Picker";
import type { Draft } from "./draft";
import { fieldId, InputField, wordsId } from "./InputField";
import type { Field, FieldView } from "./newRun";

/** Every input the workflow can do without. */
export function OptionPicker({ draft }: { draft: Draft }) {
  return (
    <>
      <h3>Options</h3>
      <PickerList>
        {draft.model.options().map((view) => (
          <OptionRow key={view.input} draft={draft} view={view} />
        ))}
      </PickerList>
    </>
  );
}

function OptionRow({ draft, view }: { draft: Draft; view: FieldView }) {
  const field: Field = { kind: "input", name: view.input };
  const words =
    view.words === null ? null : (
      <p id={wordsId(field)} className="picker-words">
        {view.words}
      </p>
    );
  if (view.control.kind === "checkbox") {
    return (
      <label className="picker-check" htmlFor={fieldId(field)}>
        <InputField draft={draft} view={view} />
        <b>{view.label}</b>
        {words}
      </label>
    );
  }
  return (
    <div className="picker-set" data-control={view.control.kind}>
      <label htmlFor={fieldId(field)}>{view.label}</label>
      <InputField draft={draft} view={view} />
      {view.control.kind === "choice" && view.description ? (
        <small>{view.description}</small>
      ) : null}
      {words}
    </div>
  );
}
