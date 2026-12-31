import { ChevronLeft, ChevronRight } from "lucide-react";
import { useLayoutEffect, useRef } from "react";
import { PickerList } from "../../components/Picker";
import { Words } from "../../components/Words";
import { AgentName } from "../models/AgentName";
import { ModelList, ModelsFooter } from "../models/ModelList";
import { providerName, spokenModel } from "../models/model";
import { ProviderMark } from "../models/ProviderMark";
import { spokenAgentProfile } from "../models/roleBinding";
import type { Draft } from "./draft";
import {
  BACK_TO_DEFAULTS,
  CHOOSE_BY_STEP,
  type ModelPicker as Models,
  type ModelsAction,
  type StepModels,
  type StepRow,
} from "./newRun";

/** The heading of the rows of a run. One row alone goes by the name of its pill. */
export const MODELS = "Models";

/**
 * The model of each step of the run: the rows of a run with several, and the models of the row a
 * person goes into.
 */
export function ModelPicker({ draft, picker }: { draft: Draft; picker: Models }) {
  /** The row the person was in last, by its label. */
  const left = useRef<string | null>(null);
  const act = (action: ModelsAction) => draft.act({ kind: "models", action });
  if (picker.kind === "steps") {
    return <Steps steps={picker} left={left.current} act={act} />;
  }
  const { title, profile, goesBack, byStep, models } = picker;
  left.current = title;
  return (
    <>
      {goesBack || byStep || profile ? (
        <div className="picker-back step-target">
          {goesBack ? (
            <button
              type="button"
              className="picker-icon"
              aria-label="Back to every step"
              onClick={() => act({ kind: "back" })}
            >
              <ChevronLeft aria-hidden />
            </button>
          ) : null}
          {goesBack && <h2>{title}</h2>}
          {profile && (
            <small data-binding={profile.binding?.source}>
              <AgentName {...profile} />
            </small>
          )}
          {byStep ? (
            <button
              type="button"
              className="picker-link"
              onClick={() => act({ kind: "choose_by_step" })}
            >
              {CHOOSE_BY_STEP}
            </button>
          ) : null}
        </div>
      ) : null}
      <ModelList
        key={title}
        view={models}
        slide={goesBack ? "in" : undefined}
        onAct={(action) => act({ kind: "picker", action })}
        onDone={() => act({ kind: "close" })}
      />
      <ModelsFooter
        footer={models.footer}
        onLook={() => act({ kind: "picker", action: { kind: "look_for_new" } })}
      />
    </>
  );
}

function Steps({
  steps: { all, rows, keep, backToDefaults, footer },
  left,
  act,
}: {
  steps: StepModels;
  /** The label of the row the person comes back from. */
  left: string | null;
  act: (action: ModelsAction) => void;
}) {
  const list = useRef<HTMLDivElement>(null);
  // The control in focus can go with the step it takes: the way back, or the defaults once they
  // are in force. A row split by step leaves its first one in its place.
  useLayoutEffect(() => {
    if (document.activeElement !== document.body) return;
    const shown = [...(list.current?.querySelectorAll<HTMLElement>("[data-steps]") ?? [])];
    const called = (label?: string | null) => shown.find((row) => row.dataset.steps === label);
    const row = called(left) ?? called(left?.split(", ")[0]) ?? shown[0];
    row?.focus({ preventScroll: true });
    row?.scrollIntoView?.({ block: "nearest" });
  });
  const enter = ({ sessions }: StepRow) => act({ kind: "enter", sessions });
  return (
    <>
      <h2>{MODELS}</h2>
      <PickerList data-slide={left === null ? undefined : "out"}>
        <div ref={list}>
          {all ? (
            <>
              <Step row={all} onEnter={() => enter(all)} />
              {keep ? <p className="step-keep">{keep}</p> : null}
              <hr />
            </>
          ) : null}
          {rows.map((row) => (
            <Step key={row.label} row={row} onEnter={() => enter(row)} />
          ))}
        </div>
      </PickerList>
      {backToDefaults ? (
        <footer className="picker-foot">
          <span>{footer.scope}</span>
          <button
            type="button"
            className="picker-link"
            onClick={() => act({ kind: "back_to_defaults" })}
          >
            {BACK_TO_DEFAULTS}
          </button>
        </footer>
      ) : (
        <ModelsFooter
          footer={footer}
          onLook={() => act({ kind: "picker", action: { kind: "look_for_new" } })}
        />
      )}
    </>
  );
}

/** Some steps and their model, which opens to change it. */
function Step({
  row: { label, profile, model, reads, changed, stop },
  onEnter,
}: {
  row: StepRow;
  onEnter: () => void;
}) {
  const provider = model && providerName(model.model.provider, model.cli);
  const runs = model && provider ? spokenModel(model, provider) : reads;
  const spoken = profile?.binding
    ? [reads, spokenAgentProfile(profile), stop, provider, changed ? "changed" : null]
    : [runs, changed ? "changed" : null, stop, profile && spokenAgentProfile(profile)];
  return (
    <button
      type="button"
      className="step-row"
      data-steps={label}
      data-changed={changed}
      data-picked={model !== null}
      aria-label={`${label}: ${spoken.filter(Boolean).join(", ").replaceAll("`", "")}`}
      onClick={onEnter}
    >
      <span>{label}</span>{" "}
      <b>
        {model ? <ProviderMark cli={model.cli} /> : null}
        {reads}
      </b>{" "}
      {profile && (
        <small data-binding={profile.binding?.source}>
          <AgentName {...profile} />
        </small>
      )}
      <ChevronRight aria-hidden />
      {stop ? (
        <em>
          <Words of={stop} />
        </em>
      ) : null}
    </button>
  );
}
