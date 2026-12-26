// Runs every case of the shared script on the bare `RunWindow`, through what a screen reads and calls
// and nothing else, so a rule that fails here is the model's and not a screen's.
// `crates/render/tests/run_window_script.rs` is the same driver for the Rust twin.
//
// Reached by: `crates/testkit/data/run_window_script.json`, `crates/protocol/src/thread.rs`, `crates/protocol/src/side_chat.rs`.

import { describe, expect, it } from "vitest";
import type {
  DecisionGetParams,
  ErrorCode,
  ProtocolError,
  SideChat,
  ThreadEntryBody,
} from "../../protocol/generated";
import { shownRows } from "../models/modelPicker";
import {
  type Action,
  type Call,
  type ChatRow,
  type Confirmation,
  changesSay,
  checksSay,
  decisionSays,
  type ExchangeView,
  type Focus,
  failureSays,
  followsSay,
  messageSays,
  type Opens,
  type OutgoingMessage,
  outcomeRows,
  planSays,
  type Quoted,
  quoteWords,
  type Reaction,
  RunWindow,
  restsFolded,
  type Said,
  type Ticket,
  type TonedLine,
  toolsSummary,
  type Writing,
  type Written,
} from "./runWindow";
import {
  type Moment,
  momentCalled,
  named,
  readWithWords,
  SCRIPT,
  type ScriptCase,
  type ScriptPlace,
  type ShownBox,
  type ShownChatRow,
  type ShownConfirmation,
  type ShownOpens,
  type ShownSaid,
  type Step,
} from "./runWindowScript";

/** A screen ticks once a second. */
const TICK_MS = 1_000;

type StepOf<K extends Step["step"]> = Extract<Step, { step: K }>;
type CallOf<K extends Call["kind"]> = Extract<Call, { kind: K }>;

/** The model with the calls it asked for, as a screen keeps them. */
class Screen {
  private now = SCRIPT.now;
  private at: Moment;
  private readonly model: RunWindow;
  private readonly keeps = new Map<string, string>();
  private chat: SideChat = named(SCRIPT.chats, "empty");
  /** Reads wait for a step. */
  private holds = false;
  private waiting: Call[] = [];
  /** The methods of the reads sent while they wait, not yet taken by a step. */
  private reads: string[] = [];
  /** Not yet taken by a `*_sent` step, oldest first. */
  private readonly sent: Call[] = [];
  /** The same calls without an answer, oldest first. */
  private unanswered: Call[] = [];
  private waitsForTheChat = false;
  private readonly opened: string[] = [];
  private startKey: string | null = null;
  private focus: Focus | null = null;
  private opens: Opens | null = null;

  constructor({ at, role = "approver" }: ScriptCase) {
    this.at = momentCalled(at);
    this.model = new RunWindow(this.at.run.id, role, "window");
  }

  private act(action: Action) {
    this.react(this.model.act(action, this.now));
  }

  private react(reaction: Reaction) {
    this.focus = reaction.focus ?? this.focus;
    this.opens = reaction.open ?? this.opens;
    for (const call of reaction.send) {
      const method = readMethod(call);
      if (method && this.holds) {
        this.reads.push(method);
        this.waiting.push(call);
      } else if (method) {
        this.answer(call);
      } else if (call.kind === "mark_opened") {
        this.opened.push(call.params.place);
      } else if (call.kind === "read_chat") {
        expect(call.params.after).toBe(this.chat.mark);
        this.waitsForTheChat = true;
      } else {
        this.sent.push(call);
        this.unanswered.push(call);
      }
    }
    // A screen drops its connection as soon as the pane waits for nothing.
    if (!this.model.sideChatIsOpen) this.waitsForTheChat = false;
  }

  /** Answers a read from the moment the run is at. */
  private answer(read: Call) {
    const { model, now, at } = this;
    switch (read.kind) {
      case "read_run":
        return this.react(model.runRead(structuredClone(at.run), now));
      case "read_thread":
        return this.react(model.threadRead(structuredClone(at.thread)));
      case "read_decision":
        return this.react(this.decision(read.ticket, read.params));
      case "read_voice": {
        const { before, session_id } = read.params;
        const page = named(SCRIPT.voices, before ?? this.keeps.get(session_id) ?? "nothing");
        return this.react(model.voiceRead(read.params, page, now));
      }
      case "read_chat":
        return this.react(model.chatRead(structuredClone(this.chat)));
      case "read_models":
        return this.react(model.modelsRead(read.refresh, structuredClone(at.models)));
      case "read_providers":
        return this.react(model.providersRead([]));
      default:
        throw new Error(`${read.kind} is no read`);
    }
  }

