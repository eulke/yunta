// The app around the window of a run, for the suites that render it: its addresses, the pages it
// leads to, a daemon each test answers for, and the layout jsdom does not have.

import { onlineManager, QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  Link,
  Outlet,
  RouterProvider,
} from "@tanstack/react-router";
import { act, configure, render } from "@testing-library/react";
import { vi } from "vitest";
import { holdCodeReader } from "../../lib/codeReader";
import { codeReaderFromDisk } from "../../lib/codeReaderFromDisk";
import { ActiveProjectProvider } from "../../lib/project";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import {
  type InitializeResult,
  PROTOCOL_VERSION,
  type ProtocolError,
  type Role,
  type RunThread,
  type SubscriptionEvent,
  type WorkflowSummaryView,
} from "../../protocol/generated";
import { queryKeys, RealtimeProvider } from "../../protocol/queries";
import { draftsOf } from "../new-run/drafts";
import type { EvidenceSearch } from "./evidence/evidence";
import { RunWindowPage } from "./RunWindowPage";
import { planOfScript } from "./runWindowPlan";
import {
  type Moment,
  momentCalled,
  named,
  SCRIPT,
  SentWords,
  type VoicePage,
} from "./runWindowScript";

holdCodeReader(codeReaderFromDisk());

// Colours are the highlighter's own matter, and loading it is time each test would wait.
vi.mock("../../lib/highlighter", () => ({
  highlightCodeLines: async (lines: readonly string[]) =>
    lines.map((content) => [{ content, color: undefined }]),
}));

// After each act of a person it waits for a timer of the page, which here stands still until a test
// lets time pass.
configure({ asyncWrapper: (act_) => act_() });

const RUN = SCRIPT.run.id;
/** The line of code the script quotes, and the number it has on both sides of the change. */
const QUOTED_LINE = 8;
const QUOTED_CODE = "    .min(MAX_RETRY_DELAY_MS)";

export interface Asked {
  readonly method: string;
  // biome-ignore lint/suspicious/noExplicitAny: each step knows the method it reads the params of
  readonly params: any;
  readonly signal: AbortSignal | undefined;
  answer(result: unknown): void;
  refuse(error: ProtocolError): void;
}

/** The method of a request that only reads, or `null` for one that a step answers. */
function readMethod({ method, params }: Asked): string | null {
  switch (method) {
    case "run.get":
    case "run.thread":
    case "run.voice":
    case "provider.models":
    case "provider.status":
    case "provider.quotas":
      return method;
    case "decision.get":
      return params.text == null && !params.notes?.length ? method : null;
    case "side_chat.get":
      return params.after == null ? method : null;
    default:
      return null;
  }
}

/**
 * The daemon a test answers for. It answers each read from the moment the run is at, and keeps
 * everything else a person does for the test to answer.
 */
export class RunDaemon {
  at: Moment;
  chat = named(SCRIPT.chats, "empty");
  /** The page of the script each session answers with. */
  readonly voices = new Map<string, string>();
  /** What the page sent to an agent. */
  readonly words = new SentWords();
  /** Keeps every read until `answerReads`. */
  holds = false;
  held: Asked[] = [];
  /** The methods of the reads that came while they are kept. */
  reads: string[] = [];
  /** What a person did that no test took yet, oldest first. */
  readonly sent: Asked[] = [];
  /** The same requests, until one is answered. */
  unanswered: Asked[] = [];
  readonly opened: string[] = [];
  /** The workflow of the run, as the list of its project has it. */
  readonly workflow: WorkflowSummaryView = {
    name: SCRIPT.run.workflow,
    description: "",
    node_count: 5,
    place: { kind: "project" },
  };
  private chatWait: Asked | null = null;
  /** The first read of the side chat, until the test says what is in it or goes on. */
  private chatOpens: Asked | null = null;
  /**
   * The sessions whose reads count. A page opens the row of an agent at work by itself, so it
   * reads what no step asked for.
   */
  private readonly counted = new Set<string>();
  private socket: FakeSocket | null = null;
  /** The first read after a drop comes before the page says it is back. */
  private comesBack = false;
  /** That read, while the page catches up with it. */
  private catchesUp = false;
  private caught: Asked | null = null;
  readonly answers: Record<string, (params: never) => unknown> = {
    "daemon.status": () => ({ version: "0.1.0", live_runs: 1, waiting_runs: 0 }),
    "run.list": () => ({ items: [this.at.run] }),
    "run.plan": () => planOfScript(),
    "run.changes": () => ({ base: "abc1234", head: "def5678", files: [changedFile()] }),
    "run.events": () => ({ items: [] }),
    "workflow.list": () => ({ items: [this.workflow] }),
    "workspace.list": () => ({ items: [] }),
    "decision.mark_opened": ({ place }: { place: string }) => {
      this.opened.push(place);
      return { ok: true };
    },
  };

