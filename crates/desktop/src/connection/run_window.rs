//! The calls the window of a run makes, and the way of each answer back to the run that asked.
//!
//! [`DaemonConnection`] observes the store, and [`DaemonConnection::attend_run_windows`] sends what
//! a window asks for after a change. An answer goes to the [`RunPlace`] it was asked for, never to
//! the run on screen: a person can go to another run, or daemon, while a call is in flight. A call
//! names the daemon generation it was made on, so no other daemon ever receives it.
//!
//! An answer can turn the box into another one, and with it the control a person is pressing. So
//! answers, live frames and pushed changes wait while a control of the window is held down, see
//! [`DaemonConnection::press_run_window`].
//!
//! A refusal from before the link dropped says nothing about the run and is let go. What the
//! daemon did answer still lands.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use gpui::Context;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use yunta_domain::id::{RunId, Timestamp};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    AckResult, DecisionGetParams, DecisionMarkOpenedParams, DecisionResolveResult, Method,
    ProviderModelsParams, RunChangesParams, RunDeleteResult, RunEventsParams, RunGrantResult,
    RunIdParams, RunPlanParams, RunResumeResult, RunStartResult, SideChatGetParams,
};
use yunta_protocol::usage::ProviderQuotasView;
use yunta_protocol::views::{
    GrantProposalView, ProviderModelsView, ProviderStatusView, RunView, VoiceMessage,
};
use yunta_render::new_run;
use yunta_render::run_window::{Action, Call, Focus, Opens, Reaction, RunWindow};

use super::{DaemonConnection, WindowOrigin};
use crate::preview;
use crate::run_window::{
    Evidence, EvidenceRead, Goal, Pointed, RecordSection, RunPlace, RunScreen,
};
use crate::workspace::FactorySection;

/// The clock the header and the box read moves once a second, as a person reads one.
const TICK: Duration = Duration::from_secs(1);

/// A place nobody recorded as opened is told to the daemon again after each of these: long enough
/// for a daemon that restarts to answer the second or the third time.
const MARK_AGAIN: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];

/// What the daemon did not hear yet, or the window did not take yet.
#[derive(Default)]
pub(super) struct RunCalls {
    kept_back: Vec<KeptBack>,
    /// The places the daemon still has to be told were opened, after every try failed.
    unmarked: Vec<(RunPlace, DecisionMarkOpenedParams)>,
    chat_waits: std::collections::BTreeMap<RunPlace, gpui::Task<()>>,
    /// Moves the clock while a window is on show.
    clock: Option<gpui::Task<()>>,
}

/// A call in flight. It ends when nobody waits for its answer any more, as the read that waits for
/// the side chat to say more does when the pane closes.
struct EndsWithItsReader(tokio::task::AbortHandle);

impl Drop for EndsWithItsReader {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Something that changes a window, to happen once nothing is held down.
type KeptBack = Box<dyn FnOnce(&mut DaemonConnection, &mut Context<DaemonConnection>)>;

impl DaemonConnection {
    pub(super) fn attend_run_windows(&mut self, cx: &mut Context<Self>) {
        if self.run_pressed && self.store.read(cx).shows_a_run() {
            return;
        }
        let attended = self.store.update(cx, |s, _| s.attend_run_windows());
        let mut told = false;
        for window in attended {
            told |= !window.reactions.is_empty();
            for reaction in window.reactions {
                self.follow_run_window(&window.place, reaction, Goal::Answered, cx);
            }
            if let Some(read) = window.read {
                self.read_evidence(&window.place, read, cx);
            }
            if window.catches_up {
                self.catch_up_with(window.place, cx);
            }
        }
        self.keep_the_clock(cx);
        if told {
            self.store.update(cx, |_, cx| cx.notify());
        }
    }