  private decision(ticket: Ticket, asked: DecisionGetParams): Reaction {
    const view = this.at.decisions.find(({ id }) => id === asked.decision_id);
    return view
      ? this.model.decisionRead(ticket, structuredClone(view), this.now)
      : this.model.decisionUnread(ticket, refusal("not_found", "It is closed."));
  }

  take(step: Step) {
    switch (step.step) {
      case "open":
      case "leave":
      case "drop_quote":
      case "confirm":
      case "back":
      case "read_again":
        return this.act({ kind: step.step });
      case "go_to":
        return this.act({ kind: "go_to", decision: step.decision });
      case "write_to": {
        const to = this.writing().recipients.find(({ label }) => label === step.to);
        return this.act({ kind: "write_to", to: found(to, step.to).to });
      }
      case "write":
        this.writing();
        return this.act({ kind: "write", text: step.text });
      case "quote":
        return this.act({ kind: "quote", place: quoted(step) });
      case "quote_offers":
        expect(quoteWords(this.writing(), step)).toBe(step.says);
        return;
      case "keep_note":
        expect(this.writing().keepsNote).toBe(true);
        return this.act({ kind: "keep_note" });
      case "open_note": {
        const { part, passage } = this.note(step.place);
        return this.act({ kind: "open_note", part, passage });
      }
      case "remove_note": {
        const { part, passage, removable } = this.note(step.place);
        expect(removable).toBe(true);
        return this.act({ kind: "remove_note", part, passage });
      }
      case "answer_question": {
        const { decision, question, answer = null } = step;
        const rows = this.model.questions(decision)?.rows ?? [];
        expect(rows.map(({ id }) => id)).toContain(question);
        return this.act({ kind: "answer_question", decision, question, answer });
      }
      case "set_amount":
        return this.act({ kind: "set_amount", amount: step.amount });
      case "press": {
        const pressed = this.writing().buttons.find(({ label }) => label === step.button);
        return this.act({ kind: "press", press: found(pressed, step.button).press });
      }
      case "pick": {
        const picked = this.model.menu().find(({ label }) => label === step.item);
        return this.act({ kind: "pick", item: found(picked, step.item).does });
      }
      case "open_models":
        expect(this.writing().buttons.some(({ model }) => model !== null)).toBe(true);
        return this.act({ kind: "model", act: { kind: "open" } });
      case "pick_model": {
        const sections = this.model.models(this.now)?.sections ?? [];
        const section = sections.find(({ name }) => name === step.provider);
        const rows = shownRows(found(section, step.provider));
        const row = rows.find(({ label }) => label === step.model);
        const { picks } = found(row, step.model);
        return this.act({
          kind: "model",
          act: { kind: "step", step: { kind: "pick", picks } },
        });
      }
      case "close_models":
        return this.act({ kind: "model", act: { kind: "close" } });
      case "resume_from_checkpoint":
        expect(this.model.header(this.now)?.offersCheckpoint).toBe(true);
        return this.act({ kind: "resume_from_checkpoint" });
      case "set_limit":
        return this.act({ kind: "set_limit", cap: step.cap, node: step.node ?? null });
      case "accept":
        return this.act({ kind: "accept", on: step.on });
      case "send_again":
        return this.act({
          kind: "send_again",
          ticket: this.message(step.text, ({ sendsAgain }) => sendsAgain),
        });
      case "take_back":
        return this.act({ kind: "take_back", ticket: this.message(step.text, () => true) });
      case "open_place":
        return this.act({ kind: "opened", part: step.part });
      case "open_row":
        return this.act({ kind: "listen_to", session: step.session });
      case "close_row":
        return this.act({ kind: "stop_listening", session: step.session });
      case "read_further_back":
        expect(this.model.goesFurtherBack(step.session)).toBe(true);
        return this.act({ kind: "read_further_back", session: step.session });
      case "open_chat":
        return this.act({ kind: "chat", act: { kind: "open" } });
      case "close_chat":
        return this.act({ kind: "chat", act: { kind: "close" } });
      case "write_in_chat":
        return this.act({ kind: "chat", act: { kind: "write", text: step.text } });
      case "ask_about":
        return this.act({ kind: "chat", act: { kind: "about", place: quoted(step) } });
      case "ask":
        return this.act({ kind: "chat", act: { kind: "ask" } });
      case "suggest":
        expect(this.model.chatBox().suggestions).toContain(step.question);
        return this.act({ kind: "chat", act: { kind: "suggest", question: step.question } });
      case "stop_chat":
        this.exchange(({ stops }) => stops);
        return this.act({ kind: "chat", act: { kind: "stop" } });
      case "ask_again": {
        const id = this.exchange((it) => it.asksAgain && it.question === step.question);
        return this.act({ kind: "chat", act: { kind: "ask_again", id } });
      }
      case "use_draft": {
        const id = this.exchange((it) => it.draft !== null && it.question === step.question);
        return this.act({ kind: "chat", act: { kind: "use_draft", id } });
      }
      case "wait": {
        const until = this.now + step.ms;
        while (this.now < until) {
          this.now = Math.min(this.now + TICK_MS, until);
          this.react(this.model.tick(this.now));
        }
        return;
      }
      default:
        return this.daemon(step);
    }
  }