  constructor(
    moment: string,
    readonly role: Role = "approver",
  ) {
    this.at = momentCalled(moment);
    const initialized: InitializeResult = {
      protocol_version: PROTOCOL_VERSION,
      server_version: "0.1.0",
      capabilities: ["web"],
      role,
      actor_id: "ana",
    };
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(initialized);
    vi.spyOn(yuntaClient, "getOpenedPlaces").mockResolvedValue([]);
    vi.spyOn(yuntaClient, "call").mockImplementation(
      ((method: string, params: unknown, options?: { signal?: AbortSignal }) =>
        new Promise((resolve, reject) => {
          this.asked({
            method,
            params: params ?? {},
            signal: options?.signal,
            answer: (result) => resolve(structuredClone(result)),
            refuse: (error) => reject(new YuntaRpcError(error, 409)),
          });
        })) as typeof yuntaClient.call,
    );
  }

  private asked(asked: Asked): void {
    const { method, params } = asked;
    const read = readMethod(asked);
    if (read !== null) {
      const isFirst = document.querySelector(".run-window") === null;
      const isBack = this.comesBack && method === "run.get";
      if (isBack) this.comesBack = false;
      if (this.catchesUp && method === "run.get") {
        this.caught = asked;
        return;
      }
      const counts = method !== "run.voice" || this.counted.has(params.session_id);
      if (isFirst && method === "run.get") {
        // The page reads the run to know who may do what, and the window reads it again. A daemon
        // where nothing moved in between would hide what the window does with the second answer.
        asked.answer({ ...this.at.run, revision: this.at.run.revision - 1 });
        return;
      }
      if (!this.holds || isBack || !counts) {
        if (method === "side_chat.get") this.chatOpens = asked;
        else this.answerRead(asked);
        return;
      }
      this.reads.push(read);
      this.held.push(asked);
    } else if (method === "side_chat.get") {
      this.chatWait = asked;
    } else if (this.answers[method]) {
      asked.answer(this.answers[method](params as never));
    } else {
      this.sent.push(asked);
      this.unanswered.push(asked);
    }
  }

  protected answerRead(asked: Asked): void {
    const { method, params } = asked;
    const isHere = params.run_id === undefined || params.run_id === this.at.run.id;
    switch (method) {
      case "run.get":
        asked.answer(isHere ? this.at.run : { ...this.at.run, id: params.run_id });
        break;
      case "run.thread":
        asked.answer(this.thread());
        break;
      case "decision.get": {
        const view = this.at.decisions.find(({ id }) => id === params.decision_id);
        if (view) asked.answer(view);
        else asked.refuse({ code: "not_found", problem: "It is closed." });
        break;
      }
      case "run.voice":
        asked.answer(this.voice(params));
        break;
      case "side_chat.get":
        asked.answer(this.chat);
        break;
      case "provider.models":
        asked.answer(this.at.models);
        break;
      case "provider.status":
        asked.answer([]);
        break;
      case "provider.quotas":
        asked.answer(SCRIPT.quotas);
        break;
    }
  }

  protected thread(): RunThread {
    return this.words.thread(this.at);
  }

  protected voice({ session_id, before }: { session_id: string; before?: string }): VoicePage {
    return named(SCRIPT.voices, before ?? this.voices.get(session_id) ?? "nothing");
  }

  /** Answers what it kept, with the run as it was at `asAt` when that is given. */
  answerReads(asAt?: string): void {
    const now = this.at;
    if (asAt) this.at = momentCalled(asAt);
    for (const asked of this.held.splice(0)) this.answerRead(asked);
    this.at = now;
  }

