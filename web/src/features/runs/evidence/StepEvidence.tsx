import { ChevronDown, FlaskConical } from "lucide-react";
import { Fragment, type ReactNode, useLayoutEffect, useMemo, useRef } from "react";
import { partKey } from "../../../lib/format";
import type {
  FindingView,
  PlannedFile,
  PlanShape,
  PlanStep,
  RunPlan,
  StepPane,
  UnplannedView,
} from "../../../protocol/generated";
import { HEADINGS, isAbout, proofFilesOf, provesOf, workOn } from "../evidenceWords";
import { PlainText } from "../PlainText";
import type { PlanEntry } from "../plan/card";
import { UndoSign } from "../plan/UndoSign";
import { useRunScreen } from "../runScreen";
import { FindingRow } from "../thread/FindingRow";
import { Talk } from "../thread/SessionTalk";
import { useOfWindow } from "../useLiveRun";
import { blockOf, type Chosen } from "./evidence";
import { NotesOn, PlaceActs } from "./PlaceActs";
import { PlainItems } from "./PlainItems";
import { QuotableCode } from "./QuotableCode";
import { QuotableWords } from "./QuotableWords";
import { StepProofs } from "./StepProofs";

/**
 * One step of a plan: what it does, what it changes and leaves, what can go wrong in it, how it is
 * proven, and what its agent said.
 */
export function StepEvidence({
  plan: shown,
  pane,
  read,
  chosen,
  findings,
}: {
  plan: PlanEntry;
  pane: StepPane;
  read: RunPlan;
  chosen: Chosen | null;
  findings: readonly FindingView[];
}) {
  const { document } = shown;
  const { step, title, does, says, undo, wording, also, leaves, risks, choices } = pane;
  const planned = read.plan.steps.find(({ id }) => id === step.id);
  const at = useNamed(chosen, pane, read);
  const part = { kind: "step", step: step.id } as const;
  const { sessions, working } = workOn(shown, step.id);
  return (
    <>
      <section className="plan-step-head">
        <p>
          <PlainText text={does} />
        </p>
        <ul className="plan-tags">
          {says.map((one) => (
            <li key={one}>
              <PlainText text={one} />
            </li>
          ))}
          <li data-undo={undo.undo}>
            <UndoSign undo={undo.undo} />
            <PlainText text={undo.says} />
          </li>
        </ul>
        {pane.left_out ? (
          <p>
            <PlainText text={pane.left_out} />
          </p>
        ) : null}
        <NotesOn part={part} document={document} />
        <PlaceActs place={{ part, passage: null, document, removed: false, words: title }} />
      </section>
      {wording ? (
        <section>
          <h3>
            <PlainText text={wording.title} />
          </h3>
          <blockquote className="plan-wording">
            {paragraphsOf(wording.text).map(({ key, words }) => (
              <p key={key}>{words}</p>
            ))}
          </blockquote>
        </section>
      ) : null}
      <Changes step={step.id} files={pane.changes} document={document} chosen={at} />
      {also.map((one) => (
        <Unplanned key={`${one.heading}:${one.path}`} one={one} />
      ))}
      <Said title={HEADINGS.leaves} says={leaves ? [leaves] : []} />
      <Said title={HEADINGS.risks} says={risks} />
      <Said title={HEADINGS.choices} says={choices} />
      {planned ? (
        <FromThePlan
          step={planned}
          read={read}
          document={document}
          chosen={at}
          findings={findings}
        />
      ) : null}
      {sessions.length > 0 ? (
        <section className="run-inside">
          <h3>{HEADINGS.talk}</h3>
          <Talk of="evidence" sessions={sessions} working={working} />
        </section>
      ) : null}
    </>
  );
}

/** `chosen` with the name of its block. Lines whose block nobody names are of the first one. */
function useNamed(
  chosen: Chosen | null,
  { step: { id }, changes }: StepPane,
  read: RunPlan,
): Chosen | null {
  return useMemo(() => {
    if (!chosen || chosen.block) return chosen;
    const planned = read.plan.steps.find((one) => one.id === id);
    const [proof] = planned ? proofFilesOf(planned, read) : [];
    const [first] = [
      ...changes.map(({ path }) => ({ kind: "change", step: id, path }) as const),
      ...(proof ? [{ kind: "proof_file", step: id, path: proof } as const] : []),
    ];
    return first ? { ...chosen, block: partKey(first) } : chosen;
  }, [chosen, id, changes, read]);
}

/** One paragraph a line. Two that say the same are two. */
function paragraphsOf(text: string): readonly { key: string; words: string }[] {
  const seen = new Map<string, number>();
  return text.split("\n").map((words) => {
    const times = (seen.get(words) ?? 0) + 1;
    seen.set(words, times);
    return { key: `${words}:${times}`, words };
  });
}

function Said({ title, says }: { title: string; says: readonly string[] }) {
  if (says.length === 0) return null;
  return (
    <section className="plan-said">
      <h3>{title}</h3>
      {says.map((one) => (
        <p key={one}>
          <PlainText text={one} />
        </p>
      ))}
    </section>
  );
}

/** A file the step changed that its plan does not name, or one it went on without. */
function Unplanned({ one }: { one: UnplannedView }) {
  const { open } = useRunScreen();
  const { heading, path, changed, why, review } = one;
  return (
    <section className="plan-said">
      <h3>{heading}</h3>
      <p className="plan-path">
        <code>{path}</code>
        {changed ? (
          <button
            type="button"
            className="run-link"
            aria-label={`Change of ${path}`}
            onClick={() => open({ kind: "file", path })}
          >
            Change
          </button>
        ) : null}
      </p>
      {[why, review].map((says) =>
        says ? (
          <p key={says}>
            <PlainText text={says} />
          </p>
        ) : null,
      )}
    </section>
  );
}

