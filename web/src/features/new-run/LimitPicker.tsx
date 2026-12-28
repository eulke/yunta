import type { KeyboardEvent } from "react";
import { PastLine } from "../../components/PastUsage";
import { PickerList } from "../../components/Picker";
import { Words } from "../../components/Words";
import type { Draft } from "./draft";
import { fieldId, invalidBy, typesInto, wordsId } from "./InputField";
import type { LimitField } from "./limit";
import type { Field } from "./newRun";

/** What the run may use, by cost and by tokens, over what the last ones used. */
export function LimitPicker({ draft, onDone }: { draft: Draft; onDone: () => void }) {
  const picker = draft.model.limitPicker();
  if (!picker) return null;
  const { title, fields, past } = picker;
  return (
    <>
      <h2>{title}</h2>
      <PickerList>
        {fields.map((view) => (
          <LimitRow key={view.measure} draft={draft} view={view} onDone={onDone} />
        ))}
        {past ? (
          <figure className="past-usage limit-past">
            <PastLine {...past} />
            <figcaption aria-hidden>{past.says}</figcaption>
          </figure>
        ) : null}
      </PickerList>
    </>
  );
}

function LimitRow({
  draft,
  view: { measure, label, text, placeholder, setBy, words },
  onDone,
}: {
  draft: Draft;
  view: LimitField;
  onDone: () => void;
}) {
  const field: Field = { kind: "limit", measure };
  const setById = `${fieldId(field)}-set-by`;
  const closeOnEnter = (event: KeyboardEvent) => {
    const plain = !event.metaKey && !event.ctrlKey && !event.nativeEvent.isComposing;
    if (plain && event.key === "Enter") {
      event.preventDefault();
      onDone();
    }
  };
  return (
    <div className="picker-set limit-field">
      <label htmlFor={fieldId(field)}>{label}</label>
      <input
        type="text"
        inputMode={measure === "cost" ? "decimal" : "text"}
        enterKeyHint="done"
        autoComplete="off"
        spellCheck={false}
        placeholder={placeholder}
        value={text}
        // Whoever opens an amount writes another one, and does not add digits to it.
        onFocus={({ target }) => target.select()}
        onKeyDown={closeOnEnter}
        {...typesInto(draft, field)}
        {...(words === null && setBy !== null ? { "aria-describedby": setById } : null)}
        {...invalidBy(field, words)}
      />
      {words === null && setBy !== null ? <small id={setById}>{setBy}</small> : null}
      <div role="alert">
        {words === null ? null : (
          <p id={wordsId(field)} className="picker-words">
            <Words of={words} />
          </p>
        )}
      </div>
    </div>
  );
}
