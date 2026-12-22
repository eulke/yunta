function isBidiControl(codePoint: number): boolean {
  return (
    codePoint === 0x061c ||
    codePoint === 0x200e ||
    codePoint === 0x200f ||
    (codePoint >= 0x202a && codePoint <= 0x202e) ||
    (codePoint >= 0x2066 && codePoint <= 0x2069)
  );
}

function escapeControlCodeUnit(codeUnit: number): string {
  if (codeUnit === 0x09) return "\\t";
  if (codeUnit === 0x0a) return "\\n";
  if (codeUnit === 0x0d) return "\\r";
  return `\\u${codeUnit.toString(16).padStart(4, "0")}`;
}

/**
 * Renders untrusted input text safely for human review by escaping ASCII C0/C1/DEL controls,
 * line/paragraph separators, bidirectional overrides, and lone surrogates into visible escapes
 * while keeping quotes, equals signs, and regular text verbatim.
 */
export function sanitizeUntrustedText(
  raw: string,
  options: { preserveNewlines: boolean },
): { text: string; escapedControlChars: boolean } {
  let out = "";
  let escapedControlChars = false;
  for (let i = 0; i < raw.length; i += 1) {
    const unit = raw.charCodeAt(i);
    if (unit >= 0xd800 && unit <= 0xdbff) {
      const next = i + 1 < raw.length ? raw.charCodeAt(i + 1) : 0;
      if (next >= 0xdc00 && next <= 0xdfff) {
        out += raw.slice(i, i + 2);
        i += 1;
        continue;
      }
      out += escapeControlCodeUnit(unit);
      escapedControlChars = true;
      continue;
    }
    if (unit >= 0xdc00 && unit <= 0xdfff) {
      out += escapeControlCodeUnit(unit);
      escapedControlChars = true;
      continue;
    }
    if (unit === 0x0a && options.preserveNewlines) {
      out += "\n";
      continue;
    }
    if (
      unit <= 0x1f ||
      (unit >= 0x7f && unit <= 0x9f) ||
      unit === 0x2028 ||
      unit === 0x2029 ||
      isBidiControl(unit)
    ) {
      out += escapeControlCodeUnit(unit);
      escapedControlChars = true;
      continue;
    }
    out += raw.charAt(i);
  }
  return { text: out, escapedControlChars };
}

export function getOperationInputEntries(
  inputs: Readonly<Record<string, string>> | null | undefined,
): Array<[string, string]> {
  if (!inputs) return [];
  return Object.entries(inputs).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
}

export function operationInputsSignature(
  inputs: Readonly<Record<string, string>> | null | undefined,
): string {
  return JSON.stringify(getOperationInputEntries(inputs));
}

export function OperationInputs({
  inputs,
  title = "Submitted operation inputs",
  description,
  compact = false,
}: {
  inputs: Readonly<Record<string, string>> | null | undefined;
  title?: string;
  description?: string;
  compact?: boolean;
}) {
  const entries = getOperationInputEntries(inputs);
  if (entries.length === 0) {
    return null;
  }

  let anyEscapedControls = false;
  const formatted = entries.map(([rawKey, rawValue]) => {
    const key = sanitizeUntrustedText(rawKey, { preserveNewlines: false });
    const value = sanitizeUntrustedText(rawValue, { preserveNewlines: true });
    if (key.escapedControlChars || value.escapedControlChars) {
      anyEscapedControls = true;
    }
    return {
      rawKey,
      keyText: key.text,
      valueText: value.text,
      isEmpty: rawValue.length === 0,
    };
  });

  return (
    <section
      aria-label={title}
      className={`min-w-0 rounded-sm border border-tone-warning-border bg-surface-subtle ${
        compact ? "p-2.5 space-y-2" : "p-3 space-y-2.5"
      }`}
    >
      <div className="space-y-0.5">
        <div className="flex flex-wrap items-baseline justify-between gap-2">
          <h3 className="text-caption font-medium text-ink-primary">{title}</h3>
          <span className="text-caption text-ink-muted tabular-nums">
            {formatted.length} {formatted.length === 1 ? "input" : "inputs"} · read-only
          </span>
        </div>
        {description ? <p className="text-caption text-ink-muted">{description}</p> : null}
      </div>

      <dl
        className={`min-w-0 space-y-2 text-caption ${
          compact ? "max-h-44 overflow-y-auto pr-0.5" : ""
        }`}
      >
        {formatted.map((entry) => (
          <div
            key={entry.rawKey}
            className="min-w-0 rounded-xs border border-border-subtle bg-surface-base/70 p-2"
          >
            <dt
              dir="ltr"
              className="min-w-0 font-mono font-medium text-ink-muted break-all [unicode-bidi:isolate]"
            >
              {entry.keyText}
            </dt>
            <dd
              dir="ltr"
              className={`mt-1 min-w-0 font-mono text-ink-primary whitespace-pre-wrap break-all [unicode-bidi:isolate] overflow-y-auto ${
                compact ? "max-h-24" : "max-h-40"
              }`}
            >
              {entry.isEmpty ? (
                <span className="italic text-ink-muted">(empty)</span>
              ) : (
                entry.valueText
              )}
            </dd>
          </div>
        ))}
      </dl>

      {anyEscapedControls ? (
        <p className="text-caption text-tone-warning-fg">
          Control characters are shown as escape sequences.
        </p>
      ) : null}
    </section>
  );
}
