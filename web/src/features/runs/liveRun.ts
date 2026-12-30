import { type QueryClient, replaceEqualDeep } from "@tanstack/react-query";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import type {
  DecisionMarkOpenedParams,
  MethodName,
  MethodParams,
  MethodResult,
  ProtocolError,
  RunStartParams,
  RunThread,
  RunView,
  SideChatGetParams,
  ThreadEntry,
  VoiceMessage,
} from "../../protocol/generated";
import { queryKeys } from "../../protocol/queries";
import { latest } from "../../protocol/toldRuns";
import type { LeftPlace } from "./leftPlace";
import { heldOpen, rowsKept } from "./rowsKept";
import type { Action, Call, Focus, Link, Opens, Reaction, RunWindow, Written } from "./runWindow";

/** A place nobody recorded as opened is told to the daemon again this many times: 2, 4 and 8 s. */
const MARK_TRIES = 3;
/** Long enough for a daemon that restarts to answer the second or the third try. */
const MARK_AGAIN_MS = 2_000;
/** The clock the header and the box read moves once a second, as a person reads one. */
const TICK_MS = 1_000;

type LiveAction = Action | { kind: "confirm"; onResolved: (run: RunView) => void };

/** Where the keyboard goes, and the act of the person that sends it there: `null` for an answer. */
export interface GivenFocus {
  readonly to: Focus;
  readonly by: Action | null;
}

/** Something a part of the screen paints, with a number that moves when it changes. */
class Painted {
  private changes = 0;
  private readonly painters = new Set<() => void>();

  /** For `useSyncExternalStore`, with `version` as its snapshot. */
  readonly subscribe = (paint: () => void): (() => void) => {
    this.painters.add(paint);
    return () => this.painters.delete(paint);
  };

  readonly version = (): number => this.changes;

  changed(): void {
    this.changes += 1;
    for (const paint of this.painters) paint();
  }
}

/**
 * The window of one run connected to the daemon and to React. It sends what the model asks to
 * send, hands each answer back, and tells the parts of the screen when to paint.
 *
 * Three things paint apart, so that none makes the others do it: the window; what one session
 * says, which grows many times a second; and the clock, which only the parts that show a time
 * read.
 *
 * It outlives the page that shows it: what a person wrote waits for them to come back, and a
 * message on its way arrives after they leave. `keep` holds it over a reload too.
 */
export class LiveRun {
  /** Where the person left by a link, until they are back. */
  left: LeftPlace | null = null;
  /** Whether whoever reads the thread keeps a row of it as it is. */
  keeps: (row: ThreadEntry) => boolean = () => false;
  /** The rows that are over and stay open, because the person reads them. */
  heldOpen: ReadonlySet<string> = new Set();
  readonly window = new Painted();
  readonly clock = new Painted();
  private readonly voices = new Map<string, Painted>();
  /** How many parts of the screen show each session. The daemon is asked while there is one. */
  private readonly listeners = new Map<string, number>();
  private readonly openers = new Set<(opens: Opens) => void>();
  private focus: GivenFocus | null = null;
  private goesToTheEnd = false;
  /** The answers kept back, or `null` while each lands as it comes. */
  private keptBack: (() => void)[] | null = null;
  /** The request that waits for the side chat to say more. */
  private chatWait: AbortController | null = null;
  private link: Link["kind"] = "online";
  /** How many times the link dropped: a refusal from before the last one says nothing. */
  private drops = 0;
  /** The places the daemon still has to be told were opened, after every try failed. */
  private unmarked: DecisionMarkOpenedParams[] = [];
  private readonly openedPlacesFailures = new Map<string, ProtocolError>();
  private held: string | null = null;

  constructor(
    readonly model: RunWindow,
    private readonly queries: QueryClient,
    private readonly keep: (written: Written | null) => void,
  ) {}

  voice(session: string): Painted {
    const voice = this.voices.get(session) ?? new Painted();
    this.voices.set(session, voice);
    return voice;
  }

  // On screen.

  /** Puts the window on screen, until the function it returns is called. */
  show(): () => void {
    this.act({ kind: "open" });
    const ticks = setInterval(() => {
      for (const call of this.model.tick(Date.now()).send) this.send(call);
      this.clock.changed();
    }, TICK_MS);
    return () => {
      clearInterval(ticks);
      this.letAnswersLand();
      this.act({ kind: "leave" });
      this.stopWaitingForTheChat();
    };
  }

