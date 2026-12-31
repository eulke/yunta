//! Runs every case of [`RunWindowScript`] on the bare [`RunWindow`], through what a screen reads
//! and calls and nothing else, so a rule that fails here is the model's and not a screen's.
//!
//! A person step first finds what it takes in what the model offers, the way a person finds it on
//! a screen, and a case no person could take fails. Every failing case is reported at once.

// The script's crate builds on Unix alone.
#![cfg(unix)]

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Debug;

use jiff::tz::TimeZone;
use yunta_domain::config::AgentProfileIcon;
use yunta_domain::event::DecisionKind;
use yunta_domain::id::{SessionId, Timestamp};
use yunta_domain::mark::Marked;
use yunta_domain::meter::Meter;
use yunta_domain::outside_plan::OutsideAnswer;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    DecisionGetParams, DecisionResolveResult, DecisionSubmission, ResumeSubmission, RunGrantResult,
    RunResumeResult, RunStartResult, RunSyncParams, SideChatGetParams,
};
use yunta_protocol::side_chat::SideChat;
use yunta_protocol::thread::ThreadEntryBody;
use yunta_protocol::views::{RunView, SeatView};
use yunta_render::model_picker::PickerAction;
use yunta_render::relay::Along;
use yunta_render::run_window::{
    changes_say, checks_say, decision_says, failure_says, follows_say, message_says, outcome_rows,
    Action, AmountField, Asks, Call, ChatAct, ChatRow, Confirmation, Destination, ExchangeView,
    Focus, Granted, KeptNote, LeewayAct, Link, ModelAct, Opens, OutgoingMessage, PlanFit, Quoted,
    Reaction, RunWindow, Said, StepAmount, TalkLine, Ticket, TonedLine, UsageAct, Writing,
    WritingBox, TOOLS,
};
use yunta_testkit::run_window::{
    Moment, RunWindowScript, ScriptCase, ScriptLink, ScriptPlace, SentAnswer, SentWords,
    ShownAlong, ShownAsks, ShownBox, ShownButton, ShownCall, ShownChatBox, ShownChatCost,
    ShownChatRow, ShownConfirmation, ShownFocus, ShownGoing, ShownHeader, ShownLeeway, ShownLimit,
    ShownMessage, ShownMeter, ShownModelUse, ShownNewLimit, ShownNote, ShownOpens, ShownPlan,
    ShownPlanFit, ShownQuestion, ShownSaid, ShownUsageCard, ShownWaiting, Step,
};

/// A screen ticks once a second.
const TICK_MS: i64 = 1_000;

/// Reached by: `crates/testkit/data/run_window_script.json`, `crates/testkit/src/run_window.rs`, `crates/protocol/src/thread.rs`, `crates/protocol/src/side_chat.rs`
#[test]
fn the_model_runs_the_whole_script() {
    let script = RunWindowScript::load().expect("the script of a run's window parses");
    let failed: Vec<String> = script
        .cases
        .iter()
        .filter_map(|case| Some(format!("{}: {}", case.name, run(&script, case).err()?)))
        .collect();
    assert!(
        failed.is_empty(),
        "{} of {} cases fail:\n{}",
        failed.len(),
        script.cases.len(),
        failed.join("\n")
    );
}

fn chosen_agent_profile(
    screen: &Screen<'_>,
) -> Result<(Option<String>, Option<AgentProfileIcon>), String> {
    let mut listed = screen.writing()?.recipients.into_iter();
    let chosen = listed.find(|it| it.chosen).ok_or("a chosen recipient")?;
    Ok((chosen.agent_profile, chosen.icon))
}

/// The labels name the work. Each recipient follows the session that receives the message.
///
/// Reached by: `crates/render/src/run_window/writing.rs`, `crates/render/src/relay.rs`, `crates/testkit/data/run_window_script.json`
#[test]
fn recipients_follow_their_sessions_through_a_handoff_on_a_shared_model() -> Outcome {
    let script = RunWindowScript::load().expect("the script parses");
    let case = script
        .cases
        .iter()
        .find(|case| case.at == "building")
        .ok_or("building")?;
    let mut screen = Screen::new(&script, case)?;
    let [cap, overflow] = screen.at.run.sessions.as_mut_slice() else {
        return Err("two tasks are at work".into());
    };
    let first = cap.id.clone();
    cap.icon = Some(AgentProfileIcon::Cat);
    overflow.agent_profile = "reserve".into();
    overflow.icon = Some(AgentProfileIcon::Owl);
    let addressees = &mut screen.at.thread.addressees;
    let to = addressees.first().ok_or("a recipient")?.to.clone();
    addressees.reverse();
    screen.act(Action::Open)?;
    screen.act(Action::WriteTo(to))?;
    let recipients = screen.writing()?.recipients;
    let shown = recipients
        .iter()
        .map(|it| (it.agent_profile.as_deref(), it.icon, it.chosen));
    assert_eq!(
        shown.collect::<Vec<_>>(),
        [
            (Some("reserve"), Some(AgentProfileIcon::Owl), false),
            (Some("builder"), Some(AgentProfileIcon::Cat), true),
        ]
    );

    let mut after = script.moment("capping_on_sol")?;
    after.thread.addressees.reverse();
    let fallback = after
        .run
        .sessions
        .iter_mut()
        .find(|it| it.goes_on_from.as_ref() == Some(&first));
    fallback.ok_or("a fallback takes over")?.icon = Some(AgentProfileIcon::Fox);
    screen.model.thread_read(after.thread);
    assert_eq!(chosen_agent_profile(&screen)?, (None, None));
    screen.model.run_read(after.run, screen.now);
    assert_eq!(
        chosen_agent_profile(&screen)?,
        (Some("second".into()), Some(AgentProfileIcon::Fox))
    );
    Ok(())
}

/// Reached by: `crates/render/src/run_window/writing.rs`, `crates/testkit/data/run_window_script.json`
#[test]
fn the_next_agent_has_an_agent_profile_only_when_its_seat_is_known() -> Outcome {
    let script = RunWindowScript::load().expect("the script parses");
    let case = script
        .cases
        .iter()
        .find(|case| case.at == "before_building")
        .ok_or("before building")?;
    let mut screen = Screen::new(&script, case)?;
    let seat = SeatView {
        binding: None,
        role: "worker".parse().expect("a role"),
        agent_profile: "maker".parse().expect("an agent profile"),
        icon: Some(AgentProfileIcon::Sprout),
        cli: None,
        model: "Opus 5.6".into(),
        picked: true,
    };
    let other = SeatView {
        role: "reader".parse().expect("a role"),
        agent_profile: "other".parse().expect("an agent profile"),
        ..seat.clone()
    };
    screen.act(Action::Open)?;
    let maker = (Some("maker".into()), Some(AgentProfileIcon::Sprout));
    for (seats, expected) in [
        (vec![], (None, None)),
        (vec![seat.clone()], maker),
        (vec![seat, other], (None, None)),
    ] {
        let mut run = screen.at.run.clone();
        let mut nodes = run.route.nodes.iter_mut();
        let build = nodes
            .find(|node| node.path.as_str() == "build")
            .ok_or("the build step")?;
        build.seats = seats;
        screen.model.run_read(run, screen.now);
        assert_eq!(chosen_agent_profile(&screen)?, expected);
    }
    let stopped = script.moment("stopped_at_the_failure")?;
    screen.model.run_read(stopped.run, screen.now);
    screen.model.thread_read(stopped.thread);
    let others = screen.writing()?.recipients;
    assert_eq!(others.len(), 2);
    assert!(others
        .iter()
        .all(|it| it.agent_profile.is_none() && it.icon.is_none()));
    Ok(())
}

