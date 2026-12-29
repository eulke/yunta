import {
  Bot,
  ChevronDown,
  Diamond,
  Gauge,
  LoaderCircle,
  Plus,
  SlidersHorizontal,
  TriangleAlert,
  Workflow,
} from "lucide-react";
import { type ComponentProps, type KeyboardEvent, type ReactNode, useRef } from "react";
import { Picker } from "../../components/Picker";
import { GrowingText, WritingBox } from "../../components/WritingBox";
import { useNow } from "../../lib/useNow";
import { ProviderMark } from "../models/ProviderMark";
import { DecisionPicker } from "./DecisionPicker";
import type { Draft } from "./draft";
import { fieldId, InputField, invalidBy, typesInto, wordsId } from "./InputField";
import { LimitPicker } from "./LimitPicker";
import { LIMIT_FOR_THIS_RUN } from "./limit";
import { MODELS, ModelPicker } from "./ModelPicker";
import {
  type BoxText,
  type Field,
  type FieldView,
  PILL_NAMES,
  type Pill,
  type PillKind,
  TEXT,
} from "./newRun";
import { OptionPicker } from "./OptionPicker";
import type { OpenPicker } from "./openPicker";
import { WorkflowPicker } from "./WorkflowPicker";

const PILL_SIGNS = {
  workflow: Workflow,
  model: Bot,
  decisions: Diamond,
  limit: Gauge,
  options: SlidersHorizontal,
} as const satisfies Record<PillKind, unknown>;

/** Where the limit puts a person in, on a sheet too, whose first control is what closes it. */
const LIMIT_STARTS_AT = fieldId({ kind: "limit", measure: "cost" });

const PICKER_LABELS: Record<Exclude<PillKind, "model">, string> = {
  workflow: "Choose a workflow",
  decisions: "Decisions",
  limit: LIMIT_FOR_THIS_RUN,
  options: "Options",
};

const START_KEYS = /Mac|iPhone|iPad/.test(navigator.platform) ? "⌘↵" : "Ctrl ↵";

/** The box a run begins in: what a person writes, what stops the start, the pills and the start. */
export function RunBox({
  draft,
  notice,
  withheld,
  listing,
  picker,
  onPicker,
  onStart,
  onPress,
}: {
  draft: Draft;
  notice: ReactNode;
  /** Whether the person may not start a run here. */
  withheld: boolean;
  /** Whether the workflows are still being read. */
  listing: boolean;
  picker: OpenPicker | null;
  onPicker: (picker: OpenPicker | null) => void;
  onStart: () => void;
  /** A pointer went down on a pill or on the start. */
  onPress: () => void;
}) {
  const { model } = draft;
  const text = model.textBox();
  const fields = model.fields();
  const calm = model.needsNothing();
  const pills = model.pills();
  const limit = pills.find((pill) => pill.kind === "limit");
  const pickerFor = (pill: Pill) => (
    <PillPicker key={pill.kind} draft={draft} pill={pill} picker={picker} onPicker={onPicker} />
  );
  const wrong = [
    ...fields.map(({ input, words }): [Field, string | null] => [
      { kind: "input", name: input },
      words,
    ]),
    [TEXT, text.kind === "shown" ? text.words : null] as [Field, string | null],
  ].filter(([, words]) => words !== null);
  const opensWorkflows = pills.some((pill) => pill.kind === "workflow" && pill.opens);
  return (
    <WritingBox label={model.title().lead}>
      <div className="box-body">
        {fields.map((view) => (
          <FieldRow key={view.input} draft={draft} view={view} />
        ))}
        {calm ? <p className="box-calm">{calm}</p> : null}
        <BoxTextField
          draft={draft}
          text={text}
          alone={fields.length === 0 && !calm}
          onSlash={opensWorkflows ? () => onPicker({ name: "workflow" }) : null}
        />
      </div>
      <div role="alert" className="box-missing">
        {wrong.map(([field, words]) => (
          <p key={wordsId(field)} id={wordsId(field)}>
            {words}
          </p>
        ))}
      </div>
      {notice}
      <div
        className="box-foot run-delivery"
        onPointerDown={({ currentTarget, target }) => {
          // An open picker is no part of the foot, though its presses reach it through React.
          if (currentTarget.contains(target as Node)) onPress();
        }}
      >
        <div className="pills">
          {pills.filter((pill) => pill.kind !== "limit").map(pickerFor)}
          {pills.length === 0 && listing ? (
            <span role="status" className="pills-coming">
              Loading workflows…
            </span>
          ) : null}
        </div>
        <div className="box-launch">
          {limit ? pickerFor(limit) : null}
          <StartButton draft={draft} withheld={withheld} onStart={onStart} />
        </div>
      </div>
    </WritingBox>
  );
}

function FieldRow({ draft, view }: { draft: Draft; view: FieldView }) {
  return (
    <div className="box-field" data-control={view.control.kind} data-wrong={view.words !== null}>
      <label htmlFor={fieldId({ kind: "input", name: view.input })}>{view.label}</label>
      <InputField draft={draft} view={view} />
    </div>
  );
}

