// The bell of the shell: the runs that stopped on something, from whatever page a person is on. It
// says them aloud once and leads to the window of the run, where they are answered.

import { Link } from "@tanstack/react-router";
import { BellRing } from "lucide-react";
import { DropdownMenu } from "radix-ui";
import { useEffect, useRef, useState } from "react";
import { caseTitle, type InboxCase } from "./inbox";

const bell =
  "flex shrink-0 min-h-10 items-center gap-1 rounded-sm px-1.5 text-label font-medium text-tone-danger-fg hover:bg-ctrl-highlight";

/** The window of a run, at the decision that waits there if one does. */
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
    setNotice(fresh.map(caseTitle).join(". "));
  }, [incidents, live]);
  const [only] = incidents;
  const looks = {
    "aria-label": `Review failures · ${incidents.length}`,
    className: bell,
    title: incidents.map(caseTitle).join(" · "),
  };
  const face = (
    <>
      <BellRing className="size-4" />
      <span className="hidden 2xl:inline">Review failures</span>
      {incidents.length}
    </>
  );
  return (
    <>
      <span className="sr-only" role="status" aria-live="polite">
        {incidents.length ? notice : ""}
      </span>
      {only && incidents.length === 1 ? (
        <Link {...windowOf(only)} {...looks}>
          {face}
        </Link>
      ) : null}
      {incidents.length > 1 ? (
        <DropdownMenu.Root>
          <DropdownMenu.Trigger {...looks}>{face}</DropdownMenu.Trigger>
          <DropdownMenu.Portal>
            <DropdownMenu.Content
              align="end"
              className="z-50 max-w-80 rounded-md border border-border-default bg-surface-overlay p-1 shadow-md"
            >
              {incidents.map((item) => (
                <DropdownMenu.Item key={item.key} asChild>
                  <Link
                    {...windowOf(item)}
                    className="flex min-h-10 flex-col justify-center rounded-sm px-3 py-1.5 text-label text-ink-primary outline-none data-[highlighted]:bg-ctrl-highlight"
                  >
                    {caseTitle(item)}
                    <small className="line-clamp-1 text-caption text-ink-muted">
                      {item.run.request?.trim() || item.run.workflow}
                    </small>
                  </Link>
                </DropdownMenu.Item>
              ))}
            </DropdownMenu.Content>
          </DropdownMenu.Portal>
        </DropdownMenu.Root>
      ) : null}
    </>
  );
}
