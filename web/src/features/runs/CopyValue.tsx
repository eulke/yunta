import { Check, Copy } from "lucide-react";
import { useEffect, useState } from "react";
import { copyText } from "../../lib/ui-helpers";

/** How long a button says `Copied`. */
const COPIED_MS = 2_000;

/** Copies a value. Where the browser refuses, it gives the text to copy by hand. */
export function CopyValue({ value, label }: { value: string; label: string }) {
  const [came, setCame] = useState<"copied" | "refused">();
  useEffect(() => {
    if (came !== "copied") return;
    const timer = setTimeout(() => setCame(undefined), COPIED_MS);
    return () => clearTimeout(timer);
  }, [came]);
  return (
    <>
      <button
        type="button"
        className="run-button run-small"
        onClick={() => {
          void copyText(value).then((copied) => setCame(copied ? "copied" : "refused"));
        }}
      >
        {came === "copied" ? <Check aria-hidden /> : <Copy aria-hidden />}
        {came === "copied" ? "Copied" : label}
      </button>
      {came === "refused" ? (
        <label className="run-by-hand">
          Copy it by hand
          <textarea readOnly value={value} onFocus={({ target }) => target.select()} />
        </label>
      ) : null}
    </>
  );
}