  failReads(problem: string): void {
    for (const asked of this.held.splice(0)) asked.refuse({ code: "unavailable", problem });
  }

  /** The person opens the row of `session`: from here on what it reads counts. */
  counts(session: string): void {
    this.counted.add(session);
  }

  /** Takes the oldest request without an answer that `is` one. */
  next(is: (asked: Asked) => boolean): Asked {
    const at = this.unanswered.findIndex(is);
    const [asked] = at < 0 ? [] : this.unanswered.splice(at, 1);
    if (!asked) throw new Error("no request waits for it");
    return asked;
  }

  /** Leaves what the person did after the first `count` acts for nobody to take or answer. */
  forget(count: number): void {
    const forgotten = this.sent.splice(count);
    this.unanswered = this.unanswered.filter((asked) => !forgotten.includes(asked));
  }

  /** Whether the side chat waits for more to be said. */
  get chatWaits(): boolean {
    return this.chatWait !== null && !this.chatWait.signal?.aborted;
  }

  /** Whether the page asked something of the side chat that has no answer. */
  get chatIsAsked(): boolean {
    const isOfTheChat = ({ method }: Asked) => method.startsWith("side_chat.");
    const asked = [...this.unanswered, ...this.held].some(isOfTheChat);
    return asked || this.chatWaits || this.chatOpens !== null;
  }

  /** The side chat opens with what is in it. */
  chatIsRead(): void {
    this.chatOpens?.answer(this.chat);
    this.chatOpens = null;
  }

  /**
   * The side chat says `chat`, to each request about it that has no answer. A page that asked for
   * nothing hears nothing.
   */
  chatIs(chat: string): void {
    this.chat = named(SCRIPT.chats, chat);
    const isOfTheChat = ({ method }: Asked) => method.startsWith("side_chat.");
    const asked = [...this.unanswered, ...this.held].filter(isOfTheChat);
    this.unanswered = this.unanswered.filter((one) => !isOfTheChat(one));
    this.held = this.held.filter((one) => !isOfTheChat(one));
    if (asked.length === 0 && this.chatWaits && this.chatWait) asked.push(this.chatWait);
    this.chatWait = null;
    for (const one of asked) one.answer(this.chat);
    this.chatIsRead();
  }

  // What the daemon says by itself.

  /** The socket the page opened. */
  connect(socket: FakeSocket): void {
    this.socket = socket;
  }

  push(event: SubscriptionEvent): void {
    this.socket?.push(event);
  }

  moves(to: string): void {
    this.at = momentCalled(to);
    this.says(this.at);
  }

  /** Pushes a run as it is at `moment`, whether or not it is where the run is. */
  says({ run }: Moment): void {
    this.push({
      kind: "run_changed",
      topic: `run:${run.id}`,
      change: { run_id: run.id, revision: run.revision, snapshot: run },
    } as SubscriptionEvent);
  }

  /** The live connection closes under the page, which opens another one by itself. */
  loses(): void {
    this.socket?.close(1006);
  }

  drops(): void {
    this.unanswered = [];
    this.held = [];
    this.comesBack = false;
    this.catchesUp = false;
    this.caught = null;
  }

  /** It answers again, all but the read the page catches up with. */
  resyncs(): void {
    this.drops();
    this.catchesUp = true;
  }

  returns(): void {
    this.catchesUp = false;
    if (this.caught) this.answerRead(this.caught);
    else this.comesBack = true;
    this.caught = null;
  }
}

/** A change with the line the script quotes at both of its sides. */
function changedFile() {
  const context = Array.from({ length: QUOTED_LINE - 1 }, (_, at) => ({
    kind: "context",
    old: at + 1,
    new: at + 1,
    text: `line ${at + 1}`,
  }));
  return {
    path: "src/retry.rs",
    added: 1,
    removed: 1,
    lines: [
      ...context,
      { kind: "removed", old: QUOTED_LINE, text: QUOTED_CODE },
      { kind: "added", new: QUOTED_LINE, text: QUOTED_CODE },
    ],
  };
}

