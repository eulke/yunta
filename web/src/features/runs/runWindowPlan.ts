// The plan of the script of a run's window, for the suites that render it: its card in the thread
// and what the daemon answers about it. The script leaves the card out of its thread, and each case
// needs only the two steps, the choice and what each decision asks a person to read.

import type {
  PlanBlock,
  PlanBlockBody,
  PlanCard,
  PlanStanding,
  PlanStepState,
  RunPlan,
  ThreadEntry,
} from "../../protocol/generated";
import type { CardStep } from "./plan/card";

const STEPS = [
  { id: "cap", number: 1, title: "Cap the delay at one minute", path: "src/retry.rs" },
  { id: "overflow", number: 2, title: "Stop the overflow at attempt 64", path: "src/attempt.rs" },
];
const CLAIM = "Caps the delay and stops the overflow.";
const WHERE = "Where does the cap live?";
const CONSTANT = { name: "In a constant", says: "Every caller goes through one function." };
const SETTING = { name: "In a setting", says: "Each customer has their own." };

function block(id: string, name: string | null, body: PlanBlockBody): PlanBlock {
  return name === null ? { id, body } : { id, heading: name, index: name, body };
}

/** The block of the steps `of` a plan, all of them in `state`. */
export function stepsBlock(
  of: readonly { readonly id: string; readonly title: string }[],
  state: PlanStepState,
): PlanBlock {
  const rows = of.map(
    ({ id, title: text }, at): CardStep => ({
      kind: "step",
      step: { id, number: at + 1 },
      title: { text },
      files: [],
      says: [],
      also: [],
      bars: [],
      state,
      place: { part: { kind: "step", step: id } },
    }),
  );
  return block("steps", "Steps", { kind: "steps", key: [], ticks: [], rows });
}

/** The card of a plan that stands so, with every step in `state`, under `title`. */
function cardOfScript(
  standing: PlanStanding,
  state: PlanStepState["kind"] & ("proposed" | "running" | "done"),
  title = "Plan",
  says?: string,
): PlanCard {
  return {
    title,
    standing,
    ...(says ? { says } : {}),
    blocks: [
      block("claim", null, {
        kind: "claim",
        text: CLAIM,
        place: { part: { kind: "claim" } },
      }),
      stepsBlock(STEPS, { kind: state }),
      block("choices", "Choices", {
        kind: "choices",
        rows: [
          {
            question: WHERE,
            steps: [{ id: "cap", number: 1 }],
            compared_on: [],
            place: { part: { kind: "choice", id: "where" } },
            options: [
              { ...CONSTANT, picked: true, values: [] },
              {
                ...SETTING,
                values: [],
                link: {
                  label: "Prefer this",
                  to: {
                    kind: "note",
                    place: { part: { kind: "choice", id: "where" } },
                    text: "In a setting",
                  },
                },
              },
            ],
          },
        ],
      }),
    ],
  };
}

/**
 * The card of each round of the script: a person is asked about its first one, or another replaced
 * it, its second is being built and its third is built.
 */
function cardOfRound(round: number, isAsked: boolean): PlanCard {
  if (round === 2) return cardOfScript("building", "running", "Plan in progress");
  if (round === 3) return cardOfScript("built", "done", "Plan done");
  if (isAsked) return cardOfScript("proposed", "proposed");
  return cardOfScript("replaced", "proposed", "Plan, round 1", "replaced by round 2");
}

/** The entries of a thread as the daemon has them: each plan with its card and who works on it. */
export function withCards(entries: readonly ThreadEntry[]): ThreadEntry[] {
  const worksOn = (step: string) =>
    entries.flatMap(({ body }) =>
      body.kind === "step" && body.label === step ? body.sessions : [],
    );
  const sessions = Object.fromEntries(STEPS.map(({ id }) => [id, worksOn(id)]));
  return entries.map((entry) => {
    const { body } = entry;
    if (body.kind !== "plan") return entry;
    const card = cardOfRound(body.round, Boolean(body.decision));
    return { ...entry, body: { ...body, card, sessions } };
  });
}

const CODE = "const CAP: u64 = 60;";

/** What the daemon answers about the plan beside its card. */
export function planOfScript(): RunPlan {
  return {
    card: cardOfScript("proposed", "proposed"),
    panes: {
      steps: STEPS.map(({ id, number, title, path }) => ({
        step: { id, number },
        title,
        does: title,
        says: ["about 9 min"],
        undo: { undo: "free", says: "Can be undone" },
        changes: [{ path, pieces: [{ kind: "code", from: 1, code: CODE }] }],
        also: [],
        risks: [],
        choices: [],
      })),
      touches: { rows: [], outside: [] },
      cost: { title: "Cost", rows: [], notes: [] },
      sources: { read: ["src/retry.rs"], missed: [] },
    },
    plan: {
      claim: CLAIM,
      why: { reason: "Each delay doubles with no limit.", from: ["The request"] },
      sources: { read: ["src/retry.rs"] },
      limits: { same: ["The first delays."] },
      choices: [
        { id: "where", question: WHERE, steps: ["cap"], picked: CONSTANT, others: [SETTING] },
      ],
      steps: STEPS.map(({ id, title, path }) => ({
        id,
        title,
        does: title,
        takes: "9m",
        scope: [path],
        criteria: [{ proves: title, run: "cargo test cap", proof: ["tests/retry.rs"] }],
        changes: [{ at: path, what: title, code: CODE }],
      })),
    },
    base_criteria: [],
    proof_files: { "tests/retry.rs": "#[test]\nfn caps() {\n    assert!(true);\n}" },
  };
}