/// Reached by: `crates/render/src/run_window/deciding.rs`, `crates/testkit/data/run_window_script.json`
#[test]
fn the_same_step_receives_answers_going_forward_and_a_plan_sent_back() -> Outcome {
    let script = RunWindowScript::load().expect("the script of a run's window parses");
    for (at, expected) in [
        ("questions", vec![Destination::Forward("plan".into())]),
        (
            "plan_gate",
            vec![
                Destination::Return("plan".into()),
                Destination::Forward("build".into()),
            ],
        ),
    ] {
        let case = script.cases.iter().find(|case| case.at == at).ok_or(at)?;
        let mut screen = Screen::new(&script, case)?;
        screen.act(Action::Open)?;
        let buttons = screen.writing()?.buttons;
        let routes: Vec<_> = buttons.into_iter().filter_map(|button| button.to).collect();
        assert_eq!(routes, expected, "{at}");
    }
    Ok(())
}

/// The cases show every window with the answers that a question about files outside the plan has
/// here, so these are the ones the engine offers, in its order.
///
/// Reached by: `crates/domain/src/outside_plan/request.rs`, `crates/testkit/data/run_window_script.json`
#[test]
fn the_script_offers_what_the_engine_offers_about_a_file() {
    let script = RunWindowScript::load().expect("the script of a run's window parses");
    let moment = (script.moment("failed_and_scope_asked")).expect("the moment is in the script");
    let mut decisions = moment.decisions.iter();
    let about_a_file = decisions.find(|asked| asked.kind == DecisionKind::OutsidePlan);
    let menu = &about_a_file.expect("a step asks for a file").menu;
    let offered = menu
        .iter()
        .map(|entry| (entry.option.as_str(), entry.label.as_str()));
    let of_the_engine = OutsideAnswer::ALL.map(|answer| (answer.as_str(), answer.label()));
    assert_eq!(offered.collect::<Vec<_>>(), of_the_engine);
}

/// What keeps a step from holding.
type Outcome = Result<(), String>;

fn run(script: &RunWindowScript, case: &ScriptCase) -> Outcome {
    let mut screen = Screen::new(script, case)?;
    for (at, step) in case.steps.iter().enumerate() {
        screen
            .take(step)
            .map_err(|why| format!("step {}, {step:?}: {why}", at + 1))?;
    }
    screen
        .nothing_sent()
        .map_err(|why| format!("at the end: {why}"))
}

fn same<T: PartialEq + Debug>(seen: &T, stated: &T) -> Outcome {
    if seen == stated {
        Ok(())
    } else {
        Err(format!("the model has {seen:?}"))
    }
}

/// A field a step states. One it leaves out may read anything.
fn stated<T: PartialEq + Debug>(name: &str, seen: T, stated: Option<&T>) -> Outcome {
    match stated {
        Some(stated) if seen != *stated => Err(format!("{name}: the model has {seen:?}")),
        _ => Ok(()),
    }
}

fn texts(lines: &[TonedLine]) -> Vec<String> {
    lines.iter().map(|line| line.text.clone()).collect()
}

/// The model with the calls it asked for, as a screen keeps them.
struct Screen<'a> {
    script: &'a RunWindowScript,
    model: RunWindow,
    now: Timestamp,
    at: Moment,
    keeps: BTreeMap<SessionId, String>,
    words: SentWords,
    chat: SideChat,
    /// Reads wait for a step.
    holds: bool,
    waiting: VecDeque<Call>,
    /// The methods of the reads sent while they wait, not yet taken by a step.
    reads: Vec<String>,
    /// Not yet taken by a `*_sent` step, oldest first.
    sent: VecDeque<Call>,
    /// The same calls without an answer, oldest first.
    unanswered: VecDeque<Call>,
    waits_for_the_chat: Option<SideChatGetParams>,
    opened: Vec<String>,
    start_key: Option<String>,
    focus: Option<Focus>,
    opens: Option<Opens>,
}

impl<'a> Screen<'a> {
    fn new(script: &'a RunWindowScript, case: &ScriptCase) -> Result<Self, String> {
        let at = script.moment(&case.at)?;
        Ok(Self {
            script,
            model: RunWindow::new(at.run.id.clone(), case.role, "window".to_string()),
            now: script.now,
            at,
            keeps: BTreeMap::new(),
            words: SentWords::default(),
            chat: script.chat("empty")?,
            holds: false,
            waiting: VecDeque::new(),
            reads: Vec::new(),
            sent: VecDeque::new(),
            unanswered: VecDeque::new(),
            waits_for_the_chat: None,
            opened: Vec::new(),
            start_key: None,
            focus: None,
            opens: None,
        })
    }

    fn act(&mut self, action: Action) -> Outcome {
        let reaction = self.model.act(action, self.now);
        self.react(reaction)
    }

    fn react(&mut self, reaction: Reaction) -> Outcome {
        self.focus = reaction.focus.or(self.focus.take());
        self.opens = reaction.open.or(self.opens.take());
        for call in reaction.send {
            if let Some(method) = read_method(&call) {
                if self.holds {
                    self.reads.push(method.to_string());
                    self.waiting.push_back(call);
                } else {
                    self.answer(call)?;
                }
                continue;
            }
            match call {
                Call::MarkOpened(params) => self.opened.push(params.place),
                Call::ReadChat(params) => {
                    same(&params.after.as_ref(), &Some(&self.chat.mark))?;
                    self.waits_for_the_chat = Some(params);
                }
                call => {
                    self.sent.push_back(call.clone());
                    self.unanswered.push_back(call);
                }
            }
        }
        // A screen drops its connection as soon as the pane waits for nothing.
        if !self.model.side_chat_is_open() {
            self.waits_for_the_chat = None;
        }
        Ok(())
    }

    /// Answers a read from the moment the run is at.
    fn answer(&mut self, read: Call) -> Outcome {
        let reaction = match read {
            Call::ReadRun(_) => self.model.run_read(self.at.run.clone(), self.now),
            Call::ReadThread(_) => self.model.thread_read(self.words.thread(&self.at)),
            Call::ReadDecision(ticket, params) => self.decision(ticket, &params)?,
            Call::ReadVoice(params) => {
                let kept = self.keeps.get(&params.session_id).map(String::as_str);
                let page = params.before.as_deref().or(kept).unwrap_or("nothing");
                let page = self.script.voice(page)?;
                self.model.voice_read(&params, page, self.now)
            }
            Call::ReadChat(_) => self.model.chat_read(self.chat.clone()),
            Call::ReadModels(refresh) => self.model.models_read(refresh, &self.at.models),
            Call::ReadProviders => self.model.providers_read(&[]),
            Call::ReadQuotas(params) => {
                same(&params.project, &self.at.run.project)?;
                (self.model).quotas_read(params.refresh, self.script.quotas.clone())
            }
            other => return Err(format!("{other:?} is no read")),
        };
        self.react(reaction)
    }

    fn decision(&mut self, ticket: Ticket, asked: &DecisionGetParams) -> Result<Reaction, String> {
        Ok(match self.at.decision(&asked.decision_id) {
            Ok(view) => self.model.decision_read(ticket, view.clone(), self.now),
            Err(_) => self
                .model
                .decision_unread(ticket, refusal("not_found", "It is closed.")),
        })
    }

