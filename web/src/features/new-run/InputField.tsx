import { GrowingText } from "../../components/WritingBox";
import type { Draft } from "./draft";
import type { Field, FieldView } from "./newRun";
import { SelectOf } from "./Picker";

/** The id of the control that holds `field`, on the box or in a picker. */
export function fieldId(field: Field): string {
  return field.kind === "text" ? "new-run-text" : `new-run-input-${field.name}`;
}

/** The id of the words that say what is wrong with `field`. */
export function wordsId(field: Field): string {
  return `${fieldId(field)}-words`;
}

/** Ties a field to the words that say what is wrong with it. */
export function invalidBy(field: Field, words: string | null) {
  return words === null
    ? {}
    : {
        "aria-invalid": true,
        "aria-errormessage": wordsId(field),
        "aria-describedby": wordsId(field),
      };
}

/** What a person types into: every key goes to the draft, and so does leaving. */
export function typesInto(draft: Draft, field: Field) {
  return {
    id: fieldId(field),
    // Never `disabled`, which would close the on-screen keyboard as the start begins.
    readOnly: draft.model.isStarting(),
    onChange: (event: { target: { value: string } }) =>
      draft.act({ kind: "type", field, text: event.target.value }),
    onBlur: () => draft.act({ kind: "leave_field" }),
  };
}

/** The control of one declared input. Its label is its row's to paint. */
export function InputField({ draft, view }: { draft: Draft; view: FieldView }) {
  const { model } = draft;
  const field: Field = { kind: "input", name: view.input };
  const declared = model.report()?.inputs?.find((input) => input.name === view.input);
  const invalid = invalidBy(field, view.words);
  switch (view.control.kind) {
    case "short_text":
      return (
        <input
          type="text"
          autoComplete="off"
          spellCheck={false}
          inputMode={declared?.kind.type === "int" ? "numeric" : undefined}
          placeholder={view.description ?? undefined}
          value={view.text}
          {...typesInto(draft, field)}
          {...invalid}
        />
      );
    case "long_text":
      return (
        <GrowingText
          spellCheck={false}
          placeholder={view.description ?? undefined}
          value={view.text}
          {...typesInto(draft, field)}
          {...invalid}
        />
      );
    case "choice": {
      const unset = view.text === "" || (declared !== undefined && declared.default == null);
      return (
        <SelectOf
          id={fieldId(field)}
          label={view.label}
          value={view.text}
          disabled={model.isStarting()}
          invalid={view.words === null ? undefined : wordsId(field)}
          choices={[...(unset ? [{ value: "", label: "Select…" }] : []), ...view.control.choices]}
          onPick={(value) => draft.act({ kind: "choose", input: view.input, value })}
        />
      );
    }
    case "checkbox":
      return (
        <input
          id={fieldId(field)}
          type="checkbox"
          checked={view.text === "true"}
          disabled={model.isStarting()}
          onChange={(event) =>
            draft.act({ kind: "choose", input: view.input, value: String(event.target.checked) })
          }
          {...invalid}
        />
      );
  }
}
