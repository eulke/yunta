import { useNavigate } from "@tanstack/react-router";
import { useCallback, useEffect, useState } from "react";
import type { Part } from "../../protocol/generated";
import {
  type Chosen,
  chosenAt,
  type Evidence,
  type EvidenceSearch,
  evidenceAt,
  searchOf,
} from "./evidence/evidence";
import type { LiveRun } from "./liveRun";
import { useOfWindow } from "./useLiveRun";

interface Shown {
  readonly evidence: Evidence | null;
  readonly chosen: Chosen | null;
}

interface OpenEvidence {
  readonly open: Evidence | null;
  readonly chosen: Chosen | null;
  show(evidence: Evidence, chosen: Chosen | null): void;
  choose(chosen: Chosen | null): void;
  close(): void;
}

function shownAt(search: EvidenceSearch): Shown {
  const evidence = evidenceAt(search);
  return { evidence, chosen: evidence && chosenAt(search) };
}

/**
 * What the address opens beside the thread. It shows at once and the address follows, so that a
 * reload and a link that is copied open the same. Another address opens what it says.
 */
export function useEvidence(
  { model: { id: runId } }: LiveRun,
  decisionId: string | null,
  search: EvidenceSearch,
): OpenEvidence {
  const navigate = useNavigate();
  const address = JSON.stringify(searchOf(...pair(shownAt(search))));
  const [shown, setShown] = useState(() => shownAt(search));
  const [followed, setFollowed] = useState(address);
  if (address !== followed) {
    setFollowed(address);
    if (address !== JSON.stringify(searchOf(...pair(shown)))) setShown(shownAt(search));
  }

  const goTo = useCallback(
    (next: Shown) => {
      setShown(next);
      const at = {
        search: searchOf(...pair(next)),
        replace: true,
        resetScroll: false,
        // The way back to the list the person came from.
        state: true,
      } as const;
      if (decisionId === null) {
        void navigate({ to: "/runs/$runId", params: { runId }, ...at });
      } else {
        void navigate({
          to: "/runs/$runId/decisions/$decisionId",
          params: { runId, decisionId },
          ...at,
        });
      }
    },
    [navigate, runId, decisionId],
  );
  const { evidence, chosen } = shown;
  return {
    open: evidence,
    chosen,
    show: useCallback((next, lines) => goTo({ evidence: next, chosen: lines }), [goTo]),
    choose: useCallback((lines) => goTo({ evidence, chosen: lines }), [goTo, evidence]),
    close: useCallback(() => goTo({ evidence: null, chosen: null }), [goTo]),
  };
}

function pair({ evidence, chosen }: Shown): [Evidence | null, Chosen | null] {
  return [evidence, chosen];
}

/**
 * Tells the run which places the reader has in front of them, as soon as the decision that shows
 * them is read: the address can open one before that.
 */
export function useMarkOpened(live: LiveRun, evidence: Evidence | null): void {
  const read = useOfWindow(live, (model) =>
    (model.run?.decisions ?? [])
      .map(({ id }) => `${model.places(id).length} of ${model.planOf(id)}`)
      .join(),
  );
  // biome-ignore lint/correctness/useExhaustiveDependencies: another decision read marks them again
  useEffect(() => {
    if (!evidence) return;
    const document = "document" in evidence ? evidence.document : null;
    for (const part of partsOf(evidence)) live.act({ kind: "opened", part, document });
  }, [live, evidence, read]);
}

/** The parts of what a decision shows that `evidence` puts on screen. */
function partsOf(evidence: Evidence): readonly Part[] {
  switch (evidence.kind) {
    case "step":
      return [{ kind: "step", step: evidence.step }];
    case "file":
      return [{ kind: "changed_file", path: evidence.path }];
    case "findings":
      return [{ kind: "findings" }];
    // What a plan's card says is opened by reading the card.
    case "proofs":
    case "touches":
    case "cost":
    case "sources":
    case "round":
    case "record":
      return [];
  }
}