    fn take(&mut self, step: &Step) -> Outcome {
        match step {
            Step::BeganWith { warnings } => {
                self.model.began_with(warnings);
                Ok(())
            }
            Step::Open {} => self.act(Action::Open),
            Step::Leave {} => self.act(Action::Leave),
            Step::GoTo { decision } => self.act(Action::GoTo(decision.clone())),
            Step::WriteTo { to } => {
                let writing = self.writing()?;
                let mut listed = writing.recipients.into_iter();
                let to = listed.find(|recipient| recipient.label == *to);
                self.act(Action::WriteTo(to.ok_or("the box does not list it")?.to))
            }
            Step::Write { text } => {
                self.writing()?;
                self.act(Action::Write(text.clone()))
            }
            Step::Quote(place) => self.act(Action::Quote(quoted(place))),
            Step::QuoteOffers(offer) => {
                let quoting = self.model.quoting();
                let says = quoting.map(|quoting| quoting.words(&quoted(&offer.place())));
                same(&says.unwrap_or_default(), &offer.says)
            }
            Step::DropQuote {} => self.act(Action::DropQuote),
            Step::KeepNote {} => {
                same(&self.writing()?.keeps_note, &true)?;
                self.act(Action::KeepNote)
            }
            Step::OpenNote { place, words } => {
                let note = self.note(place, words)?;
                self.act(Action::OpenNote(note))
            }
            Step::RemoveNote { place, words } => {
                let note = self.note(place, words)?;
                if !note.editable() {
                    return Err("it is not the reader's to remove".into());
                }
                self.act(Action::RemoveNote(note))
            }
            Step::AnswerQuestion {
                decision,
                question,
                answer,
            } => {
                let card = self.model.questions(decision).ok_or("it asks nothing")?;
                let mut rows = card.rows.iter();
                rows.find(|row| row.id == *question)
                    .ok_or("the card does not have it")?;
                self.act(Action::AnswerQuestion {
                    decision: decision.clone(),
                    question: question.clone(),
                    answer: answer.clone(),
                })
            }
            Step::SetAmount { amount } => self.act(Action::SetAmount(amount.clone())),
            Step::ShowLeeway { open } => {
                self.writing()?.leeway.ok_or("the box approves no plan")?;
                self.act(Action::Leeway(LeewayAct::Show(*open)))
            }
            Step::PickLeeway { option } => {
                let options = self.writing()?.leeway.and_then(|field| field.options);
                let options = options.ok_or("the options are closed")?;
                let row = options.rows.iter().find(|row| row.name == *option);
                let row = row.ok_or_else(|| format!("no option reads `{option}`"))?;
                self.act(Action::Leeway(LeewayAct::Pick(row.choice)))
            }
            Step::Press { button } => {
                let buttons = self.writing()?.buttons;
                let pressed = buttons.iter().find(|shown| shown.label == *button);
                let pressed = pressed.ok_or_else(|| format!("the box has {buttons:?}"))?;
                self.act(Action::Press(pressed.press.clone()))
            }
            Step::Pick { item } => {
                let menu = self.model.menu();
                let picked = menu.iter().find(|shown| shown.label == item);
                let does = picked.ok_or_else(|| format!("the menu has {menu:?}"))?.does;
                self.act(Action::Pick(does))
            }
            Step::OpenModels {} => {
                let buttons = self.writing()?.buttons;
                same(&buttons.iter().any(|button| button.model.is_some()), &true)?;
                self.act(Action::Model(ModelAct::Open))
            }
            Step::PickModel { provider, model } => {
                let shown = self.model.models(self.now).ok_or("the picker is closed")?;
                let mut sections = shown.sections.iter();
                let section = sections.find(|section| section.name == *provider);
                let mut rows = section.ok_or("it does not list the provider")?.shown();
                let row = rows.find(|row| row.label == *model);
                let picked = row.ok_or("it does not list the model")?.picks.clone();
                self.act(Action::Model(ModelAct::Step(PickerAction::Pick(picked))))
            }
            Step::CloseModels {} => self.act(Action::Model(ModelAct::Close)),
            Step::ResumeFromCheckpoint {} => {
                let header = self
                    .model
                    .header(self.now, &TimeZone::UTC)
                    .ok_or("no header shows")?;
                same(&header.offers_checkpoint, &true)?;
                self.act(Action::ResumeFromCheckpoint)
            }
            Step::OpenUsage {} => {
                let header = self.model.header(self.now, &TimeZone::UTC);
                let header = header.ok_or("no header shows")?;
                same(&header.meter.is_some(), &true)?;
                self.act(Action::Usage(UsageAct::Open))
            }
            Step::CloseUsage {} => self.act(Action::Usage(UsageAct::Close)),
            Step::RaiseTheLimit {} => {
                let card = self
                    .model
                    .usage_card(self.now)
                    .ok_or("the card is closed")?;
                same(&card.raises_the_limit, &true)?;
                self.act(Action::Usage(UsageAct::RaiseTheLimit))
            }
            Step::OpenUsageInTheRecord {} => {
                let card = self.model.usage_card(self.now);
                card.ok_or("the card is closed")?;
                self.act(Action::Usage(UsageAct::OpenRecord))
            }
            Step::TapAmount { amount } => {
                let field = self.amount_field()?;
                let mut choices = field.choices.iter();
                let tapped = choices.find(|choice| choice.amount == *amount);
                let tapped = tapped.ok_or_else(|| format!("the model has {field:?}"))?;
                self.act(Action::SetAmount(tapped.amount.clone()))
            }
            Step::SetLimit { cap, node } => self.act(Action::SetLimit {
                cap: *cap,
                node: node.clone(),
            }),
            Step::Accept { on } => self.act(Action::Accept(*on)),
            Step::Confirm {} => self.act(Action::Confirm),
            Step::Back {} => self.act(Action::Back),
            Step::ReadAgain {} => self.act(Action::ReadAgain),
            Step::SendAgain { text } => {
                let ticket = self.message(text, |message| message.sends_again)?;
                self.act(Action::SendAgain(ticket))
            }
            Step::TakeBack { text } => {
                let ticket = self.message(text, |_| true)?;
                self.act(Action::TakeBack(ticket))
            }
            Step::OpenPlace { part } => self.act(Action::Opened {
                part: part.clone(),
                document: None,
            }),
            Step::OpenRow { session } => self.act(Action::ListenTo(session.clone())),
            Step::CloseRow { session } => self.act(Action::StopListening(session.clone())),
            Step::ReadFurtherBack { session } => {
                same(&self.model.goes_further_back(session), &true)?;
                self.act(Action::ReadFurtherBack(session.clone()))
            }
            Step::OpenChat {} => self.act(Action::Chat(ChatAct::Open)),
            Step::CloseChat {} => self.act(Action::Chat(ChatAct::Close)),
            Step::WriteInChat { text } => self.act(Action::Chat(ChatAct::Write(text.clone()))),
            Step::AskAbout(place) => self.act(Action::Chat(ChatAct::About(quoted(place)))),
            Step::Ask {} => self.act(Action::Chat(ChatAct::Ask)),
            Step::Suggest { question } => {
                let suggested = self.model.chat_box().suggestions;
                same(&suggested.contains(question), &true)?;
                self.act(Action::Chat(ChatAct::Suggest(question.clone())))
            }
            Step::StopChat {} => {
                self.exchange(|exchange| exchange.stops)?;
                self.act(Action::Chat(ChatAct::Stop))
            }
            Step::AskAgain { question } => {
                let id = self.exchange(|it| it.asks_again && it.question == *question)?;
                self.act(Action::Chat(ChatAct::AskAgain(id)))
            }
            Step::UseDraft { question } => {
                let id = self.exchange(|it| it.draft.is_some() && it.question == *question)?;
                self.act(Action::Chat(ChatAct::UseDraft(id)))
            }
            Step::Wait { ms } => {
                let until = self.now.saturating_add_millis(*ms);
                while self.now < until {
                    let next = self.now.saturating_add_millis(TICK_MS);
                    self.now = next.min(until);
                    let reaction = self.model.tick(self.now);
                    self.react(reaction)?;
                }
                Ok(())
            }
            answered => self.daemon(answered),
        }
    }