  /** What the daemon answers or says by itself. */
  private daemon(step: Step) {
    const { model } = this;
    switch (step.step) {
      case "run_moves":
        this.at = momentCalled(step.to);
        return this.react(model.runRead(structuredClone(this.at.run), this.now));
      case "late_answer": {
        const late = momentCalled(step.of);
        this.react(model.runRead(late.run, this.now));
        return this.react(model.threadRead(late.thread));
      }
      case "hold_reads":
        this.holds = true;
        return;
      case "answer_reads":
        for (const read of this.takeWaiting()) this.answer(read);
        return;
      case "fail_reads":
        for (const read of this.takeWaiting()) {
          this.react(this.failed(read, refusal("unavailable", step.fix)));
        }
        return;
      case "link": {
        const { state, reason = "" } = step;
        if (state !== "online") {
          // Whatever was on its way has no answer.
          this.unanswered = [];
          this.waiting = [];
          this.waitsForTheChat = false;
        }
        return this.react(
          model.linked(state === "maintenance" ? { kind: state, reason } : { kind: state }),
        );
      }
      case "words_would_go": {
        const { ticket, params } = this.next("read_decision");
        const view = readWithWords(this.at, params.decision_id, step);
        return this.react(model.decisionRead(ticket, view, this.now));
      }
      case "accept_message":
        return this.react(model.messageAccepted(this.next("steer").ticket));
      case "note_kept": {
        const { ticket } = this.next("keep_note");
        return this.react(model.noteKept(ticket, named(SCRIPT.decisions, step.decision)));
      }
      case "refuse": {
        const error = refusal(step.code, step.fix);
        const call = this.nextWhere(({ kind }) => kind !== "ask" && kind !== "stop_chat");
        switch (call.kind) {
          case "steer":
            return this.react(model.messageRefused(call.ticket, error));
          case "keep_note":
            return this.react(model.noteRefused(call.ticket, error));
          case "read_decision":
            return this.react(model.decisionUnread(call.ticket, error));
          default:
            return this.react(model.refused(error));
        }
      }
      case "answered": {
        this.next("resolve");
        this.at = momentCalled(step.to);
        const run = structuredClone(this.at.run);
        const { granted, picked } = step;
        const result = { run, rebound: [], ...(granted && { granted }), ...(picked && { picked }) };
        return this.react(model.answered(result, this.now));
      }
      case "acted": {
        const acts = ["stop", "close", "resume", "sync"];
        const call = this.nextWhere(({ kind }) => acts.includes(kind));
        this.at = momentCalled(step.to);
        const run = structuredClone(this.at.run);
        return this.react(
          call.kind === "sync" ? model.runRead(run, this.now) : model.runActed(run, this.now),
        );
      }
      case "granted": {
        this.next("grant");
        this.at = momentCalled(step.to);
        const run = structuredClone(this.at.run);
        return this.react(model.granted({ run, granted: step.granted }, this.now));
      }
      case "interrupted":
        this.next("interrupt");
        return this.react(model.interrupted());
      case "deleted":
        this.next("delete");
        return this.react(model.deleted());
      case "started":
        this.next("start");
        return this.react(model.started(step.run));
      case "keeps":
        this.keeps.set(step.session, step.voice);
        return;
      case "hears":
        for (const frame of step.frames) {
          this.react(model.heard(structuredClone(frame), this.now));
        }
        return;
      case "lags":
        return this.react(model.lagged());
      case "chat_is": {
        this.chat = named(SCRIPT.chats, step.chat);
        this.waitsForTheChat = false;
        const asked = this.unanswered.some(({ kind }) => kind === "ask");
        this.unanswered = this.unanswered.filter(
          ({ kind }) => kind !== "ask" && kind !== "stop_chat",
        );
        const chat = structuredClone(this.chat);
        return this.react(asked ? model.questionTaken(chat) : model.chatRead(chat));
      }
      case "chat_refuses":
        this.next("ask");
        return this.react(model.questionRefused(refusal(step.code, step.fix)));
      default:
        return this.observe(step);
    }
  }

