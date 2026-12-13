//! `RunMap`, `LiveSession`, and `DaemonStatus` screens and input handlers.

use surco_core::components::{Fields, Heading, Legend, Note as SurcoNote, Prose, Section};
use surco_core::{Doc, Leaving, Line, Posture, Region, Screen, Side, Step, Stroke, Tone, View};
use yunta_domain::id::RunnerName;
use yunta_protocol::methods::{
    DecisionGetParams, RunGrantParams, RunResumeParams, SessionMessageParams,
};

use super::{ScreenId, YuntaApp};
use crate::controls::{ActionBar, ActionButton};
use crate::intent::Effect;
use crate::workspace_views::render_checkpoint_recovery_banner;

/// Default weighted token cap increment emitted by `g` (grant) on the Run Map screen.
const DEFAULT_RUN_GRANT_TOKENS: u64 = 500_000;

/// Interactive state for the Live Session voice/steering screen (`v`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveSessionState {
    pub draft: String,
    pub typing: bool,
}

impl YuntaApp {
    fn selected_resume_runner(&self) -> Option<RunnerName> {
        let idx = self.resume_runner_index?;
        let provider = self.providers.get(idx)?;
        RunnerName::parse(&provider.id).ok()
    }

    pub(super) fn handle_run_map_key(&mut self, stroke: Stroke) -> Step<Effect> {
        match stroke {
            Stroke::Decline => {
                self.pending_open_run = None;
                self.pending_open_decision_run = None;
                self.screen = ScreenId::Runs;
                Step::handled()
            }
            Stroke::Char('q') => Step::leave(Leaving::Done),
            Stroke::Down | Stroke::Char('j') => {
                let len = self.selected_run_view().map_or(0, |r| r.route.nodes.len());
                if self.selected_node + 1 < len {
                    self.selected_node += 1;
                }
                Step::handled()
            }
            Stroke::Up | Stroke::Char('k') => {
                self.selected_node = self.selected_node.saturating_sub(1);
                Step::handled()
            }
            Stroke::Char('d') => {
                if self.plan_review.is_some() {
                    self.screen = ScreenId::PlanReview;
                    return Step::handled();
                }
                let target = self.selected_run_view().and_then(|run| {
                    run.decisions
                        .iter()
                        .find(|d| d.open)
                        .map(|d| (run.id.clone(), d.id.clone()))
                });
                if let Some((run_id, decision_id)) = target {
                    self.screen = ScreenId::PlanReview;
                    return Step::handled().with_effect(Effect::GetDecision(DecisionGetParams {
                        run_id,
                        decision_id,
                    }));
                }
                Step::handled()
            }
            Stroke::Char('v') => {
                self.screen = ScreenId::LiveSession;
                Step::handled()
            }
            Stroke::Char('o') => {
                if !self.providers.is_empty() {
                    let next = match self.resume_runner_index {
                        None => Some(0),
                        Some(i) if i + 1 < self.providers.len() => Some(i + 1),
                        Some(_) => None,
                    };
                    self.resume_runner_index = next;
                    let label = next
                        .and_then(|i| self.providers.get(i))
                        .map(|p| format!("Resume runner override: {}", p.id))
                        .unwrap_or_else(|| "Resume runner override: default".to_string());
                    self.notice = Some(label);
                }
                Step::handled()
            }
            Stroke::Char('u') => {
                if let Some(run) = self.selected_run_view() {
                    let run_id = run.id.clone();
                    let runner_override = self.selected_resume_runner();
                    return Step::handled().with_effect(Effect::ResumeRun(RunResumeParams {
                        run_id,
                        grant_tokens: None,
                        runner_override,
                        delegated_actor: None,
                    }));
                }
                Step::handled()
            }
            Stroke::Char('g') => {
                if let Some(run) = self.selected_run_view() {
                    return Step::handled().with_effect(Effect::GrantRun(RunGrantParams {
                        run_id: run.id.clone(),
                        cap: "tokens".into(),
                        amount: DEFAULT_RUN_GRANT_TOKENS,
                        delegated_actor: None,
                    }));
                }
                Step::handled()
            }
            Stroke::Char('y') => {
                if let Some(run) = self.selected_run_view() {
                    return Step::handled().with_effect(Effect::SyncRun {
                        run_id: run.id.clone(),
                    });
                }
                Step::handled()
            }
            Stroke::Char('c') => {
                if let Some(run) = self.selected_run_view() {
                    return Step::handled().with_effect(Effect::CloseRun {
                        run_id: run.id.clone(),
                    });
                }
                Step::handled()
            }
            Stroke::Char('x') => {
                if let Some(run) = self.selected_run_view() {
                    return Step::handled().with_effect(Effect::StopRun {
                        run_id: run.id.clone(),
                    });
                }
                Step::handled()
            }
            Stroke::Char('r') => {
                if let Some(run) = self.selected_run_view() {
                    return Step::handled().with_effect(Effect::GetRun {
                        run_id: run.id.clone(),
                    });
                }
                Step::handled()
            }
            _ => Step::ignored(),
        }
    }