    /// What the daemon answers or says by itself.
    fn daemon(&mut self, step: &Step) -> Outcome {
        let reaction = match step {
            Step::RunMoves { to } => {
                self.at = self.script.moment(to)?;
                self.model.run_read(self.at.run.clone(), self.now)
            }
            Step::LateAnswer { of } => {
                let late = self.script.moment(of)?;
                let run = self.model.run_read(late.run, self.now);
                self.react(run)?;
                self.model.thread_read(late.thread)
            }
            Step::HoldReads {} => {
                self.holds = true;
                return Ok(());
            }
            Step::AnswerReads { as_at } => {
                let now = self.at.clone();
                if let Some(then) = as_at {
                    self.at = self.script.moment(then)?;
                }
                for read in std::mem::take(&mut self.waiting) {
                    self.answer(read)?;
                }
                self.at = now;
                return Ok(());
            }
            Step::FailReads { fix } => {
                for read in std::mem::take(&mut self.waiting) {
                    let error = refusal("unavailable", fix);
                    let reaction = match read {
                        Call::ReadRun(_) => self.model.run_unread(error),
                        Call::ReadThread(_) => self.model.thread_unread(error),
                        Call::ReadDecision(ticket, _) => self.model.decision_unread(ticket, error),
                        Call::ReadVoice(params) => self.model.voice_unread(&params, error),
                        Call::ReadChat(_) => self.model.chat_unread(error),
                        Call::ReadModels(refresh) => self.model.models_unread(refresh),
                        // What stops a provider stays unknown, and nothing waits for it.
                        Call::ReadProviders => Reaction::default(),
                        Call::ReadQuotas(_) => {
                            self.model.quotas_unread();
                            Reaction::default()
                        }
                        other => return Err(format!("{other:?} is no read")),
                    };
                    self.react(reaction)?;
                }
                return Ok(());
            }
            Step::Link { state, reason } => {
                if *state != ScriptLink::Online {
                    // Whatever was on its way has no answer.
                    self.unanswered.clear();
                    self.waiting.clear();
                    self.waits_for_the_chat = None;
                }
                self.model.linked(match state {
                    ScriptLink::Online => Link::Online,
                    ScriptLink::Offline => Link::Offline,
                    ScriptLink::Resyncing => Link::Resyncing,
                    ScriptLink::Maintenance => Link::Maintenance {
                        reason: reason.clone(),
                    },
                })
            }
            Step::WordsWouldGo(words) => {
                let Call::ReadDecision(ticket, params) =
                    self.next(|call| matches!(call, Call::ReadDecision(..)))?
                else {
                    return Err("no read of the words waits".to_string());
                };
                let view = self.at.read_with_words(&params.decision_id, words)?;
                self.model.decision_read(ticket, view, self.now)
            }
            Step::GrantWouldDo { preview } => {
                let Call::PreviewGrant(ticket, _) =
                    self.next(|call| matches!(call, Call::PreviewGrant(..)))?
                else {
                    return Err("no preview waits".to_string());
                };
                let preview = self.script.preview(preview)?;
                self.model.grant_previewed(ticket, preview, self.now);
                return Ok(());
            }
            Step::AcceptMessage {} => match self.next(|call| matches!(call, Call::Steer(..)))? {
                Call::Steer(ticket, _) => self.model.message_accepted(ticket),
                other => return Err(format!("{other:?}")),
            },
            Step::NoteKept { to } => {
                let Call::KeepNote(ticket, params) =
                    self.next(|call| matches!(call, Call::KeepNote(..)))?
                else {
                    return Err("no note waits".to_string());
                };
                self.at = self.script.moment(to)?;
                let view = self.at.decision(&params.decision_id)?.clone();
                self.model.note_kept(ticket, view)
            }
            Step::Refuse { code, fix } => {
                let error = ProtocolError::new(*code, None, fix.clone());
                match self.next(|call| !matches!(call, Call::Ask(_) | Call::StopChat(_)))? {
                    Call::Steer(ticket, _) => self.model.message_refused(ticket, &error),
                    Call::KeepNote(ticket, _) => self.model.note_refused(ticket, &error),
                    Call::ReadDecision(ticket, _) => self.model.decision_unread(ticket, error),
                    Call::Resolve(ticket, _) => self.model.answer_refused(ticket, error),
                    Call::PreviewGrant(ticket, _) => {
                        self.model.grant_unpreviewed(ticket, &error);
                        Reaction::default()
                    }
                    _ => self.model.refused(error),
                }
            }
            Step::Answered {
                to,
                granted,
                picked,
                warnings,
            } => {
                let Call::Resolve(ticket, _) =
                    self.next(|call| matches!(call, Call::Resolve(..)))?
                else {
                    return Err("no answer waits".to_string());
                };
                self.at = self.script.moment(to)?;
                let result = DecisionResolveResult {
                    run: self.at.run.clone(),
                    rebound: Vec::new(),
                    granted: granted.clone(),
                    picked: picked.clone(),
                    warnings: warnings.clone(),
                };
                self.model.answered(ticket, result, self.now)
            }
            Step::Acted { to } => {
                let acts =
                    |call: &Call| matches!(call, Call::Stop(_) | Call::Close(_) | Call::Sync(_));
                let call = self.next(acts)?;
                self.at = self.script.moment(to)?;
                let run = self.at.run.clone();
                match call {
                    Call::Sync(_) => self.model.run_read(run, self.now),
                    _ => self.model.run_acted(run, self.now),
                }
            }
            Step::Resumed {
                to,
                model,
                warnings,
            } => {
                self.next(|call| matches!(call, Call::Resume(_)))?;
                self.at = self.script.moment(to)?;
                let result = RunResumeResult {
                    run: self.at.run.clone(),
                    model: model.clone(),
                    warnings: warnings.clone(),
                };
                self.model.resumed(result, self.now)
            }
            Step::Granted { to, granted } => {
                self.next(|call| matches!(call, Call::Grant(_)))?;
                self.at = self.script.moment(to)?;
                let result = RunGrantResult {
                    run: self.at.run.clone(),
                    granted: granted.clone(),
                };
                self.model.granted(result, self.now)
            }
            Step::Interrupted {} => {
                self.next(|call| matches!(call, Call::Interrupt(_)))?;
                self.model.interrupted()
            }
            Step::Deleted {} => {
                self.next(|call| matches!(call, Call::Delete(_)))?;
                self.model.deleted()
            }
            Step::Started { run, warnings } => {
                self.next(|call| matches!(call, Call::Start(_)))?;
                self.model.started(RunStartResult {
                    run: RunView {
                        id: run.clone(),
                        ..self.at.run.clone()
                    },
                    warnings: warnings.clone(),
                })
            }
            Step::Keeps { session, voice } => {
                self.keeps.insert(session.clone(), voice.clone());
                return Ok(());
            }
            Step::Hears { frames } => {
                for frame in frames {
                    let reaction = self.model.heard(frame.clone(), self.now);
                    self.react(reaction)?;
                }
                return Ok(());
            }
            Step::Lags {} => self.model.lagged(),
            Step::ChatIs { chat } => {
                self.chat = self.script.chat(chat)?;
                self.waits_for_the_chat = None;
                let asked = (self.unanswered.iter()).any(|call| matches!(call, Call::Ask(_)));
                self.unanswered
                    .retain(|call| !matches!(call, Call::Ask(_) | Call::StopChat(_)));
                if asked {
                    self.model.question_taken(self.chat.clone())
                } else {
                    self.model.chat_read(self.chat.clone())
                }
            }
            Step::ChatRefuses { code, fix } => {
                self.next(|call| matches!(call, Call::Ask(_)))?;
                (self.model).question_refused(ProtocolError::new(*code, None, fix.clone()))
            }
            observed => return self.observe(observed),
        };
        self.react(reaction)
    }