  private failed(read: Call, error: ProtocolError): Reaction {
    switch (read.kind) {
      case "read_run":
        return this.model.runUnread(error);
      case "read_thread":
        return this.model.threadUnread(error);
      case "read_decision":
        return this.model.decisionUnread(read.ticket, error);
      case "read_voice":
        return this.model.voiceUnread(read.params, error);
      case "read_chat":
        return this.model.chatUnread(error);
      case "read_models":
        return this.model.modelsUnread(read.refresh);
      // What stops a provider stays unknown, and nothing waits for it.
      case "read_providers":
        return { send: [], focus: null, toTheEnd: false, open: null };
      default:
        throw new Error(`${read.kind} is no read`);
    }
  }

  private observe(step: Step) {
    switch (step.step) {
      case "reads_sent":
        expect(this.reads.splice(0).sort()).toEqual([...step.methods].sort());
        return;
      case "words_read": {
        const { params } = this.taken("read_decision");
        expect(params.text).toBe(step.text);
        expect(params.notes ?? []).toEqual(step.notes ?? []);
        return;
      }
      case "message_sent": {
        const { params } = this.taken("steer");
        expect([params.session_id, params.message]).toEqual([step.session, step.text]);
        return;
      }
      case "note_sent": {
        const { part, passage, text } = this.taken("keep_note").params;
        expect({ part, passage, text }).toEqual({
          part: step.part,
          passage: step.passage,
          text: step.text,
        });
        return;
      }
      case "answer_sent": {
        const { params } = this.taken("resolve");
        const { step: _, ...answer } = step;
        expect({
          decision: params.decision_id,
          option: params.option,
          text: params.text,
          notes: params.notes ?? [],
          answers: params.answers ?? {},
          model: params.model,
          revision: params.expected_revision,
        }).toEqual({ text: undefined, notes: [], answers: {}, model: undefined, ...answer });
        expect(params).toMatchObject({
          return_after_commit: true,
          supports_criterion_scopes: true,
        });
        return;
      }
      case "interrupt_sent": {
        const { params } = this.taken("interrupt");
        expect([params.session_id, params.message]).toEqual([step.session, step.text ?? undefined]);
        return;
      }
      case "act_sent": {
        const call = this.sent.shift();
        const { method, model, force = false } = step;
        expect({
          method: `run.${call?.kind}`,
          model: call?.kind === "resume" ? call.params.model : undefined,
          force: call?.kind === "delete" && call.params.force === true,
        }).toEqual({ method, model, force });
        if (call?.kind === "resume") expect(call.params.return_after_commit).toBe(true);
        return;
      }
      case "grant_sent": {
        const { cap, amount, node } = this.taken("grant").params;
        expect({ cap, amount, node }).toEqual({
          cap: step.cap,
          amount: step.amount,
          node: step.node ?? undefined,
        });
        return;
      }
      case "start_sent": {
        const { params } = this.taken("start");
        const { id, workflow, project } = this.at.run;
        expect(params).toMatchObject({
          follows: id,
          return_after_commit: true,
          request: step.request,
          workflow,
          project,
        });
        expect(params.idempotency_key).toBeTruthy();
        expect(params.idempotency_key === this.startKey).toBe(step.again ?? false);
        this.startKey = params.idempotency_key ?? null;
        return;
      }
      case "question_sent": {
        const { question, about } = this.taken("ask").params;
        expect([question, about?.label]).toEqual([step.question, step.about]);
        return;
      }
      case "stop_chat_sent":
        this.taken("stop_chat");
        return;
      case "nothing_sent":
        return this.nothingSent();
      case "chat_waits":
        expect(this.waitsForTheChat).toBe(step.waits);
        return;
      case "marked_opened":
        expect([...this.opened].sort()).toEqual([...step.places].sort());
        return;
      case "focus_on":
        expect(this.focus).toBe(step.at);
        return;
      case "screen_opens":
        expect(shownOpens(this.opens)).toEqual(step.opens);
        this.opens = null;
        return;
      default:
        return this.shows(step);
    }
  }