    pub(super) fn handle_live_session_key(&mut self, stroke: Stroke) -> Step<Effect> {
        if self.live_session.typing {
            return match stroke {
                Stroke::Decline => {
                    self.live_session.typing = false;
                    Step::handled()
                }
                Stroke::Backspace => {
                    crate::text_edit::pop_last_grapheme(&mut self.live_session.draft);
                    Step::handled()
                }
                Stroke::Char(c) => {
                    self.live_session.draft.push(c);
                    Step::handled()
                }
                Stroke::Enter => {
                    self.live_session.typing = false;
                    let msg = self.live_session.draft.trim().to_string();
                    self.live_session.draft.clear();
                    if msg.is_empty() {
                        return Step::handled();
                    }
                    if let Some(run) = self.selected_run_view() {
                        return Step::handled().with_effect(Effect::SteerSession(
                            SessionMessageParams {
                                run_id: run.id.clone(),
                                session_id: None,
                                message: Some(msg),
                                delegated_actor: None,
                            },
                        ));
                    }
                    Step::handled()
                }
                _ => Step::ignored(),
            };
        }

        match stroke {
            Stroke::Decline => {
                self.screen = ScreenId::RunMap;
                Step::handled()
            }
            Stroke::Char('q') => Step::leave(Leaving::Done),
            Stroke::Char('m') => {
                self.live_session.typing = true;
                Step::handled()
            }
            Stroke::Char('!') => {
                if let Some(run) = self.selected_run_view() {
                    return Step::handled().with_effect(Effect::InterruptSession(
                        SessionMessageParams {
                            run_id: run.id.clone(),
                            session_id: None,
                            message: Some("interrupt".into()),
                            delegated_actor: None,
                        },
                    ));
                }
                Step::handled()
            }
            _ => Step::ignored(),
        }
    }

    pub(super) fn handle_daemon_status_key(&mut self, stroke: Stroke) -> Step<Effect> {
        match stroke {
            Stroke::Decline => {
                self.pending_open_run = None;
                self.pending_open_decision_run = None;
                self.screen = ScreenId::Runs;
                Step::handled()
            }
            Stroke::Char('q') => Step::leave(Leaving::Done),
            Stroke::Char('r') => Step::handled()
                .with_effect(Effect::GetDaemonStatus)
                .with_effect(Effect::GetProviderStatus),
            _ => Step::ignored(),
        }
    }