    /// Takes the oldest request without an answer that `is` one.
    fn next(&mut self, is: impl Fn(&Call) -> bool) -> Result<Call, String> {
        let at = self.unanswered.iter().position(is);
        at.and_then(|at| self.unanswered.remove(at))
            .ok_or_else(|| "no request waits for it".to_string())
    }

    fn observe(&mut self, step: &Step) -> Outcome {
        let took = || Err("the model sent something else".to_string());
        match step {
            Step::ReadsSent { methods } => {
                let mut sent = std::mem::take(&mut self.reads);
                let mut stated = methods.clone();
                sent.sort();
                stated.sort();
                same(&sent, &stated)
            }
            Step::WordsRead { text, notes } => match self.taken()? {
                Call::ReadDecision(_, params) => {
                    same(&(&params.text, &params.notes), &(text, notes))
                }
                _ => took(),
            },
            Step::GrantRead { cap, node, text } => match self.taken()? {
                Call::PreviewGrant(_, params) => same(
                    &(params.cap, &params.node, &params.text),
                    &(*cap, node, text),
                ),
                _ => took(),
            },
            Step::MessageSent {
                session,
                text,
                again,
            } => match self.taken()? {
                Call::Steer(_, params) => {
                    same(
                        &(params.session_id.as_ref(), params.message.as_ref()),
                        &(Some(session), Some(text)),
                    )?;
                    let key = params.idempotency_key.ok_or("it has no key")?;
                    same(&self.words.went(text, &key, &self.at), again)
                }
                _ => took(),
            },
            Step::NoteSent {
                part,
                passage,
                text,
            } => match self.taken()? {
                Call::KeepNote(_, params) => same(
                    &(&params.part, &params.passage, &params.text),
                    &(part, passage, text),
                ),
                _ => took(),
            },
            Step::AnswerSent(answer) => match self.taken()? {
                Call::Resolve(
                    _,
                    DecisionSubmission {
                        answer: params,
                        return_after_commit: true,
                        supports_criterion_scopes: true,
                    },
                ) => same(
                    &SentAnswer {
                        decision: params.decision_id,
                        option: params.option.to_string(),
                        text: params.text,
                        notes: params.notes,
                        answers: params.answers,
                        model: params.model,
                        outside_plan: params.outside_plan,
                        revision: params.expected_revision.unwrap_or_default(),
                    },
                    answer,
                ),
                _ => took(),
            },
            Step::InterruptSent { session, text } => match self.taken()? {
                Call::Interrupt(params) => {
                    same(
                        &(params.session_id.as_ref(), &params.message),
                        &(Some(session), text),
                    )?;
                    same(&params.idempotency_key.is_some(), &text.is_some())?;
                    if let (Some(text), Some(key)) = (text, params.idempotency_key) {
                        self.words.went(text, &key, &self.at);
                    }
                    Ok(())
                }
                _ => took(),
            },
            Step::ActSent {
                method,
                model,
                force,
            } => {
                let (sent, with, forced) = match self.taken()? {
                    Call::Stop(_) => ("run.stop", None, false),
                    Call::Close(_) => ("run.close", None, false),
                    Call::Sync(RunSyncParams {
                        return_after_commit: true,
                        ..
                    }) => ("run.sync", None, false),
                    Call::Resume(ResumeSubmission {
                        resume,
                        return_after_commit: true,
                    }) => ("run.resume", resume.model, false),
                    Call::Delete(params) => ("run.delete", None, params.force),
                    _ => return took(),
                };
                same(&(sent, &with, forced), &(method.as_str(), model, *force))
            }
            Step::GrantSent { cap, amount, node } => match self.taken()? {
                Call::Grant(params) => same(
                    &(params.cap, &params.amount, &params.node),
                    &(*cap, amount, node),
                ),
                _ => took(),
            },
            Step::StartSent { request, again } => match self.taken()? {
                Call::Start(params) => {
                    let run = params.run;
                    same(
                        &(params.follows.as_ref(), params.return_after_commit),
                        &(Some(&self.at.run.id), true),
                    )?;
                    same(
                        &(run.request.as_ref(), &run.workflow, &run.project),
                        &(Some(request), &self.at.run.workflow, &self.at.run.project),
                    )?;
                    same(&run.idempotency_key.is_some(), &true)?;
                    let same_key = run.idempotency_key == self.start_key;
                    self.start_key = run.idempotency_key;
                    same(&same_key, again)
                }
                _ => took(),
            },
            Step::QuestionSent { question, about } => match self.taken()? {
                Call::Ask(params) => {
                    let label = params.about.map(|about| about.label);
                    same(&(&params.question, &label), &(question, about))
                }
                _ => took(),
            },
            Step::StopChatSent {} => match self.taken()? {
                Call::StopChat(_) => Ok(()),
                _ => took(),
            },
            Step::NothingSent {} => self.nothing_sent(),
            Step::ChatWaits { waits } => same(&self.waits_for_the_chat.is_some(), waits),
            Step::MarkedOpened { places } => {
                let mut opened = self.opened.clone();
                let mut stated = places.clone();
                opened.sort();
                stated.sort();
                same(&opened, &stated)
            }
            Step::FocusOn { at } => {
                let focus = self.focus.as_ref().map(|focus| match focus {
                    Focus::Text => ShownFocus::Text,
                    Focus::Confirmation => ShownFocus::Confirmation,
                    Focus::ChatText => ShownFocus::ChatText,
                });
                same(&focus, &Some(*at))
            }
            Step::ScreenOpens { opens } => {
                let opened = self.opens.take().map(|opened| match opened {
                    Opens::Run { run, warnings } => ShownOpens::Run { id: run, warnings },
                    Opens::NewRun { request, .. } => ShownOpens::NewRun(request),
                    Opens::Runs => ShownOpens::Runs,
                    Opens::Usage => ShownOpens::Usage,
                });
                same(&opened.as_ref(), &Some(opens))
            }
            shown => self.shows(shown),
        }
    }