  private shows(step: Step) {
    const { model } = this;
    switch (step.step) {
      case "header_shows": {
        const seen = model.header(this.now);
        return states(step, {
          title: seen?.title,
          standing: seen?.standing,
          calm: seen?.calm,
          menu: seen?.menu.map(({ label }) => label),
          lines: texts(seen?.lines ?? []),
        });
      }
      case "box_shows":
        return states(withDefaults(step), shownBox(this.writing()));
      case "models_open":
        expect(model.models(this.now) !== null).toBe(step.open);
        return;
      case "no_box": {
        const box = model.writingBox(this.now);
        expect(["reading", "read_only"]).toContain(box.kind);
        expect(box.kind === "read_only" ? box.says : "").toBe(step.words);
        return;
      }
      case "confirmation_shows":
        return states(step, shownConfirmation(this.confirmation()));
      case "waiting_shows":
        expect(model.waiting().map(({ question }) => question)).toEqual(step.questions);
        return;
      case "questions_show": {
        const card = model.questions(step.decision);
        expect(card?.answered).toBe(step.answered);
        const rows = card?.rows.map(({ text, answer, says }) => ({ text, answer, says }));
        expect(rows).toEqual(step.rows);
        return;
      }
      case "outgoing_shows":
        expect(
          model.outgoing().map(({ text, says, sendsAgain }) => ({
            text,
            says,
            sends_again: sendsAgain,
          })),
        ).toEqual(step.messages.map((message) => ({ sends_again: false, ...message })));
        return;
      case "thread_starts_at":
        expect(model.startsAt() ?? "").toBe(step.entry);
        return;
      case "entry_says": {
        const entry = model.thread?.entries.find(({ id }) => id === step.entry);
        expect(entryLines(found(entry, step.entry).body)).toEqual(step.lines);
        return;
      }
      case "session_says":
        expect(model.said(step.session).map(shownSaid)).toEqual(step.said);
        expect(model.goesFurtherBack(step.session)).toBe(step.further_back ?? false);
        return;
      case "live_line_says":
        expect(model.liveLine(step.session, this.now)).toEqual({
          does: step.does,
          beat: step.beat,
        });
        return;
      case "chat_shows":
        expect(model.sideChat().map(shownChatRow)).toEqual(
          step.rows.map((row) => (row.kind === "moment" ? row : { answer: "", ...row })),
        );
        return;
      case "chat_box_shows": {
        const seen = model.chatBox();
        return states(step, { ...seen, about: seen.about ?? "", off: seen.off ?? "" });
      }
      default:
        throw new Error(`the driver does not run ${step.step}`);
    }
  }

  private writing(): Writing {
    const box = this.model.writingBox(this.now);
    if (box.kind !== "writing") throw new Error(`the model has ${JSON.stringify(box)}`);
    return box;
  }

  private confirmation(): Confirmation {
    const box = this.model.writingBox(this.now);
    if (box.kind !== "confirming") throw new Error(`the model has ${JSON.stringify(box)}`);
    return box;
  }

  private note(place: string) {
    return found(
      this.writing().notes.find((note) => note.place === place),
      place,
    );
  }

