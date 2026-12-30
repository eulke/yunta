import type { ConnectorOption, ConnectorSettings, ConnectorValue } from "../../protocol/generated";
import { FORM_FIELD_CLASS, FORM_HINT_CLASS, FORM_LABEL_CLASS } from "../workspace/workspaceForms";

type Values = NonNullable<ConnectorSettings["options"]>;

export function Options({
  options,
  values,
  onChange,
}: {
  options: ConnectorOption[];
  values: Values;
  onChange: ((values: Values) => void) | undefined;
}) {
  return (
    <section className="space-y-4 not-first:border-t not-first:border-border-subtle not-first:pt-5">
      <h2 className="text-base font-semibold tracking-tight text-ink-primary">Preferences</h2>
      {options.map(({ key, label, hint, control }) => {
        const id = `connector-preference-${key}`;
        const hintId = hint ? `connector-option-hint-${key}` : undefined;
        const value = values[key] ?? control.default;
        const update = (next: ConnectorValue) => onChange?.({ ...values, [key]: next });
        return (
          <div key={key} className="min-w-0 space-y-1">
            {control.kind === "toggle" ? (
              <label className="flex min-h-6 items-center gap-2 text-label text-ink-primary pointer-coarse:min-h-11">
                <input
                  type="checkbox"
                  className="size-4 shrink-0 accent-tone-accent-fg"
                  disabled={!onChange}
                  checked={value === true}
                  aria-describedby={hintId}
                  onChange={(event) => update(event.target.checked)}
                />
                {label}
              </label>
            ) : (
              <>
                <label className={FORM_LABEL_CLASS} htmlFor={id}>
                  {label}
                </label>
                <select
                  id={id}
                  className={`${FORM_FIELD_CLASS} min-h-10 max-w-[24rem] pointer-coarse:min-h-11 pointer-coarse:text-base`}
                  disabled={!onChange}
                  value={String(value)}
                  aria-describedby={hintId}
                  onChange={(event) => update(event.target.value)}
                >
                  {control.choices.map((choice) => (
                    <option key={choice.value} value={choice.value}>
                      {choice.label}
                    </option>
                  ))}
                </select>
              </>
            )}
            {hint ? (
              <p id={hintId} className={FORM_HINT_CLASS}>
                {hint}
              </p>
            ) : null}
          </div>
        );
      })}
    </section>
  );
}