    fn shows(&self, step: &Step) -> Outcome {
        match step {
            Step::HeaderShows(shown) => self.header_shows(shown),
            Step::MeterShows(shown) => {
                let header = self.model.header(self.now, &TimeZone::UTC);
                let header = header.ok_or("no header shows")?;
                let meter = header.meter.ok_or("the header has no meter")?;
                meter_shows(&meter, shown)
            }
            Step::NoMeter {} => {
                let header = self.model.header(self.now, &TimeZone::UTC);
                let header = header.ok_or("no header shows")?;
                same(&header.meter, &None)
            }
            Step::UsageCardShows(shown) => self.usage_card_shows(shown),
            Step::NoUsageCard {} => same(&self.model.usage_card(self.now), &None),
            Step::StepAmount { entry, says, level } => {
                let thread = self.model.thread().ok_or("no thread shows")?;
                let entry = thread.entries.iter().find(|held| held.id == *entry);
                let amount = self.model.step_amount(&entry.ok_or("no row is it")?.body);
                let (seen, close) = match amount {
                    None => ("", None),
                    Some(StepAmount::Cost(cost)) => (cost, None),
                    Some(StepAmount::OfItsLimit(meter)) => {
                        (meter.amount.as_str(), Some(meter.level))
                    }
                };
                same(&(seen, close), &(says.as_str(), *level))
            }
            Step::BoxShows(shown) => self.box_shows(shown),
            Step::ModelsOpen { open } => same(&self.model.models(self.now).is_some(), open),
            Step::NoBox { words } => match self.model.writing_box(self.now) {
                WritingBox::Reading => same(&String::new(), words),
                WritingBox::ReadOnly(said) => same(&said, &words.as_str()),
                other => Err(format!("the model has {other:?}")),
            },
            Step::ConfirmationShows(shown) => self.confirmation_shows(shown),
            Step::WaitingShows { decisions } => {
                let waiting = self.model.waiting().into_iter();
                let rows = waiting.map(|row| ShownWaiting {
                    question: row.question,
                    detail: row.detail,
                    caution: row.caution.unwrap_or_default(),
                    answerable: row.answerable,
                });
                same(&rows.collect(), decisions)
            }
            Step::QuestionsShow {
                decision,
                answered,
                rows,
            } => {
                let card = self.model.questions(decision).ok_or("it asks nothing")?;
                let fraction = format!("{}/{}", card.answered.done(), card.answered.total());
                same(&fraction, answered)?;
                let shown = card.rows.into_iter().map(|row| ShownQuestion {
                    text: row.text,
                    answer: row.answer,
                    says: row.says.to_string(),
                });
                same(&shown.collect(), rows)
            }
            Step::OutgoingShows { messages } => {
                let shown = self.model.outgoing().into_iter();
                let shown = shown.map(|message| ShownMessage {
                    text: message.text,
                    says: message.says,
                    sends_again: message.sends_again,
                });
                same(&shown.collect(), messages)
            }
            Step::ThreadStartsAt { entry } => {
                same(&self.model.starts_at().unwrap_or_default(), &entry.as_str())
            }
            Step::EntrySays { entry, lines } => {
                let thread = self.model.thread().ok_or("no thread shows")?;
                let entry = thread.entries.iter().find(|held| held.id == *entry);
                same(&entry_lines(&entry.ok_or("no row is it")?.body), lines)
            }
            Step::SessionSays {
                session,
                said,
                further_back,
            } => {
                let row = self.row_of(session)?;
                let shown = self.model.talk(&row, session).into_iter();
                same(&shown.map(shown_said).collect(), said)?;
                same(&self.model.goes_further_back(session), further_back)
            }
            Step::LiveLineSays {
                session,
                does,
                beat,
            } => {
                let line = self.model.live_line(session, self.now);
                let line = line.ok_or("the session said nothing")?;
                same(&(&line.does, &line.beat), &(does, beat))
            }
            Step::ChatShows { rows } => {
                let shown = self.model.side_chat().into_iter().map(shown_chat_row);
                same(&shown.collect(), rows)
            }
            Step::ChatBoxShows(shown) => {
                let ShownChatBox {
                    about,
                    text,
                    suggestions,
                    off,
                    can_ask,
                    cost,
                } = shown;
                let seen = self.model.chat_box();
                stated("about", seen.about.unwrap_or_default(), about.as_ref())?;
                stated("text", seen.text, text.as_ref())?;
                stated("suggestions", seen.suggestions, suggestions.as_ref())?;
                stated("off", seen.off.unwrap_or_default(), off.as_ref())?;
                stated("can_ask", seen.can_ask, can_ask.as_ref())?;
                let shown = seen.cost.map(|cost| ShownChatCost {
                    answered_by: cost.answered_by,
                    amount: cost.amount.unwrap_or_default(),
                    level: cost.level,
                });
                stated("cost", shown.unwrap_or_default(), cost.as_ref())
            }
            other => Err(format!("the driver does not run {other:?}")),
        }
    }

    fn header_shows(&self, shown: &ShownHeader) -> Outcome {
        let ShownHeader {
            title,
            standing,
            calm,
            menu,
            lines,
        } = shown;
        let seen = self
            .model
            .header(self.now, &TimeZone::UTC)
            .ok_or("no header shows")?;
        let items = seen.menu.iter().map(|item| item.label.to_string());
        stated("title", seen.title.clone(), title.as_ref())?;
        stated("standing", seen.says.clone(), standing.as_ref())?;
        stated("calm", seen.calm.clone(), calm.as_ref())?;
        stated("menu", items.collect(), menu.as_ref())?;
        stated("lines", texts(&seen.lines), lines.as_ref())
    }

    fn usage_card_shows(&self, shown: &ShownUsageCard) -> Outcome {
        let ShownUsageCard {
            meter,
            parts,
            models,
            plans,
            who_pays,
            raises_the_limit,
        } = shown;
        let seen = self.model.usage_card(self.now);
        let seen = seen.ok_or("the card is closed")?;
        if let Some(meter) = meter {
            meter_shows(&seen.meter, meter)?;
        }
        let named = seen.parts.iter();
        let named = named.map(|part| format!("{} {}", part.name.words(), part.says));
        stated("parts", named.collect(), parts.as_ref())?;
        let used = seen.models.into_iter().map(|model| ShownModelUse {
            provider: model.provider_name,
            model: model.model_name,
            used: model.used,
            in_progress: model.in_progress.unwrap_or_default(),
        });
        stated("models", used.collect(), models.as_ref())?;
        let windows = seen.plans.into_iter().map(|window| ShownPlan {
            provider: window.provider_name,
            name: window.name,
            used: window.used,
            level: window.level,
            resets_at: window.resets_at,
        });
        stated("plans", windows.collect(), plans.as_ref())?;
        let pays = seen.who_pays.unwrap_or_default().to_string();
        stated("who_pays", pays, who_pays.as_ref())?;
        let raises = seen.raises_the_limit;
        stated("raises_the_limit", raises, raises_the_limit.as_ref())
    }

