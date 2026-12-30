import { useNavigate, useRouter } from "@tanstack/react-router";
import {
  type PointerEvent,
  type RefObject,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { flushSync } from "react-dom";
import { fetchCodeReader } from "../../lib/codeReader";
import { useKeyboardInset } from "../../lib/keyboardInset";
import { settleAfterPress } from "../../lib/settleAfterPress";
import { isShown } from "../../lib/ui-helpers";
import type { ThreadEntry } from "../../protocol/generated";
import { WORKFLOW_BUILDER } from "../workflowBuilder";
import { Box, writeInTheBox } from "./Box";
import { CONFIRMATION } from "./Confirming";
import { isVisit } from "./earlier";
import { CLOSE_EVIDENCE, EvidencePane } from "./evidence/EvidencePane";
import type { EvidenceSearch } from "./evidence/evidence";
import { Header, SIDE_CHAT_BUTTON } from "./Header";
import { comeBackTo, entryOf, placeAt } from "./leftPlace";
import type { GivenFocus, LiveRun } from "./liveRun";
import type { LiveRuns } from "./liveRuns";
import { relayId } from "./ModelRelay";
import { cardPartAt } from "./places";
import { partOnScreen } from "./plan/card";
import { entryId, visitsId } from "./rowIds";
import {
  OpenRows,
  type RunScreen,
  RunScreenContext,
  ShownEvidence,
  useRunScreen,
} from "./runScreen";
import type { ChatAct, MenuAct, Quoted } from "./runWindow";
import { QUESTION_FIELD, SideChat } from "./SideChat";
import { Thread } from "./thread/Thread";
import { USAGE_BUTTON } from "./UsageCard";
import { useEvidence, useMarkOpened } from "./useEvidence";
import { useOfWindow, useOnScreen, useWindow } from "./useLiveRun";
import { useRunKeys } from "./useRunKeys";
import { type SteadyScroll, useSteadyScroll } from "./useSteadyScroll";
import { useWaysOut } from "./useWaysOut";
import { DRAFT_SWITCH, DraftSwitch, WorkflowBuilder } from "./WorkflowBuilder";

/** Under this width the evidence and the side chat take the whole window, one at a time. */
const ONE_AT_A_TIME = "(width < 680px)";
/** Where the finger is the pointer, a text that takes the focus raises a keyboard over the run. */
const BY_HAND = "(pointer: coarse)";

function matches(query: string): boolean {
  return window.matchMedia?.(query).matches ?? false;
}

/** The window of a run: its thread, the box, and what opens beside them. */
export function RunWindowScreen({
  live,
  runs,
  decision,
  search,
  raisesLimit,
}: {
  live: LiveRun;
  runs: LiveRuns;
  decision: string | null;
  search: EvidenceSearch;
  raisesLimit: boolean;
}) {
  const { model } = live;
  useEffect(() => void fetchCodeReader(), []);
  useOnScreen(live);
  useKeyboardInset();
  useDecisionOfTheAddress(live, decision);
  useLimitOfTheAddress(live, raisesLimit);
  const chatIsOpen = useSideChatAsLeft(live, runs);
  const address = useAddress(live, decision, search);
  const evidence = useEvidence(live, decision, address);
  useMarkOpened(live, evidence.open);

  const pane = useRef<HTMLDivElement>(null);
  const [draftOpen, setDraftOpen] = useState(false);
  const scroll = useSteadyScroll();
  const { history } = useRouter();
  const [left] = useState(() => (live.left?.entry === entryOf(history) ? live.left : null));
  const [rows, setRows] = useState<ReadonlyMap<string, boolean>>(left?.rows ?? new Map());
  const opened = useRef(rows);
  opened.current = rows;
  useLayoutEffect(() => {
    // Once: what the person does from here on is newer.
    live.left = null;
    if (left) comeBackTo(left, scroll);
  }, [live, left, scroll]);
  const [marked, setMarked] = useState<{ readonly entry: string } | null>(null);

  // What the evidence was opened from takes the focus back.
  const opener = useRef<Element | null>(null);
  const { show, choose, close: hide } = evidence;
  const closeEvidence = useCallback(() => {
    flushSync(hide);
    focusOn(opener.current);
    opener.current = null;
  }, [hide]);
  const closeChat = useCallback(() => live.act({ kind: "chat", act: { kind: "close" } }), [live]);

  const screen = useMemo<RunScreen>(() => {
    /** What covers the thread goes, so that the thread and the box show. */
    const uncover = () => {
      if (!isShown(pane.current)) flushSync(() => setDraftOpen(false));
      if (!matches(ONE_AT_A_TIME)) return;
      flushSync(hide);
      closeChat();
    };
    const inTheChat = (act: ChatAct) => {
      if (matches(ONE_AT_A_TIME)) flushSync(hide);
      live.act({ kind: "chat", act });
    };
    return {
      live,
      open: (next, chosen = null) => {
        const from = document.activeElement;
        // A card closes with what is in it, and its button is still there.
        if (from?.closest(".picker")) opener.current = document.getElementById(USAGE_BUTTON);
        else if (!from?.closest(".run-side")) opener.current = from;
        if (matches(ONE_AT_A_TIME)) closeChat();
        flushSync(() => show(next, chosen));
        focusOn(document.getElementById(CLOSE_EVIDENCE));
      },
      choose,
      goToTheBox: () => {
        uncover();
        const confirmation = document.getElementById(CONFIRMATION);
        if (confirmation) focusOn(confirmation);
        else writeInTheBox();
      },
      quote: (place: Quoted) => {
        uncover();
        live.act({ kind: "quote", place });
      },
      openChat: () => inTheChat({ kind: "open" }),
      askAbout: (place: Quoted) => inTheChat({ kind: "about", place }),
      goTo: (entry) => {
        uncover();
        const opens = opensFor(entry, model.rowOf(entry));
        flushSync(() => {
          if (!isShown(pane.current)) hide();
          setRows((held) => new Map([...held, ...opens.map((id) => [id, true] as const)]));
          setMarked({ entry });
        });
        const at = document.getElementById(entryId(entry));
        if (!at) return;
        scroll.show(at);
        focusOn(at);
      },
      goToPart: (entry, block, place) => {
        uncover();
        flushSync(() => {
          if (!isShown(pane.current)) hide();
          // A plan that another round replaced is a line until somebody goes into it.
          if (!partOnScreen(entry, block, place)) setRows((held) => new Map(held).set(entry, true));
        });
        const at = partOnScreen(entry, block, place);
        if (!at) return;
        const covers = at.closest(".plan-card")?.querySelector("[data-covers]");
        scroll.show(at, covers?.getBoundingClientRect().height);
        // A row takes the focus only when somebody is led to it.
        at.tabIndex = -1;
        focusOn(at);
        mark(at);
      },
      fold: (id, row, open) => {
        const change = () => flushSync(() => setRows((held) => new Map(held).set(id, open)));
        // What the evidence shows is in a pane of its own, which stays where it is.
        if (pane.current?.contains(row)) scroll.fold(row, open, change);
        else change();
      },
      leavesBy: (id) => {
        live.left = placeAt(relayId(id), scroll, opened.current, history);
      },
    };
  }, [live, model, scroll, show, choose, hide, closeChat, history]);

  const { leads, pickHere } = useWaysOut(screen, runs);
  const foot = useRef<HTMLElement>(null);
  const closeDraft = () => {
    if (!draftOpen) return false;
    const trigger = document.getElementById(DRAFT_SWITCH);
    if (!trigger || !isShown(trigger)) return false;
    setDraftOpen(false);
    focusOn(trigger);
    return true;
  };
  useRunKeys({ live, screen, evidence: evidence.open, closeEvidence, closeChat, closeDraft });

  const press = (event: PointerEvent) => {
    const at = event.target instanceof Element ? event.target : null;
    if (at?.closest("button, a, select, label, summary, input, [data-line]"))
      settleAfterPress(live);
  };
  const pick = (item: MenuAct) => {
    if (!pickHere(item)) live.act({ kind: "pick", item });
  };
  const builder = useOfWindow(live, (m) => m.run?.workflow === WORKFLOW_BUILDER);
  const conversation = (
    <>
      <Header
        leads={leads}
        onPick={pick}
        draftSwitch={
          builder && <DraftSwitch showing={draftOpen} toggle={() => setDraftOpen(!draftOpen)} />
        }
      />
      <Thread pane={pane} scroll={scroll} rows={rows} marked={marked} decision={decision} />
      <footer ref={foot} className="run-foot" tabIndex={-1}>
        <div className="run-col">
          <Box />
        </div>
      </footer>
    </>
  );
  return (
    <RunScreenContext value={screen}>
      <OpenRows value={rows}>
        <ShownEvidence value={evidence.open}>
          <main
            className="run-window"
            data-evidence={evidence.open !== null}
            data-chat={chatIsOpen}
            data-builder={builder || undefined}
            data-draft-open={builder ? draftOpen : undefined}
            onPointerDownCapture={press}
          >
            {builder ? <WorkflowBuilder>{conversation}</WorkflowBuilder> : conversation}
            {evidence.open ? (
              <EvidencePane
                evidence={evidence.open}
                chosen={evidence.chosen}
                onClose={closeEvidence}
              />
            ) : null}
            {chatIsOpen ? <SideChat /> : null}
            <GoesWhereItAsks live={live} scroll={scroll} foot={foot} />
            <GoesToTheCard
              address={address}
              named={JSON.stringify([decision, search])}
              isBack={left !== null}
            />
          </main>
        </ShownEvidence>
      </OpenRows>
    </RunScreenContext>
  );
}

/** The rows to open so that `entry`, which `row` is or holds, shows with what it has inside. */
function opensFor(entry: string, row: ThreadEntry | null): readonly string[] {
  if (!row || !isVisit(row.body)) return [];
  return row.id === entry ? [entry] : [row.id, visitsId(row.id), entry];
}

function focusOn(element: Element | null): void {
  if (element instanceof HTMLElement && element.isConnected) {
    element.focus({ preventScroll: true });
  }
}

/** Shows for a moment where the reader was taken. */
function mark(at: HTMLElement): void {
  at.classList.remove("run-marked");
  // Taken there twice, it is shown twice: the browser has to see it without the mark in between.
  void at.offsetWidth;
  at.classList.add("run-marked");
  at.addEventListener("animationend", () => at.classList.remove("run-marked"), { once: true });
}

/** The address of a decision brings it to the box, once for each address. */
function useDecisionOfTheAddress(live: LiveRun, decision: string | null): void {
  useLayoutEffect(() => {
    if (decision) live.act({ kind: "go_to", decision });
  }, [live, decision]);
}

/** What an address names is of the plan its decision is about, unless it says another one. */
function useAddress(live: LiveRun, decision: string | null, search: EvidenceSearch) {
  const plan = useOfWindow(live, (model) => decision && model.planOf(decision));
  return useMemo(() => ({ ...(plan ? { of: plan } : {}), ...search }), [plan, search]);
}

/**
 * An address can name what a plan's card says, which stands in the thread: it takes the reader
 * there once, as soon as the thread has it. Who comes back to where they were stays there.
 */
function GoesToTheCard({
  address,
  named,
  isBack,
}: {
  address: EvidenceSearch;
  /** What the address says by itself, which the run cannot change. */
  named: string;
  isBack: boolean;
}) {
  const { live, goToPart } = useRunScreen();
  const { thread } = useWindow(live);
  const gone = useRef(isBack ? named : null);
  useLayoutEffect(() => {
    const part = cardPartAt(thread, address);
    if (gone.current === named || !thread) return;
    gone.current = named;
    // It paints what it goes to, which waits until this paint is done.
    if (part) queueMicrotask(() => goToPart(part.entry, part.block, null));
  }, [thread, address, named, goToPart]);
  return null;
}

/**
 * An address that raises the limit of the run opens its form for who may, and says so no more: a
 * reload or a way back does not open it again.
 */
function useLimitOfTheAddress(live: LiveRun, raises: boolean): void {
  const navigate = useNavigate();
  useLayoutEffect(() => {
    if (!raises) return;
    live.act({ kind: "usage", act: "raise_the_limit" });
    void navigate({
      to: ".",
      search: ({ raise: _, ...rest }: Record<string, unknown>) => rest,
      replace: true,
      resetScroll: false,
      state: true,
    } as never);
  }, [live, raises, navigate]);
}

/**
 * Whether the side chat stands beside the run. It is as the person left it, on this run or on
 * another, and it takes no focus when it was already there.
 */
function useSideChatAsLeft(live: LiveRun, runs: LiveRuns): boolean {
  useLayoutEffect(() => {
    if (runs.sideChatIsOpen === live.model.sideChatIsOpen) return;
    live.act({ kind: "chat", act: { kind: runs.sideChatIsOpen ? "open" : "close" } });
    live.takeFocus();
  }, [live, runs]);
  const isOpen = useOfWindow(live, (model) => model.sideChatIsOpen);
  const wasOpen = useRef(isOpen);
  useEffect(() => {
    // What the person did here, and not what the window held from another visit.
    if (wasOpen.current !== isOpen) runs.sideChatIsOpen = isOpen;
    if (wasOpen.current && !isOpen) {
      const { activeElement } = document;
      if (activeElement === document.body) focusOn(document.getElementById(SIDE_CHAT_BUTTON));
    }
    wasOpen.current = isOpen;
  }, [runs, isOpen]);
  return isOpen;
}

/** Puts the keyboard and the thread where the window asks, once what it asks for is on screen. */
function GoesWhereItAsks({
  live,
  scroll,
  foot,
}: {
  live: LiveRun;
  scroll: SteadyScroll;
  foot: RefObject<HTMLElement | null>;
}) {
  useWindow(live);
  useLayoutEffect(() => {
    const given = live.takeFocus();
    if (given) giveFocus(given, foot.current);
    if (live.takeToTheEnd()) scroll.toTheEnd();
  });
  return null;
}

function giveFocus({ to, by }: GivenFocus, foot: HTMLElement | null): void {
  const { activeElement: at } = document;
  // An answer of the daemon takes the focus from nobody who went on with something else.
  if (by === null && at !== document.body && !foot?.contains(at)) return;
  const byHand = matches(BY_HAND);
  switch (to) {
    case "confirmation":
      focusOn(document.getElementById(CONFIRMATION));
      break;
    case "chat_text": {
      const text = document.getElementById(QUESTION_FIELD);
      focusOn(byHand ? (text?.closest("aside") ?? null) : text);
      break;
    }
    case "text":
      if (!byHand || WRITES.has(by?.kind ?? "")) writeInTheBox();
      else if (at === document.body) focusOn(foot);
  }
}

/** The acts after which a person writes, so that the keyboard of a phone is what they expect. */
const WRITES: ReadonlySet<string> = new Set(["quote", "write_to", "open_note", "take_back"]);