    pub(super) fn build_run_map_screen(&self, on: &View) -> Screen {
        let mut doc = match self.selected_run_view() {
            Some(run) => {
                let selected = (!run.route.nodes.is_empty())
                    .then(|| self.selected_node.min(run.route.nodes.len() - 1));
                let mut d = yunta_render::views::render_run_status_selected(run, selected);
                if let Some(runner) = self.selected_resume_runner() {
                    d = d.with(Fields::new().push_if("resume runner", runner.as_str()));
                }
                if let Some(rec) = &run.worker_recovery {
                    d.extend(render_checkpoint_recovery_banner(
                        run.id.as_str(),
                        &rec.lost_worker,
                        &rec.resumed_worker,
                        &rec.checkpoint_digest,
                        rec.interrupted_non_repeatable,
                    ));
                }
                if on.posture == Posture::Desktop && !run.trees.is_empty() {
                    let buttons: Vec<ActionButton> = run
                        .trees
                        .iter()
                        .enumerate()
                        .map(|(idx, tree)| {
                            ActionButton::new(
                                format!("desktop-tree-file-{idx}"),
                                format!("Open {}", tree.path),
                                Stroke::Enter,
                            )
                        })
                        .collect();
                    d = d.with(ActionBar::new(buttons));
                }
                if !on.beside {
                    if let Some(node) = selected.and_then(|i| run.route.nodes.get(i)) {
                        d.extend(yunta_render::views::render_run_node_status(run, node));
                    }
                }
                d
            }
            None => Doc::new().with(Prose::new("No run selected.")),
        };

        let mut screen = Screen::new(Region::new(std::mem::take(&mut doc)))
            .title("Yunta")
            .trail(["Runs", "Map"])
            .legend(
                Legend::new()
                    .arrows("node")
                    .key(Stroke::Char('d'), "decision")
                    .key(Stroke::Char('v'), "session")
                    .key(Stroke::Char('u'), "resume")
                    .key(Stroke::Char('o'), "runner")
                    .key(Stroke::Char('g'), "grant")
                    .key(Stroke::Char('y'), "sync")
                    .key(Stroke::Char('x'), "stop")
                    .key(Stroke::Char('c'), "close")
                    .key(Stroke::Char('r'), "refresh")
                    .key(Stroke::Decline, "back")
                    .key(Stroke::Char('q'), "quit"),
            );
        if on.beside {
            if let Some(run) = self.selected_run_view() {
                if let Some(node) = run.route.nodes.get(
                    self.selected_node
                        .min(run.route.nodes.len().saturating_sub(1)),
                ) {
                    let detail = yunta_render::views::render_run_node_status(run, node);
                    screen = screen.side(Side::right(Region::new(detail)));
                }
            }
        }
        screen
    }

    pub(super) fn build_live_session_screen(&self) -> Screen {
        let mut doc = Doc::new().with(Heading::new("Live session"));
        if self.voice.is_empty() {
            doc = doc.with(Prose::new("Waiting for session voice and tool activity."));
        } else {
            let mut sec = Section::new(Line::new().push(Tone::Strong, "Activity"));
            for msg in &self.voice {
                sec = sec.with(SurcoNote::new(format!(
                    "[{}] ({}) {}",
                    msg.kind,
                    msg.session_id.as_str(),
                    msg.text
                )));
            }
            doc = doc.with(sec);
        }
        let draft_view = if self.live_session.typing {
            format!("{}_", self.live_session.draft)
        } else {
            "(press m to send message)".to_string()
        };
        doc = doc.with(Fields::new().push_if("say", draft_view));

        let legend = if self.live_session.typing {
            Legend::new()
                .key(Stroke::Enter, "send")
                .key(Stroke::Decline, "cancel")
        } else {
            Legend::new()
                .key(Stroke::Char('m'), "message")
                .key(Stroke::Char('!'), "interrupt")
                .key(Stroke::Decline, "back")
                .key(Stroke::Char('q'), "quit")
        };

        Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Runs", "Map", "Session"])
            .legend(legend)
    }

    pub(super) fn build_daemon_status_screen(&self) -> Screen {
        let mut doc = match &self.daemon_status {
            Some(status) => yunta_render::views::render_daemon_status(status),
            None => Doc::new().with(Prose::new("Loading daemon status.")),
        };
        if !self.providers.is_empty() {
            doc.extend(yunta_render::views::render_provider_list(&self.providers));
        }
        Screen::new(Region::new(doc))
            .title("Yunta")
            .trail(["Daemon"])
            .legend(
                Legend::new()
                    .key(Stroke::Char('r'), "refresh")
                    .key(Stroke::Decline, "back")
                    .key(Stroke::Char('q'), "quit"),
            )
    }
}