function BoxTextField({
  draft,
  text,
  alone,
  onSlash,
}: {
  draft: Draft;
  text: BoxText;
  /** Whether the box holds nothing else. */
  alone: boolean;
  /** What `/` opens on an empty text, when it opens something. */
  onSlash: (() => void) | null;
}) {
  if (text.kind === "offered") {
    return (
      <button type="button" className="box-offer" onClick={() => draft.act({ kind: "open_text" })}>
        <Plus aria-hidden />
        {text.words}
      </button>
    );
  }
  const slash = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    const plain = !event.metaKey && !event.ctrlKey && !event.altKey;
    if (onSlash && plain && event.key === "/" && !text.text && !event.nativeEvent.isComposing) {
      event.preventDefault();
      onSlash();
    }
  };
  return (
    <div className="box-text" data-alone={alone}>
      <label htmlFor={fieldId(TEXT)} className={alone ? "sr-only" : undefined}>
        {text.label}
      </label>
      <GrowingText
        className={alone ? "run-text" : ""}
        spellCheck={false}
        placeholder={text.placeholder}
        value={text.text}
        onKeyDown={slash}
        {...typesInto(draft, TEXT)}
        {...invalidBy(TEXT, text.words)}
      />
    </div>
  );
}

function PillPicker({
  draft,
  pill,
  picker,
  onPicker,
}: {
  draft: Draft;
  pill: Pill;
  picker: OpenPicker | null;
  onPicker: (picker: OpenPicker | null) => void;
}) {
  const { model } = draft;
  const { kind } = pill;
  if (!pill.opens) return <PillButton pill={pill} />;
  if (kind === "model") return <ModelPill draft={draft} pill={pill} />;
  return (
    <Picker
      label={PICKER_LABELS[kind]}
      trigger={<PillButton pill={pill} />}
      open={picker?.name === kind && !model.isStarting()}
      align={kind === "limit" ? "end" : "start"}
      onOpenChange={(open) => onPicker(open ? { name: kind } : null)}
      startAt={picker?.startAt ?? (kind === "limit" ? LIMIT_STARTS_AT : undefined)}
      sheetTitle={kind === "limit" ? PICKER_LABELS.limit : undefined}
    >
      {kind === "workflow" ? (
        <WorkflowPicker
          model={model}
          onPick={(workflow) => {
            onPicker(null);
            draft.act({ kind: "pick_workflow", workflow });
          }}
        />
      ) : null}
      {kind === "decisions" ? <DecisionPicker draft={draft} /> : null}
      {kind === "limit" ? <LimitPicker draft={draft} onDone={() => onPicker(null)} /> : null}
      {kind === "options" ? <OptionPicker draft={draft} /> : null}
    </Picker>
  );
}

/** The pill of the models. The model of the run knows whether its picker is open, and on what. */
function ModelPill({ draft, pill }: { draft: Draft; pill: Pill }) {
  const picker = draft.model.modelPicker(useNow());
  const act = (kind: "open" | "close" | "back") => draft.act({ kind: "models", action: { kind } });
  const label = picker?.kind === "steps" ? MODELS : PILL_NAMES.model;
  return (
    <Picker
      label={label}
      sheetTitle={label}
      trigger={<PillButton pill={pill} />}
      open={picker !== null}
      onOpenChange={(open) => act(open ? "open" : "close")}
      onEscape={() => {
        const goesBack = picker?.kind === "models" && picker.goesBack;
        if (goesBack) act("back");
        return goesBack;
      }}
      staysOn={(control) => control.closest(".start") !== null}
    >
      {picker ? <ModelPicker draft={draft} picker={picker} /> : null}
    </Picker>
  );
}

function PillButton({ pill, ...rest }: { pill: Pill } & ComponentProps<"button">) {
  const Sign = pill.state === "problem" ? TriangleAlert : PILL_SIGNS[pill.kind];
  const marks = pill.state === "problem" ? [] : pill.marks;
  return (
    <button
      type="button"
      {...rest}
      className="pill"
      data-kind={pill.kind}
      data-pill={pill.state}
      disabled={!pill.opens}
      aria-label={pill.spoken}
    >
      {marks.length === 0 ? <Sign aria-hidden /> : null}
      {marks.map((cli) => (
        <ProviderMark key={cli} cli={cli} />
      ))}
      <span>{pill.label}</span>
      {pill.opens ? <ChevronDown aria-hidden /> : null}
    </button>
  );
}

/**
 * The start control: a button in the Tab order in every state. Pressing it takes no focus, so the
 * text keeps the keyboard open under a thumb and nothing moves between the press and the click.
 *
 * A press counts for what the control was when it began. The workflows can arrive before it ends,
 * and its click would start one the person never saw.
 */
function StartButton({
  draft,
  withheld,
  onStart,
}: {
  draft: Draft;
  withheld: boolean;
  onStart: () => void;
}) {
  const label = draft.model.startLabel();
  const starting = draft.model.isStarting();
  const beganEarly = useRef(false);
  const begin = () => {
    beganEarly.current = draft.model.awaitsWorkflows();
  };
  return (
    <button
      type="button"
      className="start"
      aria-label={label}
      aria-keyshortcuts="Control+Enter Meta+Enter"
      aria-disabled={withheld || starting || draft.model.awaitsWorkflows()}
      onPointerDown={begin}
      onKeyDown={(event) => {
        if (!event.repeat) begin();
        // A held Enter clicks again each time it repeats.
        else if (event.key === "Enter") event.preventDefault();
      }}
      onMouseDown={(event) => event.preventDefault()}
      onClick={() => {
        if (!beganEarly.current) onStart();
        beganEarly.current = false;
      }}
    >
      {starting ? <LoaderCircle aria-hidden className="animate-spin" /> : null}
      {label}
      {starting ? null : <kbd aria-hidden>{START_KEYS}</kbd>}
    </button>
  );
}
