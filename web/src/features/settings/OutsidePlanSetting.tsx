import { RotateCcw } from "lucide-react";
import { useId, useState } from "react";
import { Button } from "../../components/ui";
import type { ConfigField, LeewayChoice, LeewaySetting } from "../../protocol/generated";
import { Cases } from "../outside-plan/Cases";
import { Ways } from "../outside-plan/Ways";
import { casesOf, saysTheSame, valueFrom, type WrittenCases, wayOf } from "../outside-plan/written";
import { FieldIssueText } from "./SettingsValues";
import { at, type Change, useFieldValidation } from "./useSettingsForm";

/**
 * How far a step goes by itself, for one layer. The daemon words it whole and says what is picked,
 * so this holds only what is not a value yet: a line with nothing written, and the cases of the
 * options a person went through, which come back with them.
 */
export function OutsidePlanSetting({
  field: { path, label },
  leeway: { whom, locked, note, status, reset, options },
  values,
  change,
}: {
  field: Pick<ConfigField, "path" | "label">;
  leeway: LeewaySetting;
  values: unknown;
  change: Change;
}) {
  const id = useId();
  const { input, issue, reject, resolve } = useFieldValidation(path);
  const [kept, keep] = useState<Readonly<Record<string, WrittenCases>>>({});
  const value = at(values, path);
  const raw = input?.raw;
  const draft = typeof raw === "object" && "key" in raw ? raw : null;
  const picked = draft
    ? options.find(({ key }) => key === draft.key)
    : (wayOf(options, value) ?? options.find((option) => option.picked));
  const isSetHere = draft !== null || value !== undefined;

  const shown = (way: LeewayChoice): WrittenCases => {
    if (draft?.key === way.key) return draft;
    const [held, written] = [casesOf(way, value), kept[way.key]];
    return written && saysTheSame(way, written, held) ? written : held;
  };
  const write = (way: LeewayChoice, cases: WrittenCases) => {
    keep((old) => ({ ...old, [way.key]: cases }));
    const next = valueFrom(way, cases);
    if (next === undefined) {
      reject({ label, raw: { ...cases, key: way.key }, message: way.needs ?? "" });
    } else if (wayOf(options, value) === way && saysTheSame(way, cases, casesOf(way, value))) {
      resolve();
    } else change({ op: "set", path, value: next });
  };

  const problem = issue ? (
    <div id={`${id}-error`} role="alert" className="text-caption text-tone-danger-fg">
      <FieldIssueText issue={issue} label={label} />
    </div>
  ) : null;
  const hasCases = (way: LeewayChoice) =>
    way === picked && Boolean(way.places || way.files) && (isSetHere || !way.places?.opens);
  return (
    <div
      data-setting-path={JSON.stringify(path)}
      className="grid min-w-0 gap-3 py-3 lg:grid-cols-[minmax(0,2fr)_minmax(0,3fr)] lg:gap-6"
    >
      <div className="min-w-0 space-y-2 text-caption text-ink-muted">
        <p id={id} className="text-label font-medium text-ink-primary">
          {label}
        </p>
        <p>{whom}</p>
        <p>{locked}</p>
        {note ? <p className="font-medium text-tone-warning-fg">{note}</p> : null}
        <p className={reset ? "text-tone-accent-fg" : "text-ink-body"}>
          {status}
          {reset ? (
            <Button
              size="sm"
              variant="ghost"
              className="ml-1"
              aria-label={`${reset} ${label}`}
              onClick={() => change({ op: "unset", path })}
            >
              <RotateCcw aria-hidden className="size-3" /> {reset}
            </Button>
          ) : null}
        </p>
        <code className="block">{path.join(".")}</code>
      </div>
      <div className="min-w-0 space-y-1">
        <Ways
          labelledBy={id}
          ways={options.map((way) => ({
            ...way,
            picked: way === picked,
            more: hasCases(way) ? (
              <>
                <Cases
                  way={way}
                  written={shown(way)}
                  problem={issue ? `${id}-error` : undefined}
                  onChange={(cases) => write(way, cases)}
                />
                {problem ? <div className="way-problem">{problem}</div> : null}
              </>
            ) : null,
          }))}
          onPick={(key) => {
            const way = options.find((option) => option.key === key);
            if (way) write(way, kept[key] ?? casesOf(way, way.value));
          }}
        />
        {picked && hasCases(picked) ? null : problem}
      </div>
    </div>
  );
}