  private message(text: string, offers: (message: OutgoingMessage) => boolean): Ticket {
    const shown = this.model.outgoing().filter(offers);
    return found(
      shown.find((message) => message.text === text),
      text,
    ).ticket;
  }

  private exchange(is: (exchange: ExchangeView) => boolean): number {
    const rows = this.model.sideChat();
    const exchange = rows.find((row) => row.kind === "exchange" && is(row));
    const id = exchange?.kind === "exchange" ? exchange.id : null;
    if (id === null) throw new Error(`the side chat has ${JSON.stringify(rows)}`);
    return id;
  }

  /** Takes the oldest request without an answer that `is` one. */
  private nextWhere(is: (call: Call) => boolean): Call {
    const at = this.unanswered.findIndex(is);
    const [call] = at < 0 ? [] : this.unanswered.splice(at, 1);
    if (!call) throw new Error("no request waits for it");
    return call;
  }

  private next<K extends Call["kind"]>(kind: K): CallOf<K> {
    return this.nextWhere((call) => call.kind === kind) as CallOf<K>;
  }

  /** The oldest request no step took. */
  private taken<K extends Call["kind"]>(kind: K): CallOf<K> {
    const call = this.sent.shift();
    expect(call?.kind).toBe(kind);
    return call as CallOf<K>;
  }

  private takeWaiting(): Call[] {
    return this.waiting.splice(0);
  }

  nothingSent() {
    expect(this.sent).toEqual([]);
  }
}

/** Every field a step states. One it leaves out may read anything. */
function states(
  { step: _, ...stated }: { step: Step["step"] },
  seen: Readonly<Record<string, unknown>>,
) {
  expect(Object.keys(seen)).toEqual(expect.arrayContaining(Object.keys(stated)));
  const same = Object.keys(stated).map((name) => [name, seen[name]]);
  expect(Object.fromEntries(same)).toEqual(stated);
}

function found<T>(held: T | undefined, name: string): T {
  if (held === undefined) throw new Error(`the screen does not show \`${name}\``);
  return held;
}

/** The method of a call the driver answers by itself. */
function readMethod(call: Call): string | null {
  switch (call.kind) {
    case "read_run":
      return "run.get";
    case "read_thread":
      return "run.thread";
    case "read_voice":
      return "run.voice";
    case "read_decision":
      return call.params.text == null && !call.params.notes?.length ? "decision.get" : null;
    case "read_chat":
      return call.params.after == null ? "side_chat.get" : null;
    case "read_models":
      return "provider.models";
    case "read_providers":
      return "provider.status";
    default:
      return null;
  }
}

function refusal(code: ErrorCode, fix: string): ProtocolError {
  return { code, fix };
}

/** What a row says of the facts its entry carries, one line for each. */
function entryLines(entry: ThreadEntryBody): string[] {
  switch (entry.kind) {
    case "request":
      return entry.follows ? [...followsSay(entry.follows)] : [];
    case "plan":
      return [planSays(entry.standing, entry.round)];
    case "changes":
      return [changesSay(entry.files)];
    case "checks":
      return [
        checksSay(entry.label, entry.state, entry.passed),
        ...entry.failures.map((it) => `${it.name} ${failureSays(it, entry.attempt)}`),
      ];
    case "message":
      return [messageSays(entry.to, entry.interrupts)];
    case "decision": {
      const says = decisionSays(entry.state);
      return says === null ? [] : [says];
    }
    case "outcome":
      return outcomeRows(entry).map(([name, value]) => `${name} ${value}`);
    default:
      return [];
  }
}

function quoted({ part, passage, document, removed, words }: ScriptPlace): Quoted {
  return {
    part,
    passage: passage ?? null,
    document: document ?? null,
    removed: removed ?? false,
    words,
  };
}

function texts(lines: readonly TonedLine[]): string[] {
  return lines.map(({ text }) => text);
}

function shownOpens(opens: Opens | null): ShownOpens | null {
  if (!opens) return null;
  switch (opens.kind) {
    case "run":
      return { run: opens.run };
    case "new_run":
      return { new_run: opens.request };
    default:
      return opens.kind;
  }
}

/** What a button and a note say when a step leaves it out. */
const BUTTON = { to: null, main: false, recommended: false, off: null, model: null };
const NOTE = { says: "", removable: true };

