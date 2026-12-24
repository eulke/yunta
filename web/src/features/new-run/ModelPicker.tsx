import { Lock } from "lucide-react";
import { useId } from "react";
import type { Draft } from "./draft";
import {
  CHOSEN_BY_STEP,
  MODELS_SCOPE,
  type ModelRow,
  type ModelPicker as Models,
  modelPickerHeading,
  nameAmong,
  type StepModels,
} from "./newRun";
import { PickerList, RadioRow, RadioRows, SelectOf } from "./Picker";

/** The value of the option that stands for models picked step by step. No runner has a space. */
const BY_STEP = "by step";

/** The models of the run: the rows of its only step, or a list for each step. */
export function ModelPicker({
  draft,
  models,
  onPicked,
}: {
  draft: Draft;
  models: Models;
  /** The model of the only step was picked, which leaves nothing else to pick. */
  onPicked: () => void;
}) {
  const pick = (step: string | null, runner: string | null) =>
    draft.act({ kind: "pick_model", step, runner });
  const heading = modelPickerHeading(models);
  return (
    <>
      <h3>{heading}</h3>
      <PickerList>
        {models.kind === "step" ? (
          <RadioRows label={heading}>
            {models.rows.map(({ runner, label, detail, note, picked }) => (
              <RadioRow
                key={runner}
                label={label}
                detail={detail}
                note={note?.words}
                why={note?.why}
                off={note?.kind === "cannot_launch"}
                picked={picked}
                onPick={() => {
                  pick(models.step, runner);
                  onPicked();
                }}
              />
            ))}
          </RadioRows>
        ) : (
          <>
            <div className="picker-set">
              <span>All steps</span>
              <SelectOf
                label="Model for all steps"
                value={models.byStep ? BY_STEP : pickedOf(models.all)}
                changed={!models.all.some((row) => row.runner === null && row.picked)}
                choices={[
                  ...(models.byStep ? [{ value: BY_STEP, label: CHOSEN_BY_STEP }] : []),
                  ...choicesOf(models.all),
                ]}
                onPick={(runner) => pick(null, runner || null)}
              />
            </div>
            <hr />
            {models.steps.map((step) => (
              <StepRow key={step.step} step={step} onPick={(runner) => pick(step.step, runner)} />
            ))}
          </>
        )}
      </PickerList>
      <p className="picker-end">{MODELS_SCOPE}</p>
    </>
  );
}

function StepRow({
  step: { step, models },
  onPick,
}: {
  step: StepModels;
  onPick: (runner: string) => void;
}) {
  const words = useId();
  return (
    <div className="picker-set">
      <span>{step}</span>
      {models.kind === "open" ? (
        <SelectOf
          label={`Model for ${step}`}
          value={pickedOf(models.rows)}
          changed={models.changed}
          describedBy={models.words ? words : undefined}
          choices={choicesOf(models.rows)}
          onPick={onPick}
        />
      ) : (
        <span className="picker-locked">
          <Lock aria-hidden />
          {models.label}
        </span>
      )}
      {models.words ? <small id={words}>{models.words}</small> : null}
    </div>
  );
}

/** The values of a list for `rows`: their runners, and nothing for the workflow's own. */
function choicesOf(rows: readonly ModelRow[]) {
  return rows.map((row) => ({
    value: row.runner ?? "",
    label: nameAmong(row, rows),
    disabled: row.note?.kind === "cannot_launch",
  }));
}

function pickedOf(rows: readonly ModelRow[]): string {
  return rows.find((row) => row.picked)?.runner ?? "";
}