/** The live connection of the page, which opens and shakes hands by itself. */
export class FakeSocket {
  readyState = WebSocket.CONNECTING as number;
  onopen: (() => void) | null = null;
  onmessage: ((event: { data: string }) => void) | null = null;
  onerror: (() => void) | null = null;
  onclose: ((event: { code: number }) => void) | null = null;
  readonly topics: string[] = [];

  constructor() {
    queueMicrotask(() => {
      this.readyState = WebSocket.OPEN;
      this.onopen?.();
    });
  }

  send(frame: string): void {
    const { id, method, params } = JSON.parse(frame);
    if (method === "subscribe") this.topics.push(params.topic);
    if (id == null) return;
    const result = method === "initialize" ? { protocol_version: PROTOCOL_VERSION } : {};
    queueMicrotask(() => this.receive({ jsonrpc: "2.0", id, result }));
  }

  push(event: SubscriptionEvent): void {
    this.receive({ jsonrpc: "2.0", method: "subscription.event", params: event });
  }

  private receive(frame: unknown): void {
    this.onmessage?.({ data: JSON.stringify(frame) });
  }

  close(code = 1000): void {
    this.readyState = WebSocket.CLOSED;
    this.onclose?.({ code });
  }
}

/** Where New run would start: the run it follows, and the words that came with the person. */
function NewRunStandsIn({ follows, queries }: { follows: string; queries: QueryClient }) {
  const run = queries.getQueryData<Moment["run"]>(queryKeys.run(follows));
  if (!run) return null;
  const { model } = draftsOf(queries, "ana").following(run, { project: null, workspace: null });
  const box = model.textBox();
  return <output>{"text" in box ? box.text : ""}</output>;
}

export const RUN_ADDRESS = `/runs/${RUN}`;

/** Opens the app at `at`, with a link to the run of the script and one away from it. */
export function renderRunApp(daemon: RunDaemon, at = "/work") {
  const queries = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const rootRoute = createRootRoute({
    component: () => (
      <>
        <nav>
          <Link to={RUN_ADDRESS as never}>Open the run</Link>
          <Link to={"/work" as never}>Go elsewhere</Link>
        </nav>
        <Outlet />
      </>
    ),
  });
  const evidence = (search: Record<string, unknown>): EvidenceSearch =>
    Object.fromEntries(Object.entries(search).map(([name, value]) => [name, String(value)]));
  const run = createRoute({
    getParentRoute: () => rootRoute,
    path: "/runs/$runId",
    validateSearch: evidence,
    component: () => {
      const { runId } = run.useParams();
      const { raise, ...search } = run.useSearch() as EvidenceSearch & { raise?: string };
      return (
        <RunWindowPage key={runId} runId={runId} search={search} raisesLimit={raise === "limit"} />
      );
    },
  });
  const decision = createRoute({
    getParentRoute: () => rootRoute,
    path: "/runs/$runId/decisions/$decisionId",
    validateSearch: evidence,
    component: () => {
      const { runId, decisionId } = decision.useParams();
      return (
        <RunWindowPage
          key={runId}
          runId={runId}
          decisionId={decisionId}
          search={decision.useSearch()}
        />
      );
    },
  });
  const newRun = createRoute({
    getParentRoute: () => rootRoute,
    path: "/new",
    component: () => (
      <NewRunStandsIn
        follows={(newRun.useSearch() as { follows: string }).follows}
        queries={queries}
      />
    ),
  });
  const page = (path: string) =>
    createRoute({ getParentRoute: () => rootRoute, path, component: () => <p>{path}</p> });
  const router = createRouter({
    routeTree: rootRoute.addChildren([
      run,
      decision,
      newRun,
      page("/work"),
      page("/health"),
      page("/settings/$scope"),
      page("/editor/$workflow"),
    ]),
    history: createMemoryHistory({ initialEntries: [at] }),
  });
  const shown = render(
    <QueryClientProvider client={queries}>
      <ActiveProjectProvider>
        <RealtimeProvider
          wsFactory={() => {
            const socket = new FakeSocket();
            daemon.connect(socket);
            return socket as unknown as WebSocket;
          }}
        >
          <RouterProvider router={router} />
        </RealtimeProvider>
      </ActiveProjectProvider>
    </QueryClientProvider>,
  );
  return { router, queries, ...shown };
}

/** Turns of the event loop a step waits for: the screen's reads, renders and effects chain. */
const SETTLE_TURNS = 8;