  /** Reads what `session` says and goes on hearing it, until the function it returns is called. */
  listen(session: string): () => void {
    const listeners = this.listeners.get(session) ?? 0;
    this.listeners.set(session, listeners + 1);
    if (listeners === 0) this.act({ kind: "listen_to", session });
    return () => {
      const left = (this.listeners.get(session) ?? 1) - 1;
      this.listeners.set(session, left);
      if (left === 0) this.act({ kind: "stop_listening", session });
    };
  }

  /** Calls `open` with each thing only the screen can open. */
  onOpens(open: (opens: Opens) => void): () => void {
    this.openers.add(open);
    return () => this.openers.delete(open);
  }

  /** The focus the last step gave, once. */
  takeFocus(): GivenFocus | null {
    const { focus } = this;
    this.focus = null;
    return focus;
  }

  /** Whether the last step takes the thread to its end, once. */
  takeToTheEnd(): boolean {
    const { goesToTheEnd } = this;
    this.goesToTheEnd = false;
    return goesToTheEnd;
  }

  // What the person does.

  act(action: LiveAction): void {
    this.react(this.model.act(action, Date.now()), action);
  }

  /**
   * Keeps the daemon's answers back until `letAnswersLand`, while a control is pressed. An answer
   * that paints another box moves that control, and a press that ends on another element is no
   * click: the act would be lost, or be another one.
   */
  keepAnswersBack(): void {
    this.keptBack ??= [];
  }

  letAnswersLand(): void {
    const answers = this.keptBack ?? [];
    this.keptBack = null;
    for (const land of answers) land();
  }

  // What the daemon says by itself.

  runChanged(run: RunView): void {
    this.land(() => this.runRead(run));
  }

  /** A frame of what an agent says. Only the part that shows its session paints. */
  heard(frame: VoiceMessage): void {
    this.land(() => {
      this.model.heard(frame, Date.now());
      this.voices.get(frame.session_id)?.changed();
    });
  }

  /** Frames of what the agents say were lost on the way here. */
  lagged(): void {
    this.land(() => this.react(this.model.lagged()));
  }

  /** Returns the last non-404 error encountered while loading opened places for `decision`. */
  openedPlacesError(decision: string | null): ProtocolError | null {
    if (!decision) return null;
    return this.openedPlacesFailures.get(decision) ?? null;
  }

  /** Retries loading opened places for `decision`. */
  retryOpenedPlaces(decision: string): void {
    void this.readOpenedPlaces(decision);
  }

  /** The daemon lost some of what it had to say here, or a decision moved with no new revision. */
  readAgain(): void {
    this.act({ kind: "open" });
  }

  /** The screen reaches the daemon in another way. `online` says when it is back. */
  linked(link: Exclude<Link, { kind: "online" | "resyncing" }>): void {
    this.drops += 1;
    this.stopWaitingForTheChat();
    this.goes(link);
  }

  /**
   * In touch with the daemon. After a drop, what the run did meanwhile comes first, so that nobody
   * signs what is no longer there.
   */
  async online(): Promise<void> {
    if (this.link === "online" || this.link === "resyncing") return;
    const { drops } = this;
    this.goes({ kind: "resyncing" });
    try {
      const read = await yuntaClient.call("run.get", { run_id: this.model.id });
      if (drops === this.drops) this.runChanged(read);
    } catch {
      // Everything is read again below, and that says what is wrong.
    }
    if (drops !== this.drops) return;
    this.goes({ kind: "online" });
    for (const params of this.unmarked.splice(0)) this.markOpened(params);
  }

  private goes(link: Link): void {
    this.link = link.kind;
    this.land(() => this.react(this.model.linked(link)));
  }

  // Between the model and the daemon.

  private land(answer: () => void): void {
    if (this.keptBack) this.keptBack.push(answer);
    else answer();
  }

  private react({ send, focus, toTheEnd, open }: Reaction, by: LiveAction | null = null): void {
    if (focus) this.focus = { to: focus, by };
    this.goesToTheEnd ||= toTheEnd;
    for (const call of send) this.send(call, by && "onResolved" in by ? by.onResolved : undefined);
    if (!this.model.sideChatIsOpen) this.stopWaitingForTheChat();
    this.changed();
    if (open) for (const opener of this.openers) opener(open);
  }

  private threadRead(thread: RunThread): Reaction {
    const { model, keeps } = this;
    const before = model.thread;
    const kept = rowsKept(before, thread, keeps);
    this.heldOpen = heldOpen(before, this.heldOpen, kept, keeps);
    // An entry that says the same stays the same object, and its row does not paint again.
    return model.threadRead(replaceEqualDeep(before, kept));
  }

