// Runs every case of the shared script on the bare `RunWindow`, through what a screen reads and calls
// and nothing else, so a rule that fails here is the model's and not a screen's.
// `crates/render/tests/run_window_script.rs` is the same driver for the Rust twin.
//
// Reached by: `crates/testkit/data/run_window_script.json`, `crates/protocol/src/thread.rs`, `crates/protocol/src/side_chat.rs`.

import { describe, expect, it } from "vitest";
import { doneOf, totalOf, totalSays } from "../../lib/breakdown";
import { wordOf } from "../../lib/marks";
import type {
  DecisionGetParams,
  ErrorCode,
  Meter,
  ProtocolError,
  SideChat,
  ThreadEntryBody,
} from "../../protocol/generated";
import { shownRows } from "../models/modelPicker";
import { figureNames } from "../models/relay";
import {
  type Action,
  type AmountField,
  type Call,
  type ChatCost,
  type ChatRow,
  type Confirmation,
  callsOf,
  changesSay,
  checksSay,
  decisionSays,
  type ExchangeView,
  type Focus,
  failureSays,
  followsSay,
  type Granted,
  howFarSays,
  messageSays,
  type Opens,
  type OutgoingMessage,
  outcomeRows,
  type PlanFit,
  type Quoted,
  type Reaction,
  RunWindow,
  restsFolded,
  type TalkLine,
  type Ticket,
  TOOLS,
  type TonedLine,
  type UsageCard,
  type Writing,
  type Written,
} from "./runWindow";
import {
  decisionAt,
  type Moment,
  momentCalled,
  named,
  readWithWords,
  SCRIPT,
  type ScriptCase,
  type ScriptPlace,
  SentWords,
  type ShownBox,
  type ShownChatCost,
  type ShownChatRow,
  type ShownConfirmation,
  type ShownMeter,
  type ShownOpens,
  type ShownPlanFit,
  type ShownSaid,
  type ShownUsageCard,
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
  private model: RunWindow;
  private readonly keeps = new Map<string, string>();
  private readonly words = new SentWords();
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

  constructor({ at, role = "approver" }: Pick<ScriptCase, "at" | "role">) {
    this.at = momentCalled(at);
    this.model = new RunWindow(this.at.run.id, role, "window");
  }

  runs(steps: readonly Step[]) {
    for (const [at, step] of steps.entries()) {
      try {
        this.take(step);
      } catch (error) {
        if (error instanceof Error) {
          error.message = `step ${at + 1}, ${JSON.stringify(step)}: ${error.message}`;
        }
        throw error;
      }
    }
  }

  daemonRefuse(error: ProtocolError) {
    const call = this.nextWhere(({ kind }) => kind !== "ask" && kind !== "stop_chat");
    const { model } = this;
    switch (call.kind) {
      case "steer":
        return this.react(model.messageRefused(call.ticket, error));
      case "keep_note":
        return this.react(model.noteRefused(call.ticket, error));
      case "read_decision":
        return this.react(model.decisionUnread(call.ticket, error));
      case "resolve":
        return this.react(model.answerRefused(call.ticket, error));
      case "preview_grant":
        return this.react(model.grantUnpreviewed(call.ticket, error));
      default:
        return this.react(model.refused(error));
    }
  }

  /** What the page keeps, as the browser's storage gives it back. */
  get written(): Written | null {
    return JSON.parse(JSON.stringify(this.model.written()));
  }

  /** The page goes with every connection it had, and is back once the run is at `to`. */
  reloads(to: string) {
    const { written } = this;
    this.at = momentCalled(to);
    this.model = new RunWindow(this.at.run.id, "approver", "reloaded");
    if (written) this.model.restore(written);
    this.unanswered = [];
    this.waiting = [];
    this.waitsForTheChat = false;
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
        return this.react(model.threadRead(this.words.thread(at)));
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
      case "read_quotas":
        expect(read.params.project).toBe(at.run.project);
        return this.react(model.quotasRead(read.refresh, structuredClone(SCRIPT.quotas)));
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

  private take(step: Step) {
    switch (step.step) {
      case "began_with":
        return this.model.beganWith(step.warnings);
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
        expect(this.model.quoteWords(quoted(step)) ?? "").toBe(step.says);
        return;
      case "keep_note":
        expect(this.writing().keepsNote).toBe(true);
        return this.act({ kind: "keep_note" });
      case "open_note":
        return this.act({ kind: "open_note", note: this.note(step) });
      case "remove_note": {
        const note = this.note(step);
        expect(note.editable).toBe(true);
        return this.act({ kind: "remove_note", note });
      }
      case "answer_question": {
        const { decision, question, answer = null } = step;
        const rows = this.model.questions(decision)?.rows ?? [];
        expect(rows.map(({ id }) => id)).toContain(question);
        return this.act({ kind: "answer_question", decision, question, answer });
      }
      case "set_amount":
        return this.act({ kind: "set_amount", amount: step.amount });
      case "show_leeway":
        expect(this.writing().leeway).not.toBeNull();
        return this.act({ kind: "leeway", act: { kind: "show", open: step.open } });
      case "pick_leeway": {
        const rows = this.writing().leeway?.options?.rows;
        const { choice } = found(
          rows?.find(({ name }) => name === step.option),
          step.option,
        );
        return this.act({ kind: "leeway", act: { kind: "pick", choice } });
      }
      case "tap_amount": {
        const { choices } = found(this.amountField(), "an amount");
        const tapped = choices.find(({ amount }) => amount === step.amount);
        return this.act({ kind: "set_amount", amount: found(tapped, step.amount).amount });
      }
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
      case "open_usage":
        expect(this.model.run?.usage.meter).toBeTruthy();
        return this.act({ kind: "usage", act: "open" });
      case "close_usage":
        return this.act({ kind: "usage", act: "close" });
      case "raise_the_limit":
        expect(this.usageCard().raisesTheLimit).toBe(true);
        return this.act({ kind: "usage", act: "raise_the_limit" });
      case "open_usage_in_the_record":
        this.usageCard();
        return this.act({ kind: "usage", act: "open_record" });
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
        return this.act({ kind: "opened", part: step.part, document: null });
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
      case "answer_reads": {
        const now = this.at;
        if (step.as_at) this.at = momentCalled(step.as_at);
        for (const read of this.takeWaiting()) this.answer(read);
        this.at = now;
        return;
      }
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
      case "grant_would_do": {
        const { ticket } = this.next("preview_grant");
        const preview = named(SCRIPT.previews, step.preview);
        return this.react(model.grantPreviewed(ticket, preview, this.now));
      }
      case "accept_message":
        return this.react(model.messageAccepted(this.next("steer").ticket));
      case "note_kept": {
        const { ticket, params } = this.next("keep_note");
        this.at = momentCalled(step.to);
        return this.react(model.noteKept(ticket, decisionAt(this.at, params.decision_id)));
      }
      case "refuse":
        return this.daemonRefuse(refusal(step.code, step.fix));
      case "answered": {
        const { ticket } = this.next("resolve");
        this.at = momentCalled(step.to);
        const run = structuredClone(this.at.run);
        const { granted, picked, warnings } = step;
        return this.react(model.answered(ticket, { run, granted, picked, warnings }, this.now));
      }
      case "acted": {
        const acts = ["stop", "close", "sync"];
        const call = this.nextWhere(({ kind }) => acts.includes(kind));
        this.at = momentCalled(step.to);
        const run = structuredClone(this.at.run);
        return this.react(
          call.kind === "sync" ? model.runRead(run, this.now) : model.runActed(run, this.now),
        );
      }
      case "resumed": {
        this.next("resume");
        this.at = momentCalled(step.to);
        const run = structuredClone(this.at.run);
        const { model: goesOnWith, warnings } = step;
        return this.react(model.resumed({ run, model: goesOnWith, warnings }, this.now));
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
        return this.react(model.started({ ...this.at.run, id: step.run, warnings: step.warnings }));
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
      case "read_quotas":
        return this.model.quotasUnread();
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
      case "grant_read": {
        const { cap, node, text } = this.taken("preview_grant").params;
        expect({ cap, node, text }).toEqual({ cap: step.cap, node: step.node, text: step.text });
        return;
      }
      case "message_sent": {
        const { params } = this.taken("steer");
        expect([params.session_id, params.message]).toEqual([step.session, step.text]);
        const key = found(params.idempotency_key, "a key");
        expect(this.words.went(step.text, key, this.at)).toBe(step.again ?? false);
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
          outside_plan: params.outside_plan,
          revision: params.expected_revision,
        }).toEqual({
          text: undefined,
          notes: [],
          answers: {},
          model: undefined,
          outside_plan: undefined,
          ...answer,
        });
        expect(params).toMatchObject({
          return_after_commit: true,
          supports_criterion_scopes: true,
        });
        return;
      }
      case "interrupt_sent": {
        const { params } = this.taken("interrupt");
        expect([params.session_id, params.message]).toEqual([step.session, step.text ?? undefined]);
        const { idempotency_key: key } = params;
        expect(typeof key).toBe(step.text ? "string" : "undefined");
        if (step.text && key) this.words.went(step.text, key, this.at);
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
        if (call?.kind === "resume" || call?.kind === "sync") {
          expect(call.params.return_after_commit).toBe(true);
        }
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
          standing: seen?.says,
          calm: seen?.calm,
          menu: seen?.menu.map(({ label }) => label),
          lines: texts(seen?.lines ?? []),
        });
      }
      case "meter_shows": {
        const { step: _, ...shown } = step;
        return meterShows(found(model.run?.usage.meter, "a meter"), shown);
      }
      case "no_meter":
        expect(found(model.run, "the run").usage.meter ?? null).toBeNull();
        return;
      case "usage_card_shows": {
        const { step: _, meter, ...shown } = step;
        const card = this.usageCard();
        if (meter) meterShows(card.meter, meter);
        const models = shown.models?.map((one) => ({ in_progress: "", ...one }));
        const plans = shown.plans?.map((one) => ({ resets_at: null, ...one }));
        return states(
          { step: step.step, ...shown, ...(models && { models }), ...(plans && { plans }) },
          shownUsageCard(card),
        );
      }
      case "no_usage_card":
        expect(model.usageCard(this.now)).toBeNull();
        return;
      case "step_amount": {
        const entry = model.thread?.entries.find(({ id }) => id === step.entry);
        const amount = model.stepAmount(found(entry, step.entry).body);
        const seen =
          amount?.kind === "of_its_limit"
            ? [amount.meter.amount, amount.meter.level]
            : [amount?.says ?? "", undefined];
        expect(seen).toEqual([step.says, step.level]);
        return;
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
      case "confirmation_shows": {
        const { new_limit, limit } = step;
        const stated = {
          ...step,
          ...(new_limit && { new_limit: { ...NEW_LIMIT, ...new_limit } }),
          ...(limit && {
            limit: {
              amounts: [],
              chosen: "",
              ...limit,
              new_limit: { ...NEW_LIMIT, ...limit.new_limit },
            },
          }),
        };
        return states(stated, shownConfirmation(this.confirmation(), limit?.caps !== undefined));
      }
      case "waiting_shows":
        expect(model.waiting().map(({ decision: _, ...row }) => row)).toEqual(
          step.decisions.map((row) => ({
            detail: "",
            caution: null,
            notInThePlan: null,
            answerable: true,
            ...row,
          })),
        );
        return;
      case "questions_show": {
        const card = model.questions(step.decision);
        const answered = card?.answered ?? [];
        expect(`${doneOf(answered)}/${totalOf(answered)}`).toBe(step.answered);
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
        expect(model.talk(this.rowOf(step.session), step.session).map(shownSaid)).toEqual(
          step.said,
        );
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
        const { about, off, canAsk, cost, ...seen } = model.chatBox();
        const stated = { ...step, ...(step.cost && { cost: { ...CHAT_COST, ...step.cost } }) };
        return states(stated, {
          ...seen,
          about: about ?? "",
          off: off ?? "",
          can_ask: canAsk,
          cost: shownChatCost(cost),
        });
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

  private usageCard(): UsageCard {
    return found(this.model.usageCard(this.now), "the card of what it used");
  }

  /** The field of the amount that raises a limit, wherever it stands. */
  private amountField(): AmountField | null {
    const box = this.model.writingBox(this.now);
    if (box.kind === "writing") return box.amount;
    return box.kind === "confirming" ? (box.limit?.amount ?? null) : null;
  }

  private note({ place, words }: { place: string; words: string }) {
    const { notes } = this.writing();
    return found(
      notes.find((note) => note.place === place && note.words === words),
      `${place}: ${words}`,
    );
  }

  private message(text: string, offers: (message: OutgoingMessage) => boolean): Ticket {
    const shown = this.model.outgoing().filter(offers);
    return found(
      shown.find((message) => message.text === text),
      text,
    ).ticket;
  }

  /** The sessions of the row that has `session`. */
  private rowOf(session: string): readonly string[] {
    const rows = (this.model.thread?.entries ?? []).flatMap(({ body }) =>
      body.kind === "step" ? [body.sessions] : [],
    );
    return found(
      rows.find((sessions) => sessions.includes(session)),
      session,
    );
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

function found<T>(held: T | null | undefined, name: string): T {
  if (held === undefined || held === null) throw new Error(`the screen does not show \`${name}\``);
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
    case "read_quotas":
      return "provider.quotas";
    default:
      return null;
  }
}

function refusal(code: ErrorCode, problem: string): ProtocolError {
  return { code, problem };
}

/** What a row says of the facts its entry carries, one line for each. */
function entryLines(entry: ThreadEntryBody): string[] {
  switch (entry.kind) {
    case "request":
      return entry.follows ? [...followsSay(entry.follows)] : [];
    case "changes":
      return [changesSay(entry.files)];
    case "checks":
      return [
        checksSay(entry.label, entry.state, entry.passed, entry.failed),
        ...entry.failures.map((it) => `${it.name} ${failureSays(it)}`),
      ];
    case "message":
      return [messageSays(entry.to, entry.interrupts)];
    case "plan": {
      const { title, says } = entry.card;
      return [says ? `${title} · ${says}` : title];
    }
    case "decision": {
      const says = decisionSays(entry.state);
      return says === null ? [] : [says];
    }
    case "outcome":
      return outcomeRows(entry).map(([name, value]) => `${name} ${value}`);
    case "step":
      return entry.why ? [entry.why] : [];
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
    case "run": {
      const { run: id, warnings } = opens;
      return { run: { id, ...(warnings.length > 0 && { warnings: [...warnings] }) } };
    }
    case "new_run":
      return { new_run: opens.request };
    default:
      return opens.kind;
  }
}

/** What a button and a note say when a step leaves it out. */
const BUTTON = { to: null, main: false, recommended: false, off: null, model: null };
const NOTE = { says: "", editable: true };
const LEEWAY = { picked: false, blocked: null };

/** What there is of each when a step leaves it out, and when the screen has none of it. */
const NEW_LIMIT = { line: "", amount: "", was: null };
const PLAN_FIT: Required<ShownPlanFit> = { title: "", line: "", amount: "", expected: 0 };
const CHAT_COST: Required<ShownChatCost> = { answered_by: "", amount: "", level: "clear" };

function withDefaults(step: StepOf<"box_shows">) {
  const { buttons: actions, notes, leeway_options: ways, new_limit, may_not_fit } = step;
  const question = actions?.find(({ label, main }) => main && label === "Ask in side chat");
  const buttons = question && actions?.some(({ label }) => label === "Send") ? [question] : actions;
  return {
    ...step,
    ...(buttons ? { buttons: buttons.map((button) => ({ ...BUTTON, ...button })) } : {}),
    ...(notes ? { notes: notes.map((note) => ({ ...NOTE, ...note })) } : {}),
    ...(ways ? { leeway_options: ways.map((way) => ({ ...LEEWAY, ...way })) } : {}),
    ...(new_limit ? { new_limit: { ...NEW_LIMIT, ...new_limit } } : {}),
    ...(may_not_fit ? { may_not_fit: { ...PLAN_FIT, ...may_not_fit } } : {}),
  };
}

/** Of a meter, a step states the amount and the level, and the rest when it says so. */
function meterShows(seen: Meter, shown: ShownMeter) {
  const { amount, level, aside, left, reader } = seen;
  const all = { amount, level, aside: aside ?? "", left: left ?? "", reader };
  const stated = Object.keys(shown) as (keyof ShownMeter)[];
  expect(Object.fromEntries(stated.map((name) => [name, all[name]]))).toEqual(shown);
}

function shownUsageCard(seen: UsageCard): Record<keyof Omit<ShownUsageCard, "meter">, unknown> {
  return {
    parts: seen.parts.map(({ name, says }) => `${name} ${says}`),
    models: seen.models.map(({ provider_name, model_name, used, in_progress }) => ({
      provider: provider_name,
      model: model_name,
      used,
      in_progress: in_progress?.says ?? "",
    })),
    plans: seen.plans.map(({ provider_name, window, used, level }) => ({
      provider: provider_name,
      name: window.name,
      used,
      level,
      resets_at: window.resets_at ?? null,
    })),
    who_pays: seen.whoPays ?? "",
    raises_the_limit: seen.raisesTheLimit,
  };
}

/** The amounts to tap, and the one the field holds. */
function shownAmounts(field: AmountField | null) {
  const choices = field?.choices ?? [];
  return {
    amounts: choices.map(({ amount }) => amount),
    chosen: choices.find(({ chosen }) => chosen)?.amount ?? "",
  };
}

function shownNewLimit(granted: Granted | null) {
  if (!granted) return NEW_LIMIT;
  const { line, meter, was } = granted;
  return { line, amount: meter?.amount ?? "", was };
}

function shownPlanFit(fit: PlanFit | null): Required<ShownPlanFit> {
  if (!fit) return PLAN_FIT;
  const { title, line, meter, expected } = fit;
  return { title, line, amount: meter.amount, expected };
}

function shownChatCost(cost: ChatCost | null): Required<ShownChatCost> {
  if (!cost) return CHAT_COST;
  return { answered_by: cost.answeredBy, amount: cost.amount ?? "", level: cost.level };
}

function shownBox(seen: Writing): Record<keyof ShownBox, unknown> {
  const buttons = seen.buttons.map(({ press: _, model, ...button }) => ({
    ...button,
    to: button.to?.node ?? null,
    model: model?.label ?? null,
  }));
  const notes = seen.notes.map(({ place, words, says, editable }) => ({
    place,
    words,
    says,
    editable,
  }));
  return {
    to: seen.recipients.find(({ chosen }) => chosen)?.label ?? "",
    asks: seen.asks,
    recipients: seen.shownRecipients.map(({ label }) => label),
    done: texts(seen.done),
    heading: seen.heading ?? "",
    leeway: seen.leeway ? howFarSays(seen.leeway.line) : "",
    leeway_options: seen.leeway?.options?.rows.map(({ choice: _, ...way }) => way) ?? [],
    details: texts(seen.details),
    unchecked_inputs: seen.uncheckedInputs,
    which: seen.which?.words ?? "",
    amount: seen.amount?.text ?? "",
    ...shownAmounts(seen.amount),
    new_limit: shownNewLimit(seen.amount?.granted ?? null),
    may_not_fit: shownPlanFit(seen.mayNotFit),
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

/** `withCaps` also says which limits the form can raise. */
function shownConfirmation(
  seen: Confirmation,
  withCaps: boolean,
): Record<keyof ShownConfirmation, unknown> {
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
    new_limit: shownNewLimit(seen.granted),
    limit: limit && {
      cap: limit.cap,
      ...(withCaps && { caps: limit.caps.map(({ label }) => label) }),
      amount: limit.amount.text,
      ...shownAmounts(limit.amount),
      new_limit: shownNewLimit(limit.amount.granted),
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

function shownSaid(line: TalkLine): ShownSaid {
  if (line.kind === "relay") {
    return {
      kind: "relay",
      models: figureNames(line.figure),
      label: line.figure.label ?? "",
      sentence: line.sentence,
      ...(line.listOf === null ? {} : { choose: line.listOf }),
      along: line.along,
    };
  }
  const { said } = line;
  const along = line.along === null ? {} : { along: line.along };
  if (said.kind === "output") return { kind: said.kind, text: said.text, ...along };
  if (said.kind === "prose") {
    const by = line.by === null ? {} : { by: line.by };
    return { kind: said.kind, text: said.text, ...by, ...along };
  }
  const all = callsOf(said.calls);
  return {
    kind: "tools",
    summary: all ? totalSays(all, TOOLS) : "",
    folded: restsFolded(said.calls),
    calls: said.calls.map(({ about, status, took }) => ({
      about,
      status: wordOf("CallStatus", status),
      ...(took === null ? {} : { took }),
    })),
    ...along,
  };
}

function shownChatRow(row: ChatRow): ShownChatRow {
  if (row.kind === "moment") return row;
  const { question, answer, about, reading, by, draft, used, problem } = row;
  const said = Object.entries({ about, reading, by, draft, used, problem }).filter(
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
    screen.runs(scriptCase.steps);
    screen.nothingSent();
  });
});

function recipientsOf(model: RunWindow) {
  const box = model.writingBox(SCRIPT.now);
  if (box.kind !== "writing") throw new Error("the box accepts messages");
  return box.shownRecipients;
}

it("addresses the selected session through a handoff even when profiles share a model", () => {
  const { run, thread } = momentCalled("building");
  const [cap, overflow] = run.sessions;
  const [toCap] = thread.addressees;
  if (!cap || !overflow || !toCap) throw new Error("two tasks are at work");
  cap.icon = "cat";
  overflow.agent_profile = "reserve";
  overflow.icon = "owl";
  thread.addressees.reverse();
  const model = new RunWindow(run.id, "approver", "window");
  model.runRead(run, SCRIPT.now);
  model.threadRead(thread);
  model.act({ kind: "write_to", to: toCap.to }, SCRIPT.now);
  expect(recipientsOf(model)).toMatchObject([
    { agent_profile: "reserve", icon: "owl", chosen: false },
    { agent_profile: "builder", icon: "cat", chosen: true },
  ]);

  const after = momentCalled("capping_on_sol");
  after.thread.addressees.reverse();
  const fallback = after.run.sessions.find((session) => session.goes_on_from === cap.id);
  if (!fallback) throw new Error("another profile takes over");
  fallback.icon = "fox";
  const chosen = () => recipientsOf(model).find((recipient) => recipient.chosen);
  model.threadRead(after.thread);
  expect(chosen()).toMatchObject({ agent_profile: null, icon: null });
  model.runRead(after.run, SCRIPT.now);
  expect(chosen()).toMatchObject({ agent_profile: "second", icon: "fox" });
});

it("addresses the next agent by its single seat while other recipients stay neutral", () => {
  const { run, thread } = momentCalled("before_building");
  const node = run.route.nodes.find(({ path }) => path === "build");
  if (!node) throw new Error("the build step is on the route");
  const seat = {
    role: "worker",
    agent_profile: "maker",
    icon: "sprout",
    model: "Opus 5.6",
    picked: true,
  } as const;
  const model = new RunWindow(run.id, "approver", "window");
  model.runRead(structuredClone(run), SCRIPT.now);
  model.threadRead(thread);
  expect(recipientsOf(model)).toMatchObject([{ agent_profile: null, icon: null }]);
  node.seats = [seat];
  model.runRead(structuredClone(run), SCRIPT.now);
  expect(recipientsOf(model)).toMatchObject([{ agent_profile: "maker", icon: "sprout" }]);
  node.seats.push({ ...seat, role: "reader", agent_profile: "other" });
  model.runRead(run, SCRIPT.now);
  expect(recipientsOf(model)).toMatchObject([{ agent_profile: null, icon: null }]);
  const stopped = momentCalled("stopped_at_the_failure");
  model.runRead(stopped.run, SCRIPT.now);
  model.threadRead(stopped.thread);
  expect(recipientsOf(model)).toMatchObject([
    { agent_profile: null, icon: null },
    { agent_profile: null, icon: null },
  ]);
});

const PLAN = "01J0000000000000000000P1AN";
const ASKS = "01J0000000000000000000ASKS";
const CAP = {
  part: { kind: "step", step: "cap" },
  words: "Cap the delay at one minute",
} as const;
const DROPPED = "Not sent. The connection dropped before Yunta answered.";

/** A person sends the plan back with words, and the page goes before the daemon answers. */
const SENT_BACK: readonly Step[] = [
  { step: "open_place", part: { kind: "step", step: "cap" } },
  { step: "open_place", part: { kind: "step", step: "overflow" } },
  { step: "open_place", part: { kind: "choice", id: "where" } },
  { step: "write", text: "Prove attempt 64." },
  { step: "press", button: "Request changes" },
  { step: "words_read", text: "Prove attempt 64." },
  { step: "words_would_go", by_option: { adjust: [] } },
  { step: "wait", ms: 400 },
  { step: "confirm" },
  {
    step: "answer_sent",
    decision: PLAN,
    option: "adjust",
    text: "Prove attempt 64.",
    revision: 10,
  },
];

interface Reload {
  /** What it keeps. */
  readonly keeps: string;
  readonly at: string;
  readonly before: readonly Step[];
  /** Where the run is when the page is back. */
  readonly to?: string;
  readonly after: readonly Step[];
}

const RELOADS: readonly Reload[] = [
  {
    keeps: "the words nobody sent, in the box they were written in",
    at: "plan_gate",
    before: [{ step: "write", text: "Name the constant." }],
    after: [{ step: "box_shows", to: "Answer plan-gate", text: "Name the constant." }],
  },
  {
    keeps: "the answers to the questions of a decision nobody signed",
    at: "questions",
    before: [{ step: "answer_question", decision: ASKS, question: "jitter", answer: "true" }],
    after: [
      {
        step: "questions_show",
        decision: ASKS,
        answered: "2/3",
        rows: [
          { text: "What is the limit?", answer: "one minute", says: "Assumed" },
          { text: "Keep the jitter?", answer: "Yes", says: "" },
          { text: "Which level does it log at?", answer: "", says: "" },
        ],
      },
    ],
  },
  {
    keeps: "the answers to a decision somebody else answered while the page was gone",
    at: "questions",
    before: [{ step: "answer_question", decision: ASKS, question: "log", answer: "info" }],
    to: "building",
    after: [
      {
        step: "outgoing_shows",
        messages: [
          {
            text: "> Which level does it log at?\ninfo",
            says: "Answer plan · Not sent. It was answered before you sent this.",
          },
        ],
      },
    ],
  },
  {
    keeps: "the amount typed for a limit",
    at: "capped",
    before: [{ step: "set_amount", amount: "45m" }],
    after: [{ step: "box_shows", amount: "45m" }],
  },
  {
    keeps: "how far the run goes by itself, picked for a plan nobody approved yet",
    at: "plan_gate",
    before: [
      { step: "show_leeway", open: true },
      { step: "pick_leeway", option: "Stay inside the plan" },
    ],
    after: [
      {
        step: "box_shows",
        leeway:
          "It works on its own, inside the plan. It asks you again before it ships, or if it gets stuck. Only for this plan.",
      },
    ],
  },
  {
    keeps: "a message that did not arrive, until the person takes it back",
    at: "planning",
    before: [
      { step: "write", text: "Name the constant." },
      { step: "press", button: "Send" },
      { step: "message_sent", session: "01J00000000000000000S0P1AN", text: "Name the constant." },
      { step: "refuse", code: "invalid", fix: "Try again." },
    ],
    after: [
      {
        step: "outgoing_shows",
        messages: [
          {
            text: "Name the constant.",
            says: "To builder · Not sent. Try again.",
            sends_again: true,
          },
        ],
      },
      { step: "take_back", text: "Name the constant." },
      { step: "box_shows", text: "Name the constant." },
      { step: "outgoing_shows", messages: [] },
    ],
  },
  {
    keeps: "a message on its way, which goes again as the same one",
    at: "building",
    before: [
      { step: "write", text: "Keep the constant private." },
      { step: "press", button: "Send" },
      {
        step: "message_sent",
        session: "01J000000000000000000S0CAP",
        text: "Keep the constant private.",
      },
    ],
    after: [
      {
        step: "outgoing_shows",
        messages: [
          {
            text: "Keep the constant private.",
            says: `To builder · ${DROPPED}`,
            sends_again: true,
          },
        ],
      },
      { step: "send_again", text: "Keep the constant private." },
      {
        step: "message_sent",
        session: "01J000000000000000000S0CAP",
        text: "Keep the constant private.",
        again: true,
      },
    ],
  },
  {
    keeps: "a note on its way",
    at: "plan_gate",
    before: [
      { step: "quote", ...CAP },
      { step: "write", text: "Name the constant." },
      { step: "keep_note" },
      { step: "note_sent", part: CAP.part, text: "Name the constant." },
    ],
    after: [
      {
        step: "box_shows",
        notes: [
          {
            place: "step cap",
            words: "Name the constant.",
            says: "Not kept. The connection dropped before Yunta answered.",
          },
        ],
      },
    ],
  },
  {
    keeps: "an answer on its way, and asks the daemon whether it is the one that counts",
    at: "plan_gate",
    before: SENT_BACK,
    to: "planning_again",
    after: [
      { step: "outgoing_shows", messages: [] },
      {
        step: "answer_sent",
        decision: PLAN,
        option: "adjust",
        text: "Prove attempt 64.",
        revision: 10,
      },
      { step: "refuse", code: "conflict", fix: "This decision is already answered." },
      {
        step: "outgoing_shows",
        messages: [
          {
            text: "Prove attempt 64.",
            says: "Answer plan-gate · Not sent. It was answered before you sent this.",
          },
        ],
      },
    ],
  },
  {
    keeps: "the words of an answer that never arrived, in the box they were written in",
    at: "plan_gate",
    before: SENT_BACK,
    after: [
      { step: "box_shows", to: "Answer plan-gate", text: "Prove attempt 64." },
      { step: "nothing_sent" },
    ],
  },
  {
    keeps: "a start on its way, so that the same request is the same run",
    at: "delivered",
    before: [
      { step: "write", text: "Log every capped delay." },
      { step: "press", button: "Start follow-up" },
      { step: "start_sent", request: "Log every capped delay." },
    ],
    after: [
      { step: "box_shows", text: "Log every capped delay." },
      { step: "press", button: "Start follow-up" },
      { step: "start_sent", request: "Log every capped delay.", again: true },
    ],
  },
  {
    keeps: "a question on its way, over the one begun after it",
    at: "building",
    before: [
      { step: "open_chat" },
      { step: "write_in_chat", text: "Is it on track?" },
      { step: "ask" },
      { step: "question_sent", question: "Is it on track?" },
      { step: "write_in_chat", text: "And the cost?" },
    ],
    after: [
      { step: "open_chat" },
      { step: "chat_box_shows", text: "Is it on track?\nAnd the cost?" },
    ],
  },
];

describe("a page that reloads", () => {
  it.each(RELOADS)("keeps $keeps", ({ at, before, to = at, after }) => {
    const screen = new Screen({ at });
    screen.runs([{ step: "open" }, ...before]);
    screen.reloads(to);
    screen.runs([{ step: "open" }, ...after]);
    screen.nothingSent();
  });

  it("keeps nothing while nobody wrote anything", () => {
    const screen = new Screen({ at: "plan_gate" });
    screen.runs([{ step: "open" }]);
    expect(screen.written).toBeNull();
  });
});

describe("error presentation and follow-up lost-response handling", () => {
  it("renders problem and optional fix without technical prefixes or data leaks", () => {
    const model = new RunWindow(SCRIPT.run.id, "approver", "test");
    model.act({ kind: "open" }, SCRIPT.now);
    const moment = momentCalled("plan_gate");
    model.runRead(moment.run, SCRIPT.now);
    model.runUnread({
      code: "unavailable",
      rule: "custom_future_rule",
      problem: "Daemon store is temporarily locked.",
      fix: "Retry in a moment.",
      fault_id: "flt_123",
      data: { secret_workspace: "hidden-ws" },
    });
    const line = model.header(SCRIPT.now)?.lines.at(-1)?.text;
    expect(line).toBe(
      "Could not read the run. Daemon store is temporarily locked. Retry in a moment.",
    );
    expect(line).not.toContain("custom_future_rule");
    expect(line).not.toContain("hidden-ws");

    model.chatUnread({
      code: "forbidden",
      rule: "policy_denied",
      problem: "Side chat is disabled by organization policy.",
      data: { secret: "hidden-policy" },
    });
    expect(model.chatBox().off).toBe("Side chat is disabled by organization policy.");
  });

  it("distinguishes lost response from pre-send failure on follow-up starts", () => {
    for (const lostRule of ["daemon_disconnected", "request_timeout", "http_body"]) {
      const screen = new Screen({ at: "delivered" });
      screen.runs([
        { step: "open" },
        { step: "write", text: "Follow up on billing." },
        { step: "press", button: "Start follow-up" },
        { step: "start_sent", request: "Follow up on billing." },
      ]);
      screen.daemonRefuse({
        code: "unavailable",
        rule: lostRule,
        problem: "Connection dropped.",
      });
      screen.runs([
        {
          step: "box_shows",
          done: [
            "Yunta lost the connection before confirming whether the run started. Check runs.",
          ],
        },
        // Retrying reuses the exact same idempotency_key.
        { step: "press", button: "Start follow-up" },
        { step: "start_sent", request: "Follow up on billing.", again: true },
      ]);
    }

    const screen = new Screen({ at: "delivered" });
    screen.runs([
      { step: "open" },
      { step: "write", text: "Follow up on billing." },
      { step: "press", button: "Start follow-up" },
      { step: "start_sent", request: "Follow up on billing." },
    ]);
    screen.daemonRefuse({
      code: "unavailable",
      rule: "network_unreachable",
      problem: "Cannot reach the Yunta daemon.",
      fix: "Check that the daemon is running and retry.",
    });
    screen.runs([
      {
        step: "box_shows",
        done: ["Cannot reach the Yunta daemon. Check that the daemon is running and retry."],
      },
    ]);
  });
});