/** Lets everything on its way land. The clock of the page does not move. */
export async function settle() {
  for (let turn = 0; turn < SETTLE_TURNS; turn += 1) await passes(0);
}

/** Lets `ms` pass on the clock of the page. */
export async function passes(ms: number) {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
}

/**
 * Lets the pane an address opens read what it shows. It asks once the thread is there, inside a
 * turn of the clock, and a timer set inside a turn is due a millisecond after it.
 */
export async function paneIsRead() {
  await passes(1);
  await settle();
}
/** Long enough for the next frame of the page, in milliseconds. */
export const FRAME = 20;

/** The height every entry of the thread has here, and the pane that shows one of them. */
export const ROW = 300;
const PANE_TOP = 100;

/**
 * Gives the thread the layout jsdom does not have: entries of one height, one under the other, in
 * a pane as tall as `pane`. Every other element stands nowhere. `heights` holds the ones that
 * differ, by id. An entry with a block of a plan's card named there is as tall as its blocks, each
 * of them one under the other.
 */
export class Layout {
  readonly heights = new Map<string, number>();
  private readonly watched = new Set<() => void>();

  constructor(public pane = ROW) {
    const { heights } = this;
    const blocksOf = (entry: Element) => {
      const blocks = [...entry.querySelectorAll(".plan-block")];
      return blocks.some(({ id }) => heights.has(id)) ? blocks : [];
    };
    const sumOf = (elements: readonly Element[]) =>
      elements.reduce((sum, { id }) => sum + (heights.get(id) ?? 0), 0);
    const heightOf = (entry: Element) => heights.get(entry.id) ?? (sumOf(blocksOf(entry)) || ROW);
    const entriesOf = (scroll: Element) => [...(scroll.firstElementChild?.children ?? [])];
    const total = (scroll: Element) =>
      entriesOf(scroll).reduce((sum, entry) => sum + heightOf(entry), 0);
    const roomIn = ({ firstElementChild: list }: Element) =>
      list instanceof HTMLElement
        ? Number.parseFloat(list.style.getPropertyValue("--run-room") || "0")
        : 0;
    const isThread = (element: Element) => element.classList.contains("run-scroll");
    /** The height that an observer hears of. What stands nowhere always has another. */
    const sizeOf = (element: Element) => {
      if (isThread(element)) return layout.pane;
      const { parentElement } = element;
      return parentElement && isThread(parentElement) ? total(parentElement) : Number.NaN;
    };
    const layout = this;
    const watched = this.watched;
    vi.stubGlobal(
      "ResizeObserver",
      class {
        private readonly sizes = new Map<Element, number>();
        private readonly tell: () => void;
        constructor(changed: (sizes: never[]) => void) {
          const { sizes } = this;
          this.tell = () => {
            const other = [...sizes].filter(([element, size]) => sizeOf(element) !== size);
            for (const [element] of other) sizes.set(element, sizeOf(element));
            if (other.length > 0) changed([]);
          };
        }
        observe(element: Element) {
          this.sizes.set(element, Number.NaN);
          watched.add(this.tell);
        }
        unobserve() {}
        disconnect() {
          watched.delete(this.tell);
        }
      },
    );
    vi.spyOn(Element.prototype, "getBoundingClientRect").mockImplementation(function (
      this: Element,
    ) {
      if (isThread(this)) return new DOMRect(0, PANE_TOP, ROW, layout.pane);
      const scroll = this.closest(".run-scroll");
      const entries = scroll ? entriesOf(scroll) : [];
      const at = entries.findIndex((entry) => entry.contains(this));
      if (!scroll || at < 0) return new DOMRect();
      const over = entries.slice(0, at).reduce((sum, entry) => sum + heightOf(entry), 0);
      const top = PANE_TOP + over - scroll.scrollTop;
      // The header of a card stays over its blocks, and here it is a line with no height.
      if (this.matches("[data-covers]")) return new DOMRect(0, Math.max(top, PANE_TOP), ROW, 0);
      const blocks = blocksOf(entries[at] as Element);
      const block = blocks.findIndex((one) => one.contains(this));
      if (block >= 0) {
        const { id } = blocks[block] as Element;
        const first = top + sumOf(blocks.slice(0, block));
        return new DOMRect(0, first, ROW, heights.get(id) ?? 0);
      }
      return new DOMRect(0, top, ROW, heightOf(entries[at] as Element));
    });
    vi.spyOn(Element.prototype, "scrollHeight", "get").mockImplementation(function (this: Element) {
      return isThread(this) ? Math.max(total(this) + roomIn(this), layout.pane) : 0;
    });
    vi.spyOn(Element.prototype, "clientHeight", "get").mockImplementation(function (this: Element) {
      return isThread(this) ? layout.pane : 0;
    });
    // As a browser does, no pane scrolls over its first line or past its last.
    const tops = new WeakMap<Element, number>();
    const most = (element: Element) => Math.max(0, element.scrollHeight - element.clientHeight);
    vi.spyOn(Element.prototype, "scrollTop", "get").mockImplementation(function (this: Element) {
      const top = Math.min(tops.get(this) ?? 0, most(this));
      tops.set(this, top);
      return top;
    });
    vi.spyOn(Element.prototype, "scrollTop", "set").mockImplementation(function (
      this: Element,
      top: number,
    ) {
      tops.set(this, Math.min(Math.max(0, top), most(this)));
    });
  }