    fn box_shows(&self, shown: &ShownBox) -> Outcome {
        let ShownBox {
            to,
            recipients,
            done,
            heading,
            leeway,
            leeway_options,
            details,
            unchecked_inputs,
            which,
            amount,
            amounts,
            chosen,
            new_limit,
            may_not_fit,
            notes,
            quote,
            text,
            placeholder,
            note,
            buttons,
            why_off,
            off,
            asks,
        } = shown;
        let seen = self.writing()?;
        let thread = self.model.thread().ok_or("no thread shows")?;
        let mut listed = thread.addressees.iter();
        let writes_to = listed.find(|listed| listed.to == seen.to);
        let writes_to = writes_to.map(|listed| listed.label.clone());
        stated("to", writes_to.unwrap_or_default(), to.as_ref())?;
        let shown = seen.recipients.iter().map(|to| to.label.clone());
        stated("recipients", shown.collect(), recipients.as_ref())?;
        let marked: Vec<_> = seen.recipients.iter().filter(|to| to.chosen).collect();
        same(&marked.iter().all(|marked| marked.to == seen.to), &true)?;
        same(&marked.len(), &seen.recipients.len().min(1))?;
        let asked = match seen.asks {
            Asks::Nothing => ShownAsks::Nothing,
            Asks::Decision => ShownAsks::Decision,
            Asks::Questions => ShownAsks::Questions,
            Asks::Failure => ShownAsks::Failure,
        };
        stated("asks", asked, asks.as_ref())?;
        stated("done", texts(&seen.done), done.as_ref())?;
        stated(
            "heading",
            seen.heading.unwrap_or_default(),
            heading.as_ref(),
        )?;
        let line = seen.leeway.as_ref().map(|field| field.line.to_string());
        stated("leeway", line.unwrap_or_default(), leeway.as_ref())?;
        let ways = seen.leeway.and_then(|field| field.options);
        let ways = ways.into_iter().flat_map(|options| options.rows);
        let ways = ways.map(|row| ShownLeeway {
            name: row.name,
            says: row.says,
            picked: row.picked,
            blocked: row.blocked,
        });
        stated("leeway_options", ways.collect(), leeway_options.as_ref())?;
        stated("details", texts(&seen.details), details.as_ref())?;
        let inputs = unchecked_inputs.as_ref();
        stated("unchecked_inputs", seen.unchecked_inputs, inputs)?;
        let which_words = seen.which.map(|(words, _)| words);
        stated("which", which_words.unwrap_or_default(), which.as_ref())?;
        let field = seen.amount.as_ref();
        let held = field.map(|field| field.text.clone());
        stated("amount", held.unwrap_or_default(), amount.as_ref())?;
        let (offered, taken) = field.map(shown_amounts).unwrap_or_default();
        stated("amounts", offered, amounts.as_ref())?;
        stated("chosen", taken, chosen.as_ref())?;
        let grants = shown_new_limit(field.and_then(|field| field.granted.as_ref()));
        stated("new_limit", grants, new_limit.as_ref())?;
        let fits = seen.may_not_fit.as_ref().map(shown_plan_fit);
        stated(
            "may_not_fit",
            fits.unwrap_or_default(),
            may_not_fit.as_ref(),
        )?;
        let kept = seen.notes.iter().map(|note| ShownNote {
            place: note.place.clone(),
            words: note.words.clone(),
            says: note.says(),
            editable: note.editable(),
        });
        stated("notes", kept.collect(), notes.as_ref())?;
        stated("quote", seen.quote.unwrap_or_default(), quote.as_ref())?;
        stated("text", seen.text, text.as_ref())?;
        stated("placeholder", seen.placeholder, placeholder.as_ref())?;
        stated("note", seen.note.unwrap_or_default(), note.as_ref())?;
        let offered = seen.buttons.into_iter().map(|button| ShownButton {
            label: button.label,
            to: button.to.map(|to| to.node().to_string()),
            main: button.main,
            recommended: button.recommended,
            off: button.off,
            model: button.model.map(|pill| pill.label),
        });
        stated("buttons", offered.collect(), buttons.as_ref())?;
        stated("why_off", seen.why_off, why_off.as_ref())?;
        let why = seen.off.map(|line| line.text);
        stated("off", why.unwrap_or_default(), off.as_ref())
    }

    fn confirmation_shows(&self, shown: &ShownConfirmation) -> Outcome {
        let ShownConfirmation {
            title,
            lines,
            unchecked_inputs,
            answers,
            notes,
            unopened,
            accepted,
            new_limit,
            limit,
            signs,
            confirm,
            blocked,
            reads_again,
            refused,
        } = shown;
        let seen = self.confirmation()?;
        stated("title", seen.title, title.as_ref())?;
        stated("lines", texts(&seen.lines), lines.as_ref())?;
        let inputs = unchecked_inputs.as_ref();
        stated("unchecked_inputs", seen.unchecked_inputs, inputs)?;
        stated("answers", texts(&seen.answers), answers.as_ref())?;
        let going = seen.notes.into_iter().map(|note| ShownGoing {
            place: note.place,
            words: note.words,
            goes: note.goes.text,
            warning: note.warning.map(str::to_string),
        });
        stated("notes", going.collect(), notes.as_ref())?;
        let left = seen.acknowledge.iter().flat_map(|ask| &ask.places);
        let left = left.map(|place| place.label.clone()).collect();
        stated("unopened", left, unopened.as_ref())?;
        let taken = seen.acknowledge.is_some_and(|ask| ask.accepted);
        stated("accepted", taken, accepted.as_ref())?;
        let grants = shown_new_limit(seen.granted.as_ref());
        stated("new_limit", grants, new_limit.as_ref())?;
        let form = seen.limit.map(|form| {
            let caps = limit.as_ref().and_then(|limit| limit.caps.as_ref());
            let named = form.caps.iter().map(|(_, name)| (*name).to_string());
            let (amounts, chosen) = shown_amounts(&form.amount);
            ShownLimit {
                cap: form.cap,
                caps: caps.map(|_| named.collect()),
                amounts,
                chosen,
                new_limit: shown_new_limit(form.amount.granted.as_ref()),
                amount: form.amount.text,
                placeholder: form.placeholder.to_string(),
                nodes: form.nodes,
            }
        });
        stated("limit", form.as_ref(), limit.as_ref().map(Some).as_ref())?;
        stated("signs", seen.signs, signs.as_ref())?;
        stated("confirm", seen.confirm, confirm.as_ref())?;
        stated(
            "blocked",
            seen.blocked.unwrap_or_default(),
            blocked.as_ref(),
        )?;
        stated("reads_again", seen.reads_again, reads_again.as_ref())?;
        stated(
            "refused",
            seen.refused.unwrap_or_default(),
            refused.as_ref(),
        )
    }

    /// The field of the amount that raises a limit, wherever it stands.
    fn amount_field(&self) -> Result<AmountField, String> {
        let field = match self.model.writing_box(self.now) {
            WritingBox::Writing(writing) => writing.amount,
            WritingBox::Confirming(confirmation) => confirmation.limit.map(|form| form.amount),
            WritingBox::Reading | WritingBox::ReadOnly(_) => None,
        };
        field.ok_or_else(|| "no amount is asked".to_string())
    }

    fn writing(&self) -> Result<Writing, String> {
        match self.model.writing_box(self.now) {
            WritingBox::Writing(writing) => Ok(*writing),
            other => Err(format!("the model has {other:?}")),
        }
    }

    /// The sessions of the row that has `session`.
    fn row_of(&self, session: &SessionId) -> Result<Vec<SessionId>, String> {
        let thread = self.model.thread().ok_or("no thread shows")?;
        let mut rows = thread.entries.iter().filter_map(|entry| match &entry.body {
            ThreadEntryBody::Step { sessions, .. } => Some(sessions),
            _ => None,
        });
        let row = rows.find(|sessions| sessions.contains(session));
        row.cloned().ok_or_else(|| "no row has it".to_string())
    }

    fn note(&self, place: &str, words: &str) -> Result<KeptNote, String> {
        let notes = self.writing()?.notes;
        let mut on_it = notes
            .iter()
            .filter(|note| note.place == place && note.words == words);
        let note = on_it.next().cloned();
        note.ok_or_else(|| format!("the box has {notes:?}"))
    }

    fn confirmation(&self) -> Result<Confirmation, String> {
        match self.model.writing_box(self.now) {
            WritingBox::Confirming(confirmation) => Ok(*confirmation),
            other => Err(format!("the model has {other:?}")),
        }
    }