    fn keep_the_clock(&mut self, cx: &mut Context<Self>) {
        if !self.store.read(cx).shows_a_run() {
            self.run_calls.clock = None;
            return;
        }
        if self.run_calls.clock.is_some() {
            return;
        }
        self.run_calls.clock = Some(cx.spawn(async move |conn, cx| loop {
            cx.background_executor().timer(TICK).await;
            let alive = conn.update(cx, |conn, cx| {
                conn.when_let_go(cx, |conn, cx| {
                    let ticked = conn.store.update(cx, |s, cx| {
                        cx.notify();
                        s.tick_run_windows()
                    });
                    conn.follow_all(ticked, cx);
                });
            });
            if alive.is_err() {
                return;
            }
        }));
    }

    /// Follows what came by itself: an answer, a frame or the time.
    fn follow_all(&mut self, all: Vec<(RunPlace, Vec<Reaction>)>, cx: &mut Context<Self>) {
        for (place, reactions) in all {
            for reaction in reactions {
                self.follow_run_window(&place, reaction, Goal::Answered, cx);
            }
        }
    }

    fn follow_the_person(
        &mut self,
        place: &RunPlace,
        reactions: Vec<Reaction>,
        cx: &mut Context<Self>,
    ) {
        for reaction in reactions {
            self.follow_run_window(place, reaction, Goal::Asked, cx);
        }
    }

    // What a person does.

    pub fn act_on_run(&mut self, run: &RunId, action: Action, cx: &mut Context<Self>) {
        if self.is_switching() {
            return;
        }
        let place = self.store.read(cx).run_place(run);
        let reactions = self.store.update(cx, |s, cx| {
            cx.notify();
            s.act_on_run(run, action)
        });
        self.follow_the_person(&place, reactions, cx);
    }

    pub fn turn_run_row(&mut self, run: &RunId, row: &str, open: bool, cx: &mut Context<Self>) {
        let place = self.store.read(cx).run_place(run);
        let reactions = self.store.update(cx, |s, cx| {
            cx.notify();
            s.turn_run_row(run, row, open)
        });
        self.follow_the_person(&place, reactions, cx);
    }

    /// Opens whatever keeps the row `row` of the thread out of sight.
    pub fn bring_run_row(&mut self, run: &RunId, row: &str, cx: &mut Context<Self>) {
        let place = self.store.read(cx).run_place(run);
        let reactions = self.store.update(cx, |s, cx| {
            cx.notify();
            s.bring_run_row(run, row)
        });
        self.follow_the_person(&place, reactions, cx);
    }

    pub fn show_run_evidence(
        &mut self,
        run: &RunId,
        evidence: Option<Evidence>,
        at: Option<Pointed>,
        cx: &mut Context<Self>,
    ) {
        let place = self.store.read(cx).run_place(run);
        let opens = evidence.is_some();
        let reactions = self.store.update(cx, |s, cx| {
            cx.notify();
            let reactions = s.show_run_evidence(run, evidence, at);
            if opens {
                s.send_to(&place, Goal::Evidence);
            }
            reactions
        });
        self.follow_the_person(&place, reactions, cx);
    }

