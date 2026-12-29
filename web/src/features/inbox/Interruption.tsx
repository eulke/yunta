// The bell of the shell: the runs that stopped on something, from whatever page a person is on. It
// says them aloud once and leads to the window of the run, where they are answered.

import { Link } from "@tanstack/react-router";
import { BellRing } from "lucide-react";
import { DropdownMenu } from "radix-ui";
import { useEffect, useRef, useState } from "react";
import { useCardOnFocus, WithCard } from "../../components/count/CountCard";
import { breakdownOf, cardOf, type Noun, partSays, sentenceOf } from "../../lib/breakdown";
import { grouped } from "../../lib/words";
import { CaseTitle } from "./CaseTitle";
import { caseSays, caseStands, type InboxCase } from "./inbox";

const bell =
  "flex shrink-0 min-h-10 items-center gap-1 rounded-sm px-1.5 text-label font-medium text-tone-danger-fg hover:bg-ctrl-highlight";

const RUNS: Noun = ["run", "runs"];

function windowOf({ run, decision }: InboxCase) {
  return decision
    ? ({
        to: "/runs/$runId/decisions/$decisionId",
        params: { runId: run.id, decisionId: decision.id },
      } as const)
    : ({ to: "/runs/$runId", params: { runId: run.id } } as const);
}

export function Interruption({ cases, live }: { cases: InboxCase[]; live: boolean }) {
  const incidents = cases.filter((item) => !item.decision || item.decision.kind === "failure");
  const [notice, setNotice] = useState("");
  const announced = useRef(new Set<string>());
  useEffect(() => {
    const fresh = incidents.filter((item) => !announced.current.has(item.key));
    if (!live || !fresh.length) return;
    for (const item of fresh) announced.current.add(item.key);
    setNotice(fresh.map(caseSays).join(". "));
  }, [incidents, live]);
  const [only] = incidents;
  const counts = breakdownOf(incidents.map(caseStands));
  const says = counts.map(partSays).join(", ");
  // One part has the number the bell shows. Several need their total too.
  const holds = counts.length > 1 ? cardOf(counts, RUNS) : { title: says, parts: [] };
  const looks = { "aria-label": `${sentenceOf(holds)}. Review`, className: bell };
  const face = (
    <>
      <BellRing className="size-4" />
      <span className="2xl:hidden">{grouped(incidents.length)}</span>
      <span className="hidden 2xl:inline">{says}</span>
    </>
  );
  /** Only where the number is alone: with room for its words the bell says them itself. */
  const card = { card: holds, className: "2xl:hidden" };
  return (
    <>
      <span className="sr-only" role="status" aria-live="polite">
        {incidents.length ? notice : ""}
      </span>
      {only && incidents.length === 1 ? (
        <WithCard {...card}>
          <Link {...windowOf(only)} {...looks}>
            {face}
          </Link>
        </WithCard>
      ) : null}
      {incidents.length > 1 ? (
        <DropdownMenu.Root>
          <WithCard {...card}>
            <DropdownMenu.Trigger {...looks}>{face}</DropdownMenu.Trigger>
          </WithCard>
          <DropdownMenu.Portal>
            <DropdownMenu.Content
              align="end"
              className="z-50 max-w-80 rounded-md border border-border-default bg-surface-overlay p-1 shadow-md"
            >
              {incidents.map((item) => (
                <OneCase key={item.key} item={item} />
              ))}
            </DropdownMenu.Content>
          </DropdownMenu.Portal>
        </DropdownMenu.Root>
      ) : null}
    </>
  );
}

function OneCase({ item }: { item: InboxCase }) {
  const { held, control } = useCardOnFocus();
  return (
    <DropdownMenu.Item asChild>
      <Link
        {...windowOf(item)}
        {...control}
        className="flex min-h-10 flex-col justify-center rounded-sm px-3 py-1.5 text-label text-ink-primary outline-none data-[highlighted]:bg-ctrl-highlight"
      >
        <span>
          <CaseTitle item={item} held={held} />
        </span>
        <small className="line-clamp-1 text-caption text-ink-muted">
          {item.run.request?.trim() || item.run.workflow}
        </small>
      </Link>
    </DropdownMenu.Item>
  );
}