function withDefaults(step: StepOf<"box_shows">) {
  const { buttons, notes } = step;
  return {
    ...step,
    ...(buttons ? { buttons: buttons.map((button) => ({ ...BUTTON, ...button })) } : {}),
    ...(notes ? { notes: notes.map((note) => ({ ...NOTE, ...note })) } : {}),
  };
}

function shownBox(seen: Writing): Record<keyof ShownBox, unknown> {
  const buttons = seen.buttons.map(({ press: _, model, ...button }) => ({
    ...button,
    model: model?.label ?? null,
  }));
  const notes = seen.notes.map(({ place, words, says, removable }) => ({
    place,
    words,
    says,
    removable,
  }));
  return {
    to: seen.recipients.find(({ chosen }) => chosen)?.label ?? "",
    asks: seen.asks,
    recipients: seen.shownRecipients.map(({ label }) => label),
    done: texts(seen.done),
    heading: seen.heading ?? "",
    details: texts(seen.details),
    unchecked_inputs: seen.uncheckedInputs,
    which: seen.which?.words ?? "",
    amount: seen.amount?.text ?? "",
    notes,
    quote: seen.quote ?? "",
    text: seen.text,
    placeholder: seen.placeholder,
    note: seen.note ?? "",
    buttons,
    why_off: seen.whyOff,
    off: seen.off?.text ?? "",
  };
}

function shownConfirmation(seen: Confirmation): Record<keyof ShownConfirmation, unknown> {
  const { limit, acknowledge } = seen;
  return {
    title: seen.title,
    lines: texts(seen.lines),
    unchecked_inputs: seen.uncheckedInputs,
    answers: texts(seen.answers),
    notes: seen.notes.map(({ place, words, goes, warning }) => ({
      place,
      words,
      goes: goes.text,
      ...(warning === null ? {} : { warning }),
    })),
    unopened: acknowledge?.places.map(({ label }) => label) ?? [],
    accepted: acknowledge?.accepted ?? false,
    limit: limit && {
      cap: limit.cap,
      amount: limit.amount,
      placeholder: limit.placeholder,
      nodes: limit.nodes,
    },
    signs: seen.signs,
    confirm: seen.confirm,
    blocked: seen.blocked ?? "",
    reads_again: seen.readsAgain,
    refused: seen.refused ?? "",
  };
}

function shownSaid(said: Said): ShownSaid {
  if (said.kind !== "tools") return { kind: said.kind, text: said.text };
  return {
    kind: "tools",
    summary: toolsSummary(said.calls) ?? "",
    folded: restsFolded(said.calls),
    calls: said.calls.map(({ about, status, took }) => ({
      about,
      status,
      ...(took === null ? {} : { took }),
    })),
  };
}

function shownChatRow(row: ChatRow): ShownChatRow {
  if (row.kind === "moment") return row;
  const { question, answer, about, reading, draft, used, problem } = row;
  const said = Object.entries({ about, reading, draft, used, problem }).filter(
    ([, words]) => words !== null,
  );
  const offers = [
    ...(row.stops ? ["Stop"] : []),
    ...(row.asksAgain ? ["Ask again"] : []),
    ...(row.copies ? ["Copy"] : []),
  ];
  return { kind: "exchange", question, answer, ...Object.fromEntries(said), offers };
}

describe("the window of a run, by its script", () => {
  it.each(SCRIPT.cases)("$name", (scriptCase) => {
    const screen = new Screen(scriptCase);
    for (const [at, step] of scriptCase.steps.entries()) {
      try {
        screen.take(step);
      } catch (error) {
        if (error instanceof Error) {
          error.message = `step ${at + 1}, ${JSON.stringify(step)}: ${error.message}`;
        }
        throw error;
      }
    }
    screen.nothingSent();
  });
});

