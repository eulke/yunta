// The cards `crates/testkit/data/plan_cards.json` records, each in the window of a run, for the
// suites that read and press them.

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import type {
  PlanBlock,
  PlanCard,
  PlanPanes,
  RunPlan,
  RunThread,
  ThreadEntry,
} from "../../../protocol/generated";
import { type Asked, RunDaemon } from "../runWindowApp";
import { planOfScript } from "../runWindowPlan";
import { named, SCRIPT } from "../runWindowScript";
import { blockId } from "./card";

interface RecordedCard {
  readonly card: PlanCard;
  /** What opens beside it. Only one moment of each plan has it. */
  readonly panes?: PlanPanes;
  /** The name of the file of its plan. */
  readonly plan: string;
}
interface Recorded {
  readonly cards: Readonly<Record<string, RecordedCard>>;
  readonly drawings: Readonly<Record<string, object>>;
}

const DATA = join(dirname(fileURLToPath(import.meta.url)), "../../../../../crates/testkit/data");
const read = (file: string) => JSON.parse(readFileSync(join(DATA, file), "utf8"));
const RECORDED: Recorded = read("plan_cards.json");

/** A drawing no recorded plan has, on a card of its own. */
function cardWith(drawing: object): PlanCard {
  const picture = {
    kind: "picture",
    painted: drawing,
    place: { part: { kind: "picture" } },
  } as PlanBlock["body"];
  return {
    title: "Plan",
    standing: "proposed",
    blocks: [{ id: "picture", heading: "The drawing", body: picture }],
  };
}

/** Every card, by the name of its plan and its moment, and one for each drawing. */
export const CARDS: ReadonlyMap<string, PlanCard> = new Map([
  ...Object.entries(RECORDED.cards).map(([name, { card }]) => [name, card] as const),
  ...Object.entries(RECORDED.drawings).map(
    ([kind, drawing]) => [`the drawing ${kind}`, cardWith(drawing)] as const,
  ),
]);

/** What opens beside each card the domain records it for, by the name of the card. */
export const PANES: ReadonlyMap<string, PlanPanes> = new Map(
  Object.entries(RECORDED.cards).flatMap(([name, { panes }]) =>
    panes ? [[name, panes] as const] : [],
  ),
);

export function cardCalled(name: string): PlanCard {
  const card = CARDS.get(name);
  if (!card) throw new Error(`no card is recorded as \`${name}\``);
  return structuredClone(card);
}

/** The entry of the plan in the moment where a person decides on it. */
export const PLAN_ENTRY = "plan:plan:1";
export const NEXT_ENTRY = "plan:plan:2";
/** The same, in the moments where agents already build it. */
const BUILDING = named(SCRIPT.entries, "plan_building");
export const BUILDING_ENTRY = BUILDING.id;

/** The gate where a person asked for the second round. */
export const FIRST_GATE = "01J0000000000000000F1RST00";
const NEXT_DOCUMENT = `sha256:${"b2".repeat(32)}`;

/** A daemon whose plan has a recorded card. */
export class CardDaemon extends RunDaemon {
  card: PlanCard;
  /** What is recorded of the round after it, once there is one. */
  private nextRound: RunPlan | null = null;

  /** With the card `CARDS` calls `name`, where a person decides on it when no `moment` says more. */
  constructor(name: string, moment = "plan_gate") {
    super(moment);
    this.card = cardCalled(name);
    const first = besideCard(name);
    this.answers["run.plan"] = ({ document }: { document: string }) =>
      document === NEXT_DOCUMENT ? this.nextRound : { ...first, card: this.card };
  }

  /**
   * A person asked for changes, and the plan of the card called `name` took the place of this one:
   * it is another document, and the open gate is about it.
   */
  isReplacedBy(name: string): void {
    const says = { title: "Plan, round 1", says: "replaced by round 2" };
    this.card = { ...this.card, ...says, standing: "replaced" };
    this.nextRound = { ...besideCard(name), card: cardCalled(name) };
  }

  protected override thread(): RunThread {
    const told = super.thread();
    const isPlan = ({ body }: ThreadEntry) => body.kind === "plan";
    // The script leaves the plan out of the moments that do not need it.
    if (!told.entries.some(isPlan)) told.entries.splice(1, 0, structuredClone(BUILDING));
    const plan = told.entries.findLast(isPlan);
    if (plan?.body.kind === "plan") {
      plan.body.card = structuredClone(this.card);
      if (this.nextRound) {
        const { round, decision } = plan.body;
        const its = {
          round: round + 1,
          document: NEXT_DOCUMENT,
          card: this.nextRound.card,
          decision,
        };
        const body = { ...plan.body, ...its };
        told.entries.push(structuredClone({ ...plan, id: NEXT_ENTRY, body }));
        plan.body.decision = FIRST_GATE;
      }
    }
    return told;
  }

  /** The run goes on, and its thread has what `change` leaves. */
  goesOn(change: () => void): void {
    change();
    const { at } = this;
    at.run.revision += 1;
    at.thread.revision = at.run.revision;
    this.says(at);
  }

  /** The request that sends an answer, once a person sent one. */
  get resolved(): Asked | undefined {
    return this.sent.find(({ method }) => method === "decision.resolve");
  }
}

/** What the daemon answers about the plan of the card called `name`. */
export function besideCard(name: string): RunPlan {
  const recorded = RECORDED.cards[name];
  if (!recorded) return planOfScript();
  const { plan } = recorded;
  const own = [recorded, ...Object.values(RECORDED.cards)];
  const panes = own.find((one) => one.plan === plan && one.panes)?.panes;
  if (!panes) throw new Error(`nothing is recorded beside \`${name}\``);
  return { ...planOfScript(), panes, plan: read(`plans/${plan}.json`) };
}

/** The element of a block of the card in `entry`. */
export function blockOnScreen(id: string, entry = PLAN_ENTRY): HTMLElement {
  const block = document.getElementById(blockId(entry, id));
  if (!block) throw new Error(`the card has no block \`${id}\``);
  return block;
}