  /**
   * The browser tells the page that something has another size. A pane that has no more to show
   * scrolls by itself, and says so after.
   */
  async changed() {
    await act(async () => {
      for (const pane of document.querySelectorAll(".run-scroll")) void pane.scrollTop;
      for (const tell of [...this.watched]) tell();
      for (const pane of document.querySelectorAll(".run-scroll")) {
        pane.dispatchEvent(new Event("scroll"));
      }
    });
  }

  /** How far under the top of its pane the first line of `entry` is, in pixels. */
  static under(entry: string): number {
    const element = document.getElementById(`entry-${entry}`);
    if (!element) throw new Error(`the thread has no \`${entry}\``);
    return element.getBoundingClientRect().top - PANE_TOP;
  }
}

/** Everything else a browser has and jsdom does not. `byHand` is a phone: narrow, with a finger. */
export function onScreen({ byHand = false }: { byHand?: boolean } = {}): Sight {
  vi.useFakeTimers({
    now: SCRIPT.now,
    toFake: ["Date", "setTimeout", "clearTimeout", "setInterval", "clearInterval"],
  });
  vi.stubGlobal("matchMedia", (media: string) => ({
    matches: byHand && (media.includes("coarse") || /width < \d+px/.test(media)),
    media,
    addEventListener: () => {},
    removeEventListener: () => {},
  }));
  vi.stubGlobal("scrollTo", () => {});
  // A browser answers with a promise, which an effect cannot hand back as its way to clean up.
  Element.prototype.scrollIntoView = () => Promise.resolve();
  Element.prototype.scrollBy = () => {};
  Element.prototype.hasPointerCapture = () => false;
  Element.prototype.releasePointerCapture = () => {};
  return new Sight();
}

/** What of the thread is in sight, which jsdom never says by itself. */
export class Sight {
  private readonly watched = new Map<Set<Element>, IntersectionObserverCallback>();

  constructor() {
    const { watched } = this;
    vi.stubGlobal(
      "IntersectionObserver",
      class {
        private readonly elements = new Set<Element>();
        constructor(told: IntersectionObserverCallback) {
          watched.set(this.elements, told);
        }
        observe(element: Element) {
          this.elements.add(element);
        }
        disconnect() {
          watched.delete(this.elements);
        }
      },
    );
  }

  /** The reader scrolls to `element`, or away from it. */
  async comes(element: Element, isIntersecting = true) {
    await act(async () => {
      const seen = { target: element, isIntersecting } as IntersectionObserverEntry;
      for (const [elements, tell] of [...this.watched]) {
        if (elements.has(element)) tell([seen], {} as IntersectionObserver);
      }
    });
  }
}

export function offScreen() {
  // jsdom sets its next frame on this clock, and asks for no other while that one waits: left on a
  // clock that goes away, it takes with it the frames of every test after this one.
  vi.advanceTimersByTime(FRAME);
  onlineManager.setOnline(true);
  window.sessionStorage.clear();
  window.localStorage.clear();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
}