    fn message(
        &self,
        text: &str,
        offers: impl Fn(&OutgoingMessage) -> bool,
    ) -> Result<Ticket, String> {
        let shown = self.model.outgoing();
        let mut offered = shown.iter().filter(|message| offers(message));
        let found = offered.find(|message| message.text == text);
        found
            .map(|message| message.ticket)
            .ok_or_else(|| format!("the model has {shown:?}"))
    }

    fn exchange(&self, is: impl Fn(&ExchangeView) -> bool) -> Result<u64, String> {
        let rows = self.model.side_chat();
        let mut exchanges = rows.iter().filter_map(|row| match row {
            ChatRow::Exchange(exchange) => Some(exchange),
            ChatRow::Moment(_) => None,
        });
        exchanges
            .find(|exchange| is(exchange))
            .and_then(|exchange| exchange.id)
            .ok_or_else(|| format!("the side chat has {rows:?}"))
    }

    /// The oldest request no step took.
    fn taken(&mut self) -> Result<Call, String> {
        self.sent
            .pop_front()
            .ok_or_else(|| "the model sent nothing".to_string())
    }

    fn nothing_sent(&self) -> Outcome {
        same(&self.sent, &VecDeque::new())
    }
}

fn meter_shows(seen: &Meter, shown: &ShownMeter) -> Outcome {
    let ShownMeter {
        amount,
        level,
        aside,
        left,
        reader,
    } = shown;
    same(&(&seen.amount, seen.level), &(amount, *level))?;
    let said = |words: &Option<String>| words.clone().unwrap_or_default();
    stated("aside", said(&seen.aside), aside.as_ref())?;
    stated("left", said(&seen.left), left.as_ref())?;
    stated("reader", seen.reader.clone(), reader.as_ref())
}

/// The amounts to tap, and the one the field holds.
fn shown_amounts(field: &AmountField) -> (Vec<String>, String) {
    let amounts = field.choices.iter().map(|choice| choice.amount.clone());
    let chosen = field.choices.iter().find(|choice| choice.chosen);
    let chosen = chosen.map(|choice| choice.amount.clone());
    (amounts.collect(), chosen.unwrap_or_default())
}

fn shown_new_limit(granted: Option<&Granted>) -> ShownNewLimit {
    let shown = granted.map(|granted| ShownNewLimit {
        line: granted.line.clone(),
        amount: (granted.meter.as_ref()).map_or_else(String::new, |meter| meter.amount.clone()),
        was: granted.was,
    });
    shown.unwrap_or_default()
}

fn shown_plan_fit(fit: &PlanFit) -> ShownPlanFit {
    ShownPlanFit {
        title: fit.title.to_string(),
        line: fit.line.clone(),
        amount: fit.meter.amount.clone(),
        expected: fit.expected,
    }
}

/// The method of a call the driver answers by itself.
fn read_method(call: &Call) -> Option<&'static str> {
    match call {
        Call::ReadRun(_) => Some("run.get"),
        Call::ReadThread(_) => Some("run.thread"),
        Call::ReadVoice(_) => Some("run.voice"),
        Call::ReadDecision(_, params) if params.text.is_none() && params.notes.is_empty() => {
            Some("decision.get")
        }
        Call::ReadChat(params) if params.after.is_none() => Some("side_chat.get"),
        Call::ReadModels(_) => Some("provider.models"),
        Call::ReadProviders => Some("provider.status"),
        Call::ReadQuotas(_) => Some("provider.quotas"),
        _ => None,
    }
}

fn refusal(code: &str, fix: &str) -> ProtocolError {
    let code = if code == "not_found" {
        ErrorCode::NotFound
    } else {
        ErrorCode::Unavailable
    };
    ProtocolError::new(code, None, fix)
}

/// What a row says of the facts its entry carries, one line for each.
fn entry_lines(entry: &ThreadEntryBody) -> Vec<String> {
    match entry {
        ThreadEntryBody::Request { follows, .. } => {
            follows.as_ref().map(follows_say).unwrap_or_default()
        }
        ThreadEntryBody::Plan { card, .. } => {
            let says = card.says.as_ref().map(|says| format!(" · {says}"));
            vec![format!("{}{}", card.title, says.unwrap_or_default())]
        }
        ThreadEntryBody::Changes { files, .. } => vec![changes_say(files)],
        ThreadEntryBody::Checks {
            label,
            state,
            passed,
            failed,
            failures,
            ..
        } => {
            let mut lines = vec![checks_say(label, *state, *passed, *failed)];
            let failures = failures.iter();
            lines.extend(failures.map(|it| format!("{} {}", it.name, failure_says(it))));
            lines
        }
        ThreadEntryBody::Message { to, interrupts, .. } => vec![message_says(to, *interrupts)],
        ThreadEntryBody::Decision { state, .. } => decision_says(state).into_iter().collect(),
        ThreadEntryBody::Outcome { .. } => {
            let rows = outcome_rows(entry).into_iter();
            rows.map(|(name, value)| format!("{name} {value}"))
                .collect()
        }
        ThreadEntryBody::Step { why, .. } => why.iter().cloned().collect(),
        ThreadEntryBody::Fact { .. } | ThreadEntryBody::FollowedBy { .. } => Vec::new(),
    }
}

fn quoted(place: &ScriptPlace) -> Quoted {
    Quoted {
        part: place.part.clone(),
        passage: place.passage,
        document: place.document.clone(),
        removed: place.removed,
        words: place.words.clone(),
    }
}

const fn shown_along(along: Along) -> ShownAlong {
    match along {
        Along::Through => ShownAlong::Through,
        Along::Ends => ShownAlong::Ends,
        Along::GoesOn => ShownAlong::GoesOn,
    }
}

fn shown_said(line: TalkLine) -> ShownSaid {
    let (said, by, along) = match line {
        TalkLine::Relay(relay, along) => {
            return ShownSaid::Relay {
                models: relay.figure.names(),
                label: relay.figure.label().unwrap_or_default().to_string(),
                sentence: relay.sentence,
                choose: relay.list_of,
                along: shown_along(along),
            }
        }
        TalkLine::Said { said, by, along } => (said, by, along.map(shown_along)),
    };
    match said {
        Said::Prose { text, .. } => ShownSaid::Prose { text, by, along },
        Said::Output { text, .. } => ShownSaid::Output { text, along },
        Said::Tools(group) => ShownSaid::Tools {
            along,
            summary: (group.count())
                .map(|calls| calls.total_says(TOOLS))
                .unwrap_or_default(),
            folded: group.rests_folded(),
            calls: (group.calls.into_iter())
                .map(|call| ShownCall {
                    about: call.about,
                    status: call.status.word().to_string(),
                    took: call.took,
                })
                .collect(),
        },
    }
}

fn shown_chat_row(row: ChatRow) -> ShownChatRow {
    match row {
        ChatRow::Moment(words) => ShownChatRow::Moment { words },
        ChatRow::Exchange(it) => {
            let offers = [
                (it.stops, "Stop"),
                (it.asks_again, "Ask again"),
                (it.copies, "Copy"),
            ];
            let offers = offers.into_iter().filter(|(offered, _)| *offered);
            ShownChatRow::Exchange {
                question: it.question,
                about: it.about,
                reading: it.reading,
                answer: it.answer,
                by: it.by,
                draft: it.draft,
                used: it.used.map(str::to_string),
                problem: it.problem,
                offers: offers.map(|(_, label)| label.to_string()).collect(),
            }
        }
    }
}