describe("what a page keeps of the window over a reload", () => {
  const openedAt = (moment: string, written: Written | null = null) => {
    const at = momentCalled(moment);
    const model = new RunWindow(at.run.id, "approver", "window");
    if (written) model.restore(written);
    model.act({ kind: "open" }, SCRIPT.now);
    const asked = [model.runRead(at.run, SCRIPT.now), model.threadRead(at.thread)];
    for (const call of asked.flatMap(({ send }) => send)) {
      if (call.kind !== "read_decision") continue;
      const view = at.decisions.find(({ id }) => id === call.params.decision_id);
      if (view) model.decisionRead(call.ticket, view, SCRIPT.now);
    }
    return model;
  };
  const boxOf = (model: RunWindow) => {
    const box = model.writingBox(SCRIPT.now);
    if (box.kind !== "writing") throw new Error(`the model has ${JSON.stringify(box)}`);
    return box;
  };
  const kept = (model: RunWindow): Written => JSON.parse(JSON.stringify(model.written()));

  it("is the words nobody sent, back in the box they were written in", () => {
    const before = openedAt("plan_gate");
    before.act({ kind: "write", text: "Name the constant." }, SCRIPT.now);
    const after = openedAt("plan_gate");
    after.restore(kept(before));
    expect(boxOf(after).text).toBe("Name the constant.");
  });

  it("does not take the place of what is written since", () => {
    const before = openedAt("plan_gate");
    before.act({ kind: "write", text: "Name the constant." }, SCRIPT.now);
    const after = openedAt("plan_gate");
    after.act({ kind: "write", text: "Keep the jitter." }, SCRIPT.now);
    after.restore(kept(before));
    expect(boxOf(after).text).toBe("Keep the jitter.");
  });

  it("is the answers to the questions of a decision nobody signed", () => {
    const [decision] = momentCalled("questions").decisions;
    const [question] = decision?.questions?.questions ?? [];
    if (!decision || !question) throw new Error("the script asks nothing");
    const said = (model: RunWindow) =>
      model.questions(decision.id)?.rows.find(({ id }) => id === question.id)?.answer;
    const before = openedAt("questions");
    before.act(
      { kind: "answer_question", decision: decision.id, question: question.id, answer: "true" },
      SCRIPT.now,
    );
    const after = openedAt("questions");
    expect(said(after)).not.toBe("true");
    after.restore(kept(before));
    expect(said(after)).toBe("true");
  });

  const notSent = (model: RunWindow) =>
    model.outgoing().map(({ text, says, sendsAgain }) => ({ text, says, sendsAgain }));

  it("is a message that did not arrive, until the person takes it back", () => {
    const before = openedAt("planning");
    const [steer] = [
      { kind: "write", text: "Name the constant." } as const,
      { kind: "press", press: { kind: "send" } } as const,
    ].flatMap((action) => before.act(action, SCRIPT.now).send);
    if (steer?.kind !== "steer") throw new Error("the message was not sent");
    before.messageRefused(steer.ticket, refusal("invalid", "Try again."));
    const after = openedAt("planning", kept(before));
    expect(notSent(after)).toEqual([
      { text: "Name the constant.", says: "To builder · Not sent. Try again.", sendsAgain: true },
    ]);
    const [message] = after.outgoing();
    after.act({ kind: "take_back", ticket: message?.ticket ?? -1 }, SCRIPT.now);
    expect(boxOf(after).text).toBe("Name the constant.");
    expect(kept(after).notSent).toEqual([]);
  });

  it("is the answers to a decision somebody else answered while the page was gone", () => {
    const [decision] = momentCalled("questions").decisions;
    const question = decision?.questions?.questions.find(({ id }) => id === "log");
    if (!decision || !question) throw new Error("the script asks nothing");
    const before = openedAt("questions");
    before.act(
      { kind: "answer_question", decision: decision.id, question: question.id, answer: "info" },
      SCRIPT.now,
    );
    const after = openedAt("planning", kept(before));
    expect(notSent(after)).toEqual([
      {
        text: `> ${question.text}\ninfo`,
        says: "Answer plan · Not sent. It was answered before you sent this.",
        sendsAgain: false,
      },
    ]);
  });

  it("is the amount typed for a limit", () => {
    const before = openedAt("capped");
    before.act({ kind: "set_amount", amount: "45m" }, SCRIPT.now);
    const after = openedAt("capped");
    after.restore(kept(before));
    expect(boxOf(after).amount?.text).toBe("45m");
  });

  it("is nothing while nobody wrote anything", () => {
    expect(openedAt("plan_gate").written()).toBeNull();
  });
});