  private changed(): void {
    const written = this.model.written();
    const held = JSON.stringify(written);
    if (held !== this.held) {
      this.held = held;
      this.keep(written);
    }
    this.window.changed();
  }

  private send(call: Call, onResolved?: (run: RunView) => void): void {
    const { model } = this;
    const refused = (error: ProtocolError) => model.refused(error);
    const acted = (run: RunView) => {
      this.runMoved(run);
      return model.runActed(run, Date.now());
    };
    switch (call.kind) {
      case "read_run":
        this.ask(
          "run.get",
          call.params,
          (run) => {
            this.runRead(run);
            return null;
          },
          (error) => model.runUnread(error),
        );
        break;
      case "read_thread":
        this.ask(
          "run.thread",
          call.params,
          (thread) => this.threadRead(thread),
          (error) => model.threadUnread(error),
        );
        break;
      case "read_decision": {
        const { decision_id: decision } = call.params;
        void this.readOpenedPlaces(decision);
        this.ask(
          "decision.get",
          call.params,
          (view) => model.decisionRead(call.ticket, view, Date.now()),
          (error) => model.decisionUnread(call.ticket, error),
        );
        break;
      }
      case "read_models":
        this.ask(
          "provider.models",
          { refresh: call.refresh },
          (lists) => model.modelsRead(call.refresh, lists),
          () => model.modelsUnread(call.refresh),
        );
        break;
      case "read_providers":
        // Without an answer the person goes on with what the lists of models say.
        this.ask(
          "provider.status",
          {},
          (providers) => model.providersRead(providers),
          () => null,
        );
        break;
      case "read_quotas":
        this.ask(
          "provider.quotas",
          call.params,
          (quotas) => model.quotasRead(call.refresh, quotas),
          () => model.quotasUnread(),
        );
        break;
      case "read_voice": {
        const { session_id: session } = call.params;
        const paint = (reaction: Reaction) => {
          this.voices.get(session)?.changed();
          return reaction;
        };
        this.ask(
          "run.voice",
          call.params,
          (page) => paint(model.voiceRead(call.params, page, Date.now())),
          (error) => paint(model.voiceUnread(call.params, error)),
        );
        break;
      }
      case "keep_note":
        this.ask(
          "decision.note",
          call.params,
          (view) => model.noteKept(call.ticket, view),
          (error) => model.noteRefused(call.ticket, error),
        );
        break;
      case "mark_opened":
        this.markOpened(call.params);
        break;
      case "steer":
        this.ask(
          "session.steer",
          call.params,
          () => model.messageAccepted(call.ticket),
          (error) => model.messageRefused(call.ticket, error),
        );
        break;
      case "interrupt":
        this.ask("session.interrupt", call.params, () => model.interrupted(), refused);
        break;
      case "resolve":
        this.ask(
          "decision.resolve",
          onResolved ? { ...call.params, return_after_commit: false } : call.params,
          (result) => {
            this.runMoved(result.run);
            const next = model.answered(call.ticket, result, Date.now());
            onResolved?.(result.run);
            return next;
          },
          (error) => model.answerRefused(call.ticket, error),
        );
        break;
      case "stop":
        this.ask("run.stop", call.params, acted, refused);
        break;
      case "close":
        this.ask("run.close", call.params, acted, refused);
        break;
      case "resume":
        this.ask(
          "run.resume",
          call.params,
          (result) => {
            this.runMoved(result.run);
            return model.resumed(result, Date.now());
          },
          refused,
        );
        break;
      case "grant":
        this.ask(
          "run.grant",
          call.params,
          (result) => {
            this.runMoved(result.run);
            return model.granted(result, Date.now());
          },
          refused,
        );
        break;
      case "preview_grant":
        this.ask(
          "run.grant_preview",
          call.params,
          (preview) => model.grantPreviewed(call.ticket, preview, Date.now()),
          (error) => model.grantUnpreviewed(call.ticket, error),
        );
        break;
      case "delete":
        this.ask(
          "run.delete",
          call.params,
          () => {
            void this.queries.invalidateQueries({ queryKey: ["runs"] });
            return model.deleted();
          },
          refused,
        );
        break;
      case "start":
        this.start(call.params);
        break;
      case "sync":
        this.ask(
          "run.sync",
          call.params,
          (run) => {
            this.runRead(run);
            return null;
          },
          refused,
        );
        break;
      case "read_chat":
        this.readChat(call.params);
        break;
      case "ask":
        this.ask(
          "side_chat.ask",
          call.params,
          (chat) => model.questionTaken(chat),
          (error) => model.questionRefused(error),
        );
        break;
      case "stop_chat":
        this.ask(
          "side_chat.stop",
          call.params,
          (chat) => model.chatRead(chat),
          (error) => model.chatUnread(error),
        );
        break;
    }
  }