function Changes({
  step,
  files,
  document,
  chosen,
}: {
  step: string;
  files: readonly PlannedFile[];
  document: string;
  chosen: Chosen | null;
}) {
  if (files.length === 0) return null;
  return (
    <section className="plan-said">
      <h3>{HEADINGS.changes}</h3>
      {files.map((file) => (
        <ChangesTo key={file.path} step={step} file={file} document={document} chosen={chosen} />
      ))}
    </section>
  );
}

function ChangesTo({
  step,
  file: { path, pieces },
  document,
  chosen,
}: {
  step: string;
  file: PlannedFile;
  document: string;
  chosen: Chosen | null;
}) {
  const part = { kind: "change", step, path } as const;
  const place = { part, document, ...blockOf(part, chosen) };
  return (
    <>
      <p>
        <code>{path}</code>
      </p>
      {pieces.map((piece) =>
        piece.kind === "words" ? (
          <QuotableWords key={piece.from} from={piece.from} words={piece.words} {...place} />
        ) : (
          <Fragment key={piece.from}>
            {piece.what ? (
              <p>
                <PlainText text={piece.what} />
              </p>
            ) : null}
            <QuotableCode
              path={path}
              code={{ kind: "planned", text: piece.code, from: piece.from }}
              {...place}
            />
          </Fragment>
        ),
      )}
      <NotesOn part={part} document={document} />
    </>
  );
}

/** What only the plan itself says of a step: its proof, its limits and what it is built on. */
function FromThePlan({
  step,
  read,
  document,
  chosen,
  findings,
}: {
  step: PlanStep;
  read: RunPlan;
  document: string;
  chosen: Chosen | null;
  findings: readonly FindingView[];
}) {
  const { id, unproven, invariants = [], scope = [], uses = [], notes } = step;
  const { shapes = [] } = read.plan;
  const proves = provesOf(step, read);
  const { live } = useRunScreen();
  const isInTheProof = useOfWindow(live, (model) => {
    const noted = model.notes(document).map((note) => partKey(note.part));
    const isOfIt = (at: string) => at === `proof:${id}` || at.startsWith(`proof_file:${id}:`);
    return [...noted, chosen?.block ?? ""].some(isOfIt);
  });
  const about = findings.filter(({ settled, location }) => !settled && isAbout(location, step));
  const shape = (one: PlanShape) => (
    <Shape key={one.name} shape={one} document={document} chosen={chosen} />
  );
  const [first] = proves;
  return (
    <>
      {first ? (
        <Folded
          title={
            <>
              <b>{HEADINGS.proof}</b> <PlainText text={first.proves} />
            </>
          }
          opens={isInTheProof}
        >
          <StepProofs step={step} read={read} chosen={chosen} />
        </Folded>
      ) : null}
      {unproven ? (
        <section className="plan-said">
          {first ? null : <h3>{HEADINGS.proof}</h3>}
          <p>
            <PlainText text={unproven} />
          </p>
        </section>
      ) : null}
      {about.length > 0 ? (
        <section>
          <h3>{HEADINGS.findings}</h3>
          {about.map((finding) => (
            <FindingRow key={finding.id} finding={finding} />
          ))}
        </section>
      ) : null}
      <PlainItems title={HEADINGS.invariants} items={invariants} />
      <PlainItems title={HEADINGS.scope} items={scope} code />
      {uses.length > 0 ? (
        <section className="plan-said">
          <h3>{HEADINGS.uses}</h3>
          {uses.map((name) => {
            const used = shapes.find((one) => one.name === name);
            return used ? (
              shape(used)
            ) : (
              <p key={name}>
                <code>{name}</code>
              </p>
            );
          })}
        </section>
      ) : null}
      {shapes.some(({ owner }) => owner === id) ? (
        <section className="plan-said">
          <h3>{HEADINGS.shapes}</h3>
          {shapes.filter(({ owner }) => owner === id).map(shape)}
        </section>
      ) : null}
      {notes ? <Said title={HEADINGS.notes} says={[notes]} /> : null}
    </>
  );
}

/** A type or a signature the plan fixes, for its steps to agree on. */
function Shape({
  shape: { name, file, code },
  document,
  chosen,
}: {
  shape: PlanShape;
  document: string;
  chosen: Chosen | null;
}) {
  const part = { kind: "shape", name } as const;
  return (
    <>
      <p>
        <b>{name}</b> in <code>{file}</code>
      </p>
      {code ? (
        <QuotableCode
          path={file}
          code={{ kind: "planned", text: code, from: 1 }}
          part={part}
          document={document}
          {...blockOf(part, chosen)}
        />
      ) : null}
      <NotesOn part={part} document={document} />
    </>
  );
}

/** What stays closed until a person asks for it, or comes to a line of it by its address. */
function Folded({
  title,
  opens,
  children,
}: {
  title: ReactNode;
  opens: boolean;
  children: ReactNode;
}) {
  const details = useRef<HTMLDetailsElement>(null);
  useLayoutEffect(() => {
    if (opens && details.current) details.current.open = true;
  }, [opens]);
  return (
    <section>
      <details ref={details} className="plan-folded">
        <summary>
          <FlaskConical aria-hidden />
          <span>{title}</span>
          <ChevronDown aria-hidden className="run-chevron" />
        </summary>
        {children}
      </details>
    </section>
  );
}
