// The fields where a person writes dollars and tokens: a limit, or the price of a model.

import { type ReactNode, useId } from "react";
import type { AmountKind } from "../lib/amounts";

const box =
  "flex min-h-11 items-center gap-1.5 rounded-md border border-border-default bg-surface-base px-2.5 text-label text-ink-primary focus-within:border-border-focus focus-within:outline-2 focus-within:outline-border-focus has-aria-invalid:border-tone-danger-border has-disabled:opacity-60 sm:min-h-9 pointer-coarse:min-h-11";

interface AmountInputProps {
  /** The line it is in, which who hears the field gets before its label. */
  row: string;
  label: string;
  kind: AmountKind;
  value: string;
  /** What an empty field means: the amount another layer sets, or `No limit`. */
  placeholder?: string | undefined;
  error?: ReactNode;
  disabled?: boolean | undefined;
  describedBy?: string | undefined;
  /** Gets the amount with the sign of its dollar, and an empty text for an empty field. */
  onChange: (value: string) => void;
}

/**
 * One amount. The sign of the dollar stands outside of the text, so a person writes `25`. The box
 * has the border and the focus of the field: a page that draws its own on every `input` leaves
 * `.amount-text` out.
 */
export function AmountInput({
  row,
  label,
  kind,
  value,
  placeholder,
  error,
  disabled,
  describedBy,
  onChange,
}: AmountInputProps) {
  const id = useId();
  const unsigned = (text: string) => (kind === "money" ? text.replace(/^\s*\$\s*/, "") : text);
  return (
    <div className="min-w-0 space-y-1">
      <label htmlFor={id} className="block text-caption text-ink-muted">
        <span className="sr-only">{row}: </span>
        {label}
      </label>
      <div className={box}>
        {kind === "money" ? (
          <span aria-hidden="true" className="text-ink-muted">
            $
          </span>
        ) : null}
        <input
          id={id}
          type="text"
          inputMode={kind === "money" ? "decimal" : "text"}
          autoComplete="off"
          className="amount-text w-full min-w-0 bg-transparent py-2 tabular-nums outline-none placeholder:text-ink-muted"
          value={unsigned(value)}
          placeholder={placeholder === undefined ? undefined : unsigned(placeholder)}
          disabled={disabled}
          aria-invalid={error ? true : undefined}
          aria-describedby={
            [describedBy, error ? `${id}-error` : null].filter(Boolean).join(" ") || undefined
          }
          onChange={(e) => {
            const text = unsigned(e.currentTarget.value);
            onChange(kind === "money" && text.trim() ? `$${text}` : text);
          }}
        />
      </div>
      {error ? (
        <div id={`${id}-error`} role="alert" className="text-caption text-tone-danger-fg">
          {error}
        </div>
      ) : null}
    </div>
  );
}

/** One line: what it is and what an empty field means, its fields, and what is drawn under them. */
export function AmountRow({
  name,
  about,
  fields,
  isWide = false,
  children,
}: {
  name: string;
  about: ReactNode;
  fields: ReactNode;
  /** Whether it has more fields than fit beside its text, as the rates of a model. */
  isWide?: boolean;
  children?: ReactNode;
}) {
  return (
    <div className="@container min-w-0 py-4">
      <div
        className={`grid min-w-0 gap-x-6 gap-y-3 ${isWide ? "" : "@[500px]:grid-cols-[minmax(0,1fr)_264px]"}`}
      >
        <div className="min-w-0 space-y-1">
          <p className="text-label font-semibold text-ink-primary">{name}</p>
          <div className="space-y-1 text-caption text-ink-muted">{about}</div>
        </div>
        <div
          className={`grid min-w-0 grid-cols-2 items-start gap-2 ${isWide ? "@[560px]:grid-cols-5" : ""}`}
        >
          {fields}
        </div>
        {children ? <div className="col-span-full min-w-0">{children}</div> : null}
      </div>
    </div>
  );
}