  /** Sends one request. What it answers lands even if the link dropped since; a refusal does not. */
  private ask<M extends MethodName>(
    method: M,
    params: MethodParams<M>,
    answered: (result: MethodResult<M>) => Reaction | null,
    refused: (error: ProtocolError) => Reaction | null,
  ): void {
    const { drops } = this;
    const land = (tell: () => Reaction | null) =>
      this.land(() => {
        const reaction = tell();
        if (reaction) this.react(reaction);
      });
    yuntaClient.call(method, params).then(
      (result) => land(() => answered(result)),
      (error) => {
        if (drops === this.drops) land(() => refused(protocolError(error)));
      },
    );
  }

  private runRead(run: RunView): void {
    this.runMoved(run);
    this.react(this.model.runRead(replaceEqualDeep(this.model.run, run), Date.now()));
  }

  /**
   * The other screens read the run from the cache. One that left it, as a deleted run does, is
   * not put back by an answer from before.
   */
  private runMoved(run: RunView): void {
    this.queries.setQueryData<RunView>(queryKeys.run(run.id), (held) => held && latest(run, held));
  }

  private start(params: RunStartParams): void {
    this.ask(
      "run.start",
      params,
      (result) => {
        const { warnings: _, ...run } = result;
        // The next run's window paints whole at once.
        this.queries.setQueryData<RunView>(queryKeys.run(run.id), (held) => latest(run, held));
        void this.queries.invalidateQueries({ queryKey: ["runs"] });
        return this.model.started(result);
      },
      (error) => this.model.refused(error),
    );
  }

  /** Reads the side chat. A read that waits for more holds a connection of its own. */
  private readChat(params: SideChatGetParams): void {
    this.stopWaitingForTheChat();
    const wait = new AbortController();
    this.chatWait = wait;
    const land = (tell: () => Reaction) => {
      if (wait.signal.aborted) return;
      this.chatWait = null;
      this.land(() => this.react(tell()));
    };
    yuntaClient.call("side_chat.get", params, { signal: wait.signal }).then(
      (chat) => land(() => this.model.chatRead(chat)),
      (error) => land(() => this.model.chatUnread(protocolError(error))),
    );
  }

  private stopWaitingForTheChat(): void {
    this.chatWait?.abort();
    this.chatWait = null;
  }

  private async readOpenedPlaces(decision: string): Promise<void> {
    try {
      const places = await yuntaClient.getOpenedPlaces(decision);
      const hadError = this.openedPlacesFailures.delete(decision);
      if (places.length === 0) {
        if (hadError) this.changed();
        return;
      }
      this.model.openedPlaces(decision, places);
      this.changed();
    } catch (error) {
      if (error instanceof DOMException && error.name === "AbortError") {
        return;
      }
      if (
        error instanceof YuntaRpcError &&
        (error.code === "not_found" || error.httpStatus === 404)
      ) {
        if (this.openedPlacesFailures.delete(decision)) {
          this.changed();
        }
        return;
      }
      this.openedPlacesFailures.set(decision, protocolError(error));
      this.changed();
    }
  }

  private markOpened(params: DecisionMarkOpenedParams, tries = 0): void {
    yuntaClient.call("decision.mark_opened", params).catch((error: unknown) => {
      if (!mayPass(error)) return;
      if (tries < MARK_TRIES) {
        setTimeout(() => this.markOpened(params, tries + 1), MARK_AGAIN_MS * 2 ** tries);
      } else {
        this.unmarked.push(params);
      }
    });
  }
}

/** Whether the same request can succeed later: the daemon did not answer, or could not. */
function mayPass(error: unknown): boolean {
  return (
    error instanceof YuntaRpcError && (error.code === "unavailable" || error.code === "internal")
  );
}

function protocolError(error: unknown): ProtocolError {
  if (error instanceof YuntaRpcError) {
    const { code, problem, fix, rule, faultId, retryAfterMs, data } = error;
    return {
      code,
      problem,
      ...(fix ? { fix } : {}),
      ...(rule ? { rule } : {}),
      ...(faultId ? { fault_id: faultId } : {}),
      ...(retryAfterMs !== undefined ? { retry_after_ms: retryAfterMs } : {}),
      data,
    };
  }
  const problem = error instanceof Error ? error.message : "An unexpected error occurred.";
  return { code: "internal", problem };
}