    pub fn point_in_run(&mut self, run: &RunId, at: Option<Pointed>, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.point_in_run(run, at);
            cx.notify();
        });
    }

    pub fn read_run_evidence_again(&mut self, run: &RunId, cx: &mut Context<Self>) {
        let place = self.store.read(cx).run_place(run);
        self.store.update(cx, |s, cx| {
            if let Some(screen) = s.run_screen_at(&place) {
                screen.shelf.retry();
            }
            cx.notify();
        });
    }

    pub fn read_earlier_events(&mut self, run: &RunId, cx: &mut Context<Self>) {
        let place = self.store.read(cx).run_place(run);
        let read = self.store.update(cx, |s, _| {
            let screen = s.run_screen_at(&place)?;
            screen.earlier_events()
        });
        if let Some(read) = read {
            self.read_evidence(&place, read, cx);
        }
    }

    pub fn open_run(
        &mut self,
        run: &RunId,
        decision: Option<&yunta_domain::id::DecisionId>,
        place: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.store.update(cx, |s, cx| {
            s.open_run_at(run, decision, place);
            cx.notify();
        });
        self.sync_active_session_data(cx);
    }

    /// Reads again the runs `origin` shows. A window calls it when it comes back to the front:
    /// what a decision offers can change while it waits (a person edits the configuration
    /// `rebind` applies in another window) and no event says so.
    pub fn read_shown_runs_again(&mut self, origin: WindowOrigin, cx: &mut Context<Self>) {
        for run in self.store.read(cx).runs_shown_in(origin) {
            self.act_on_run(&run, Action::Open, cx);
        }
    }

    pub fn press_run_window(&mut self, pressed: bool, cx: &mut Context<Self>) {
        let was = std::mem::replace(&mut self.run_pressed, pressed);
        if !was || pressed {
            return;
        }
        for change in std::mem::take(&mut self.run_calls.kept_back) {
            change(self, cx);
        }
        self.attend_run_windows(cx);
    }

    fn when_let_go(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        if self.run_pressed && self.store.read(cx).shows_a_run() {
            self.run_calls.kept_back.push(Box::new(change));
        } else {
            self.run_pressed = false;
            change(self, cx);
        }
    }

    // What the daemon says by itself.

    pub(super) fn heard_in_run(&mut self, run: RunId, frame: VoiceMessage, cx: &mut Context<Self>) {
        self.when_let_go(cx, move |conn, cx| {
            let place = conn.store.read(cx).run_place(&run);
            let reactions = conn.store.update(cx, |s, cx| {
                cx.notify();
                s.heard_in_run(&run, frame)
            });
            conn.follow_all(vec![(place, reactions)], cx);
        });
    }

    pub(super) fn run_windows_lagged(&mut self, cx: &mut Context<Self>) {
        let lagged = self.store.update(cx, |s, _| s.run_windows_lagged());
        self.follow_all(lagged, cx);
    }

    // Between the model and the daemon.

    /// The daemon answers again. What the run did meanwhile comes first, so nobody signs what is
    /// no longer there.
    fn catch_up_with(&mut self, place: RunPlace, cx: &mut Context<Self>) {
        let params = RunIdParams {
            run_id: place.run.clone(),
        };
        self.ask_for_run(
            &place,
            Method::RunGet,
            params,
            cx,
            move |conn, place, answer: Result<RunView, _>, cx| {
                // Everything is read again once the window is online, and that says what is wrong.
                if let Ok(run) = answer {
                    conn.run_moved(place, &run, cx);
                }
                let reactions = (conn.store).update(cx, |s, cx| {
                    cx.notify();
                    s.run_window_caught_up(place)
                });
                conn.follow_all(vec![(place.clone(), reactions)], cx);
                conn.tell_what_was_opened(place, cx);
            },
        );
    }

    /// Sends what a window asks for. `goes` says who moves the focus.
    fn follow_run_window(
        &mut self,
        place: &RunPlace,
        reaction: Reaction,
        goes: fn(Focus) -> Goal,
        cx: &mut Context<Self>,
    ) {
        let Reaction {
            send,
            focus,
            to_the_end,
            open,
        } = reaction;
        for call in send {
            self.send_for_run(place, call, cx);
        }
        if to_the_end {
            self.store.update(cx, |s, cx| {
                s.send_to_the_end(place);
                cx.notify();
            });
        }
        if let Some(focus) = focus {
            self.store.update(cx, |s, cx| {
                s.send_to(place, goes(focus));
                cx.notify();
            });
        }
        let chat_open = (self.store.update(cx, |s, _| {
            let screen = s.run_screen_at(place)?;
            Some(screen.window.side_chat_is_open())
        }))
        .unwrap_or(false);
        if !chat_open {
            self.run_calls.chat_waits.remove(place);
        }
        if let Some(opens) = open {
            self.open_for_run(place, opens, cx);
        }
    }

    fn open_for_run(&mut self, place: &RunPlace, opens: Opens, cx: &mut Context<Self>) {
        if self.store.read(cx).active_daemon.id != place.daemon {
            return;
        }
        match opens {
            Opens::Run { run, warnings } => {
                self.store.update(cx, |s, cx| {
                    s.run_began_with(s.run_place(&run), &warnings);
                    s.show_run_after(&place.run, &run);
                    cx.notify();
                });
                self.sync_active_session_data(cx);
            }
            Opens::NewRun { follows, request } => {
                self.correct_run(Some(follows), cx);
                let write = new_run::Action::Type {
                    field: new_run::Field::Text,
                    text: request,
                };
                self.act_on_new_run(write, cx);
            }
            Opens::Runs => self.open_section(FactorySection::Runs, cx),
            Opens::Usage => {
                let usage = Evidence::Record(RecordSection::Usage);
                self.show_run_evidence(&place.run, Some(usage), None, cx);
            }
        }
    }

    fn tell_run(
        &mut self,
        place: &RunPlace,
        cx: &mut Context<Self>,
        tell: impl FnOnce(&mut RunWindow, Timestamp) -> Reaction,
    ) {
        self.tell_run_screen(place, cx, |screen, now| {
            screen.answer(now, |window| tell(window, now))
        });
    }

    /// The same, for what the rules of the window alone cannot take.
    fn tell_run_screen(
        &mut self,
        place: &RunPlace,
        cx: &mut Context<Self>,
        tell: impl FnOnce(&mut RunScreen, Timestamp) -> Vec<Reaction>,
    ) {
        let reactions = self.store.update(cx, |s, cx| {
            let now = s.clock.now();
            let screen = s.run_screen_at(place)?;
            cx.notify();
            Some(tell(screen, now))
        });
        self.follow_all(vec![(place.clone(), reactions.unwrap_or_default())], cx);
    }

    /// The other parts of the app read the run from the store.
    fn run_moved(&mut self, place: &RunPlace, run: &RunView, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            if s.active_daemon.id == place.daemon {
                s.apply_run_update(run.clone());
                cx.notify();
            }
        });
    }

    fn send_for_run(&mut self, place: &RunPlace, call: Call, cx: &mut Context<Self>) {
        match call {
            Call::ReadRun(params) => self.ask_for_run(
                place,
                Method::RunGet,
                params,
                cx,
                |conn, place, answer: Result<RunView, _>, cx| match answer {
                    Ok(run) => {
                        conn.run_moved(place, &run, cx);
                        conn.tell_run(place, cx, |window, now| window.run_read(run, now));
                    }
                    Err(error) => conn.tell_run(place, cx, |window, _| window.run_unread(error)),
                },
            ),
            Call::Sync(params) => self.ask_for_run(
                place,
                Method::RunSync,
                params,
                cx,
                |conn, place, answer: Result<RunView, _>, cx| match answer {
                    Ok(run) => {
                        conn.run_moved(place, &run, cx);
                        conn.tell_run(place, cx, |window, now| window.run_read(run, now));
                    }
                    Err(error) => conn.tell_run(place, cx, |window, _| window.refused(error)),
                },
            ),
            Call::ReadThread(params) => self.ask_for_run(
                place,
                Method::RunThread,
                params,
                cx,
                |conn, place, answer, cx| {
                    conn.tell_run_screen(place, cx, |screen, now| match answer {
                        Ok(thread) => screen.thread_read(thread, now),
                        Err(error) => screen.answer(now, |window| window.thread_unread(error)),
                    });
                },
            ),
            Call::ReadDecision(ticket, params) => self.ask_for_run(
                place,
                Method::DecisionGet,
                params,
                cx,
                move |conn, place, answer, cx| {
                    conn.tell_run(place, cx, |window, now| match answer {
                        Ok(view) => window.decision_read(ticket, view, now),
                        Err(error) => window.decision_unread(ticket, error),
                    });
                },
            ),
            Call::ReadVoice(params) => {
                let asked = params.clone();
                self.ask_for_run(
                    place,
                    Method::RunVoice,
                    params,
                    cx,
                    move |conn, place, answer, cx| {
                        conn.tell_run_screen(place, cx, |screen, now| {
                            screen.hear_page(&asked.session_id, |window| match answer {
                                Ok(page) => window.voice_read(&asked, page, now),
                                Err(error) => window.voice_unread(&asked, error),
                            })
                        });
                    },
                );
            }
            Call::KeepNote(ticket, params) => self.ask_for_run(
                place,
                Method::DecisionNote,
                params,
                cx,
                move |conn, place, answer, cx| {
                    conn.tell_run(place, cx, |window, _| match answer {
                        Ok(view) => window.note_kept(ticket, view),
                        Err(error) => window.note_refused(ticket, &error),
                    });
                },
            ),
            Call::MarkOpened(params) => self.mark_opened_in_run(place, params, 0, cx),
            Call::Steer(ticket, params) => self.ask_for_run(
                place,
                Method::SessionSteer,
                params,
                cx,
                move |conn, place, answer: Result<Value, _>, cx| {
                    conn.tell_run(place, cx, |window, _| match answer {
                        Ok(_) => window.message_accepted(ticket),
                        Err(error) => window.message_refused(ticket, &error),
                    });
                },
            ),
            Call::Interrupt(params) => self.ask_for_run(
                place,
                Method::SessionInterrupt,
                params,
                cx,
                |conn, place, answer: Result<Value, _>, cx| {
                    conn.tell_run(place, cx, |window, _| match answer {
                        Ok(_) => window.interrupted(),
                        Err(error) => window.refused(error),
                    });
                },
            ),
            Call::Resolve(ticket, params) => self.ask_for_run(
                place,
                Method::DecisionResolve,
                params,
                cx,
                move |conn, place, answer: Result<DecisionResolveResult, _>, cx| match answer {
                    Ok(result) => {
                        conn.run_moved(place, &result.run, cx);
                        conn.tell_run(place, cx, |window, now| {
                            window.answered(ticket, result, now)
                        });
                    }
                    Err(error) => {
                        conn.tell_run(place, cx, |window, _| window.answer_refused(ticket, error));
                    }
                },
            ),
            Call::Grant(params) => self.ask_for_run(
                place,
                Method::RunGrant,
                params,
                cx,
                |conn, place, answer: Result<RunGrantResult, _>, cx| match answer {
                    Ok(result) => {
                        conn.run_moved(place, &result.run, cx);
                        conn.tell_run(place, cx, |window, now| window.granted(result, now));
                    }
                    Err(error) => conn.tell_run(place, cx, |window, _| window.refused(error)),
                },
            ),
            Call::Stop(params) => self.act_on_the_run(place, Method::RunStop, params, cx),
            Call::Close(params) => self.act_on_the_run(place, Method::RunClose, params, cx),
            Call::Resume(params) => self.ask_for_run(
                place,
                Method::RunResume,
                params,
                cx,
                |conn, place, answer: Result<RunResumeResult, _>, cx| match answer {
                    Ok(result) => {
                        conn.run_moved(place, &result.run, cx);
                        conn.tell_run(place, cx, |window, now| window.resumed(result, now));
                    }
                    Err(error) => conn.tell_run(place, cx, |window, _| window.refused(error)),
                },
            ),
            Call::Delete(params) => self.ask_for_run(
                place,
                Method::RunDelete,
                params,
                cx,
                |conn, place, answer: Result<RunDeleteResult, _>, cx| match answer {
                    Ok(_) => {
                        conn.tell_run(place, cx, |window, _| window.deleted());
                        conn.forget_deleted_run(place, cx);
                    }
                    Err(error) => conn.tell_run(place, cx, |window, _| window.refused(error)),
                },
            ),
            Call::Start(params) => self.ask_for_run(
                place,
                Method::RunStart,
                *params,
                cx,
                |conn, place, answer: Result<RunStartResult, _>, cx| match answer {
                    Ok(started) => {
                        conn.run_moved(place, &started.run, cx);
                        conn.tell_run(place, cx, |window, _| window.started(started));
                    }
                    Err(error) => conn.tell_run(place, cx, |window, _| window.refused(error)),
                },
            ),
            Call::ReadModels(refresh) => self.ask_for_run(
                place,
                Method::ProviderModels,
                ProviderModelsParams { refresh },
                cx,
                move |conn, place, answer: Result<Vec<ProviderModelsView>, _>, cx| {
                    conn.tell_run(place, cx, |window, _| match answer {
                        Ok(lists) => window.models_read(refresh, &lists),
                        Err(_) => window.models_unread(refresh),
                    });
                },
            ),
            Call::ReadProviders => self.ask_for_run(
                place,
                Method::ProviderStatus,
                json!({}),
                cx,
                |conn, place, answer: Result<Vec<ProviderStatusView>, _>, cx| {
                    // Without an answer nobody knows what stops a provider, and none is held back.
                    if let Ok(providers) = answer {
                        conn.tell_run(place, cx, |window, _| window.providers_read(&providers));
                    }
                },
            ),
            Call::ReadQuotas(params) => {
                let refresh = params.refresh;
                self.ask_for_run(
                    place,
                    Method::ProviderQuotas,
                    params,
                    cx,
                    move |conn, place, answer: Result<ProviderQuotasView, _>, cx| {
                        conn.tell_run(place, cx, |window, _| match answer {
                            Ok(quotas) => window.quotas_read(refresh, quotas),
                            Err(_) => {
                                window.quotas_unread();
                                Reaction::default()
                            }
                        });
                    },
                );
            }
            Call::PreviewGrant(ticket, params) => self.ask_for_run(
                place,
                Method::RunGrantPreview,
                params,
                cx,
                move |conn, place, answer: Result<GrantProposalView, _>, cx| {
                    conn.tell_run(place, cx, |window, now| {
                        match answer {
                            Ok(grant) => window.grant_previewed(ticket, grant, now),
                            Err(error) => window.grant_unpreviewed(ticket, &error),
                        }
                        Reaction::default()
                    });
                },
            ),
            Call::ReadChat(params) => self.read_side_chat(place, params, cx),
            Call::Ask(params) => self.ask_for_run(
                place,
                Method::SideChatAsk,
                params,
                cx,
                |conn, place, answer, cx| {
                    conn.tell_run(place, cx, |window, _| match answer {
                        Ok(chat) => window.question_taken(chat),
                        Err(error) => window.question_refused(error),
                    });
                },
            ),
            Call::StopChat(params) => self.ask_for_run(
                place,
                Method::SideChatStop,
                params,
                cx,
                |conn, place, answer, cx| {
                    conn.tell_run(place, cx, |window, _| match answer {
                        Ok(chat) => window.chat_read(chat),
                        Err(error) => window.chat_unread(error),
                    });
                },
            ),
        }
    }

    fn act_on_the_run<P: Serialize>(
        &mut self,
        place: &RunPlace,
        method: Method,
        params: P,
        cx: &mut Context<Self>,
    ) {
        self.ask_for_run(
            place,
            method,
            params,
            cx,
            |conn, place, answer: Result<RunView, _>, cx| match answer {
                Ok(run) => {
                    conn.run_moved(place, &run, cx);
                    conn.tell_run(place, cx, |window, now| window.run_acted(run, now));
                }
                Err(error) => conn.tell_run(place, cx, |window, _| window.refused(error)),
            },
        );
    }

    fn forget_deleted_run(&mut self, place: &RunPlace, cx: &mut Context<Self>) {
        let closed = self.store.update(cx, |s, cx| {
            if s.active_daemon.id != place.daemon {
                return Vec::new();
            }
            cx.notify();
            s.apply_run_deleted(&place.run)
        });
        cx.defer(move |cx| {
            for handle in closed {
                // best-effort: torn-off window may already have closed.
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
        });
    }

    /// Tells the daemon a place was opened, and takes back every place this person opened. Told
    /// again `MARK_AGAIN` later when it could not be told, then once the link is back.
    fn mark_opened_in_run(
        &mut self,
        place: &RunPlace,
        params: DecisionMarkOpenedParams,
        tries: usize,
        cx: &mut Context<Self>,
    ) {
        let told = params.clone();
        self.ask_for_run(
            place,
            Method::DecisionMarkOpened,
            params,
            cx,
            move |conn, place, answer: Result<AckResult, ProtocolError>, cx| match answer {
                Ok(ack) => {
                    conn.tell_run(place, cx, |window, _| {
                        window.opened_places(&told.decision_id, ack.opened_places());
                        Reaction::default()
                    });
                }
                Err(error) if error.code == ErrorCode::Unavailable => {
                    let Some(wait) = MARK_AGAIN.get(tries).copied() else {
                        conn.run_calls.unmarked.push((place.clone(), told));
                        return;
                    };
                    let place = place.clone();
                    cx.spawn(async move |conn, cx| {
                        cx.background_executor().timer(wait).await;
                        // best-effort: the connection lives as long as the app.
                        let _ = conn.update(cx, |conn, cx| {
                            conn.mark_opened_in_run(&place, told, tries + 1, cx);
                        });
                    })
                    .detach();
                }
                // The daemon says the place is of no decision that is open: nobody waits for it.
                Err(_) => {}
            },
        );
    }

    fn tell_what_was_opened(&mut self, place: &RunPlace, cx: &mut Context<Self>) {
        let unmarked = std::mem::take(&mut self.run_calls.unmarked);
        for (at, params) in unmarked {
            if at == *place {
                self.mark_opened_in_run(&at, params, 0, cx);
            } else {
                self.run_calls.unmarked.push((at, params));
            }
        }
    }

    /// A read that waits for more ends when the pane closes.
    fn read_side_chat(
        &mut self,
        place: &RunPlace,
        params: SideChatGetParams,
        cx: &mut Context<Self>,
    ) {
        let waits = params.after.is_some();
        let read = self.ask_run(
            place,
            Method::SideChatGet,
            params,
            cx,
            |conn, place, answer, cx| {
                conn.tell_run(place, cx, |window, _| match answer {
                    Ok(chat) => window.chat_read(chat),
                    Err(error) => window.chat_unread(error),
                });
            },
        );
        if waits {
            self.run_calls.chat_waits.insert(place.clone(), read);
        } else {
            read.detach();
        }
    }

    fn read_evidence(&mut self, place: &RunPlace, read: EvidenceRead, cx: &mut Context<Self>) {
        let run_id = place.run.clone();
        match read {
            EvidenceRead::Plan(document) => {
                let params = RunPlanParams {
                    run_id,
                    document: document.clone(),
                };
                let method = Method::RunPlan;
                self.ask_for_run(place, method, params, cx, |conn, place, answer, cx| {
                    conn.shelve(place, cx, |shelf| {
                        shelf.plans.entry(document).or_default().arrived(answer);
                    });
                });
            }
            EvidenceRead::File(path) => {
                let params = RunChangesParams {
                    run_id,
                    path: Some(path.clone()),
                };
                let method = Method::RunChanges;
                self.ask_for_run(place, method, params, cx, |conn, place, answer, cx| {
                    conn.shelve(place, cx, |shelf| {
                        shelf.files.entry(path).or_default().arrived(answer);
                    });
                });
            }
            EvidenceRead::Decision(decision_id) => {
                let params = DecisionGetParams {
                    run_id,
                    decision_id: decision_id.clone(),
                    text: None,
                    notes: Vec::new(),
                };
                let method = Method::DecisionGet;
                self.ask_for_run(place, method, params, cx, |conn, place, answer, cx| {
                    conn.shelve(place, cx, |shelf| {
                        let paper = shelf.decisions.entry(decision_id).or_default();
                        paper.arrived(answer);
                    });
                });
            }
            EvidenceRead::Receipt => {
                let params = RunIdParams { run_id };
                let method = Method::RunReceipt;
                self.ask_for_run(place, method, params, cx, |conn, place, answer, cx| {
                    conn.shelve(place, cx, |shelf| shelf.receipt.arrived(answer));
                });
            }
            EvidenceRead::Events { after, limit } => {
                let params = RunEventsParams {
                    run_id,
                    cursor: Some(after.to_string()),
                    limit,
                };
                let method = Method::RunEvents;
                self.ask_for_run(place, method, params, cx, |conn, place, answer, cx| {
                    conn.shelve(place, cx, |shelf| shelf.events.arrived(answer));
                });
            }
        }
    }

    fn shelve(
        &mut self,
        place: &RunPlace,
        cx: &mut Context<Self>,
        put: impl FnOnce(&mut crate::run_window::Shelf),
    ) {
        self.store.update(cx, |s, cx| {
            if let Some(screen) = s.run_screen_at(place) {
                put(&mut screen.shelf);
                screen.changed();
                cx.notify();
            }
        });
    }

    fn ask_for_run<T: DeserializeOwned + Send + 'static, P: Serialize>(
        &mut self,
        place: &RunPlace,
        method: Method,
        params: P,
        cx: &mut Context<Self>,
        answered: impl FnOnce(&mut Self, &RunPlace, Result<T, ProtocolError>, &mut Context<Self>)
            + 'static,
    ) {
        self.ask_run(place, method, params, cx, answered).detach();
    }

    fn ask_run<T: DeserializeOwned + Send + 'static, P: Serialize>(
        &mut self,
        place: &RunPlace,
        method: Method,
        params: P,
        cx: &mut Context<Self>,
        answered: impl FnOnce(&mut Self, &RunPlace, Result<T, ProtocolError>, &mut Context<Self>)
            + 'static,
    ) -> gpui::Task<()> {
        let answer = self.run_call::<T>(place, method, json!(params), cx);
        let drops = self.link_drops(place, cx);
        let place = place.clone();
        cx.spawn(async move |conn, cx| {
            let answer = answer.await;
            // best-effort: the connection lives as long as the app.
            let _ = conn.update(cx, |conn, cx| {
                conn.when_let_go(cx, move |conn, cx| {
                    if answer.is_err() && drops != conn.link_drops(&place, cx) {
                        return;
                    }
                    answered(conn, &place, answer, cx);
                });
            });
        })
    }

    fn link_drops(&self, place: &RunPlace, cx: &mut Context<Self>) -> u64 {
        self.store.update(cx, |s, _| {
            s.run_screen_at(place)
                .map_or(0, |screen| screen.link_drops())
        })
    }

    fn run_call<T: DeserializeOwned + Send + 'static>(
        &self,
        place: &RunPlace,
        method: Method,
        params: Value,
        cx: &mut Context<Self>,
    ) -> impl Future<Output = Result<T, ProtocolError>> + use<T> {
        let store = self.store.read(cx);
        let known = if store.active_daemon.id != place.daemon {
            Some(Err(super::daemon_switched_err("before the call")))
        } else if store.active_daemon.is_preview {
            Some(preview::run_window::answer(store, method, &params))
        } else {
            None
        };
        let transport = Arc::clone(&self.transport);
        let generation = transport.current_generation();
        let runtime = self.runtime.clone();
        async move {
            let value = match known {
                Some(answer) => answer?,
                None => {
                    let call = runtime.spawn(async move {
                        (transport.invoke_for_generation(generation, method, params)).await
                    });
                    let _ends = EndsWithItsReader(call.abort_handle());
                    call.await.map_err(|error| {
                        let words = format!("{} task failed: {error}", method.name());
                        ProtocolError::new(ErrorCode::Internal, None, words)
                    })??
                }
            };
            serde_json::from_value::<T>(value).map_err(|error| {
                ProtocolError::new(ErrorCode::Internal, Some("decode"), error.to_string())
            })
        }
    }

    // What a list or the menu bar asks of a run.

    pub fn open_run_to_write(&mut self, run: &RunId, cx: &mut Context<Self>) {
        self.open_run(run, None, None, cx);
        self.attend_run_windows(cx);
        self.store.update(cx, |s, cx| {
            let place = s.run_place(run);
            s.send_to(&place, Goal::Asked(Focus::Text));
            cx.notify();
        });
    }

    /// Asks in the window of `run` before it does something to it: whoever stops, resumes or
    /// closes a run from a list reads what follows and confirms it there, like everywhere.
    pub fn ask_in_run(&mut self, run: &RunId, act: Action, cx: &mut Context<Self>) {
        self.open_run(run, None, None, cx);
        self.attend_run_windows(cx);
        let place = self.store.read(cx).run_place(run);
        let reactions = self.store.update(cx, |s, cx| {
            cx.notify();
            s.ask_in_run(run, act)
        });
        self.follow_the_person(&place, reactions, cx);
    }
}
