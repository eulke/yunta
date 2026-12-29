// The settings that share one line, each with its own field: a limit in dollars beside the same limit
// in tokens, or the rates of one model.

import { X } from "lucide-react";
import { useId } from "react";
import { AmountInput, AmountRow } from "../../components/AmountRow";
import { LimitBar } from "../../components/UsageMeter";
import { Button } from "../../components/ui";
import { type AmountKind, amountError, amountOf, isAmount, writeAmount } from "../../lib/amounts";
import type { ConfigField } from "../../protocol/generated";
import { FieldIssueText } from "./SettingsValues";
import { at, type Change, useFieldValidation } from "./useSettingsForm";

/** The fields of a section as a person sees them: the ones that share a row are one line. */
export function linesOf(fields: readonly ConfigField[]): ConfigField[][] {
  const lines: ConfigField[][] = [];
  for (const field of fields) {
    const last = lines.at(-1);
    if (field.row && last?.[0]?.row === field.row) last.push(field);
    else lines.push([field]);
  }
  return lines;
}

export function SettingRow({
  name,
  fields,
  all,
  values,
  change,
}: {
  name: string;
  fields: readonly ConfigField[];
  /** Every field of the form, where the limit of the run is. */
  all: readonly ConfigField[];
  values: unknown;
  change: Change;
}) {
  const aboutId = useId();
  const { shared, own } = descriptionsOf(fields);
  const priced = fields[0]?.path[0] === "prices" ? fields[0].path.slice(0, -1) : null;
  return (
    <AmountRow
      name={name}
      isWide={fields.length > 2}
      about={
        <div id={aboutId} className="space-y-1">
          <p>{shared}</p>
          {fields.map((field, index) => (
            <StateOfField
              key={field.path.join(".")}
              field={field}
              says={own[index] ?? ""}
              value={at(values, field.path)}
            />
          ))}
        </div>
      }
      fields={fields.map((field) => (
        <AmountSetting
          key={field.path.join(".")}
          row={name}
          field={field}
          values={values}
          change={change}
          describedBy={aboutId}
        />
      ))}
    >
      {priced && at(values, priced) !== undefined ? (
        <Button
          size="sm"
          variant="ghost"
          aria-label={`Remove your price of ${name}`}
          onClick={() => change({ op: "unset", path: priced })}
        >
          <X className="size-3.5" /> Remove your price
        </Button>
      ) : (
        shareOfRun(fields, all)
      )}
    </AmountRow>
  );
}

/** What each field says that the others do not, and before it what they all say. */
function descriptionsOf(fields: readonly ConfigField[]) {
  const sentences = fields.map(({ description }) => description.split(/(?<=\.)\s+/));
  const [first = []] = sentences;
  const differs = first.findIndex((sentence, at) =>
    sentences.some((each) => each[at] !== sentence),
  );
  const count = differs < 0 ? first.length : differs;
  return {
    shared: first.slice(0, count).join(" "),
    own: sentences.map((each) => each.slice(count).join(" ")),
  };
}

function StateOfField({
  field: { label, effective, rules },
  says,
  value,
}: {
  field: ConfigField;
  says: string;
  value: unknown;
}) {
  const kind = rules?.quantity;
  if (!isAmount(kind)) return null;
  const holds = effective ? writeAmount(effective, kind) : null;
  const isOther =
    value !== undefined && holds !== null && holds !== writeAmount(String(value), kind);
  const impact = rules?.impact;
  const rest = impact ? says.replace(impact, "").trim() : says;
  if (!impact && !rest && !isOther) return null;
  return (
    <p>
      {label}: {isOther ? `${holds} holds. ` : ""}
      {impact ? <span className="text-tone-warning-fg">{impact} </span> : null}
      {rest}
    </p>
  );
}

function AmountSetting({
  row,
  field: { path, label, effective, rules },
  values,
  change,
  describedBy,
}: {
  row: string;
  field: ConfigField;
  values: unknown;
  change: Change;
  describedBy: string;
}) {
  const { input, issue, reject } = useFieldValidation(path);
  const kind = rules?.quantity;
  if (!isAmount(kind)) return null;
  const value = at(values, path);
  const isPrice = path[0] === "prices";
  const inherited = rules?.inherited ?? (value === undefined ? effective : null);
  return (
    <div data-setting-path={JSON.stringify(path)} className="min-w-0">
      <AmountInput
        row={row}
        label={label}
        kind={kind}
        value={typeof input?.raw === "string" ? input.raw : written(value, kind)}
        placeholder={inherited ? writeAmount(inherited, kind) : isPrice ? "" : emptyMeans(path)}
        describedBy={describedBy}
        error={issue ? <FieldIssueText issue={issue} label={`${row}: ${label}`} /> : undefined}
        onChange={(raw) => {
          if (!raw.trim()) return change({ op: "unset", path });
          const message = amountError(raw, kind, isPrice);
          if (message) reject({ label: `${row}: ${label}`, raw, message });
          else change({ op: "set", path, value: raw });
        }}
      />
    </div>
  );
}

/** A text stays as its author writes it, and a number of a file reads as the product writes one. */
function written(value: unknown, kind: AmountKind): string {
  if (value === undefined || value === null) return "";
  return typeof value === "number" ? writeAmount(String(value), kind) : String(value);
}

const KEPT = "downstream_";

function emptyMeans([, key]: readonly string[]): string {
  return key?.startsWith(KEPT) ? "Nothing" : "No limit";
}

const OF_THE_RUN = [
  ["money", "cost_per_run"],
  ["tokens", "tokens_per_run"],
] as const;

/**
 * How much of the limit of a run another limit of the same run is, one drawn inside the other. In
 * dollars, or in tokens when the run has no limit in dollars.
 */
function shareOfRun(fields: readonly ConfigField[], all: readonly ConfigField[]) {
  if (fields[0]?.path[0] !== "limits") return null;
  for (const [kind, key] of OF_THE_RUN) {
    if (fields.some(({ path }) => path[1] === key)) return null;
    const run = all.find(({ path }) => path[0] === "limits" && path[1] === key)?.effective;
    const part = fields.find(({ rules }) => rules?.quantity === kind);
    const limit = run ? amountOf(run, kind) : undefined;
    const amount = part?.effective ? amountOf(part.effective, kind) : undefined;
    if (!run || !part?.effective || !limit || !amount) continue;
    const isKept = part.path[1]?.startsWith(KEPT);
    const says = `${writeAmount(part.effective, kind)}${isKept ? " kept" : ""} of the run's ${writeAmount(run, kind)}`;
    return (
      <LimitBar
        role="img"
        aria-label={says}
        title={says}
        size="line"
        parts={isKept ? { reserved: amount } : { spent: amount }}
        limit={limit}
        fromEnd={isKept ?? false}
      />
    );
  }
  return null;
}
