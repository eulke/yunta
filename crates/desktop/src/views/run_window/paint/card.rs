//! The rows of a card: a plan, what failed, what changed, how the run ended.

use gpui::{
    div, prelude::*, AnyElement, Context, Div, FontWeight, HighlightStyle, Hsla, Role,
    SharedString, Stateful, StyledText,
};
use yunta_domain::document::{Part, PlanChoice};
use yunta_domain::id::{DecisionId, Digest};
use yunta_domain::mark::{Mark, Marked};
use yunta_protocol::thread::{ChangedFile, TaskState, ThreadTask};
use yunta_protocol::views::FindingView;
use yunta_render::mark::task_word;
use yunta_render::run_window::evidence::short_commit;
use yunta_render::run_window::{
    moved_says, Action, QuestionControl, QuestionRow, WaitingDecision, ANSWER,
};

use super::{chevron, round_as_its_card, severity, OPENS_A_ROW, VISITED};
use crate::run_window::Evidence;
use crate::theme::{mono_font_family, DesktopTheme};
use crate::views::components::Icon;
use crate::views::picker::focus_ring;
use crate::views::run_window::fields::Field;
use crate::views::run_window::piece::{Does, Piece, Stands, Title};
use crate::views::run_window::roll::Row;
use crate::views::run_window::text::with_code;
use crate::views::run_window::RunWindowView;
use crate::views::signs::{self, sign};

/// The start of a row, where its number or its mark stands.
const SIGN_WIDTH: f32 = 18.;

pub(super) fn rule(
    key: &SharedString,
    words: &SharedString,
    beside: &SharedString,
    in_card: bool,
    t: &DesktopTheme,
) -> AnyElement {
    div()
        .id(key.clone())
        .role(Role::Heading)
        .aria_level(3)
        .aria_label(words.clone())
        .aria_description(beside.clone())
        .w_full()
        .flex()
        .items_baseline()
        .gap(t.scaled(8.))
        .pt(t.scaled(10.))
        .pb(t.scaled(8.))
        .when(in_card, |rule| {
            rule.px(t.scaled(14.))
                .border_t_1()
                .border_color(t.border_subtle())
        })
        .text_size(t.scaled(13.))
        .line_height(t.scaled(20.))
        .child(
            div()
                .min_w_0()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(t.ink_primary())
                .child(words.clone()),
        )
        .child(div().text_color(t.ink_muted()).child(beside.clone()))
        .into_any_element()
}

pub(super) fn severity_word(words: &SharedString, bad: bool, t: &DesktopTheme) -> Div {
    div()
        .flex_shrink_0()
        .text_size(t.scaled(12.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(if bad {
            t.tone_danger_fg()
        } else {
            t.ink_muted()
        })
        .child(words.clone())
}

/// `4 files · +36 −4`, with the lines that came and went in their colors.
fn counted(words: &SharedString, t: &DesktopTheme) -> StyledText {
    let mut marks = Vec::new();
    let mut at = 0;
    for word in words.split(' ') {
        let color = match word.chars().next() {
            Some('+') => Some(t.tone_success_fg()),
            Some('−') => Some(t.tone_danger_fg()),
            _ => None,
        };
        let count = word.trim_start_matches(['+', '−']);
        let is_a_count = !count.is_empty() && count.chars().all(|c| c.is_ascii_digit());
        if let Some(color) = color.filter(|_| is_a_count) {
            let style = HighlightStyle {
                color: Some(color),
                ..HighlightStyle::default()
            };
            marks.push((at..at + word.len(), style));
        }
        at += word.len() + 1;
    }
    StyledText::new(words.clone()).with_highlights(marks)
}

impl RunWindowView {
    pub(super) fn card_title(
        &mut self,
        row: &Row<Piece>,
        title: &Title,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let visits = title.visits.as_ref().map(|sign| {
            let id = SharedString::from(format!("{}/{VISITED}", row.key));
            let focus = self.handle(&id, cx);
            signs::visits(id, sign, Some(focus), t)
        });
        let beside = match &title.opens {
            Some(does) => {
                let id = format!("{}/0", row.key).into();
                self.link(&id, &title.beside, does, 13., t, cx)
                    .into_any_element()
            }
            None => div()
                .min_w_0()
                .text_size(t.scaled(13.))
                .text_color(t.ink_muted())
                .child(counted(&title.beside, t))
                .into_any_element(),
        };
        let beside = (!title.beside.is_empty()).then_some(beside);
        let stands = (title.stands.as_ref()).map(|stands| self.stands(&row.key, stands, t, cx));
        let heard = [&title.heard, &title.beside];
        let heard = heard.into_iter().find(|words| !words.is_empty()).cloned();
        let words = match title.stands {
            Some(Stands::Alone { .. }) => [stands, beside],
            Some(Stands::Filled { .. }) | None => [beside, stands],
        };
        let link = title.link.as_ref().map(|(label, does)| {
            let id = format!("{}/1", row.key).into();
            let link = self.link(&id, label, does, 13., t, cx);
            div().ml_auto().flex_shrink_0().child(link)
        });
        div()
            .w_full()
            .flex()
            .items_center()
            .gap(t.scaled(8.))
            .px(t.scaled(14.))
            .pt(t.scaled(11.))
            .pb(t.scaled(9.))
            .child(
                div()
                    .id(row.key.clone())
                    .role(Role::Heading)
                    .aria_level(2)
                    .aria_label(title.title.clone())
                    .aria_description(heard.unwrap_or_default())
                    .flex_shrink_0()
                    .max_w(gpui::relative(0.7))
                    .text_size(t.scaled(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.ink_primary())
                    .child(title.title.clone()),
            )
            .children(visits)
            .children(words.into_iter().flatten())
            .children(link)
            .into_any_element()
    }

    fn card_row(
        &mut self,
        row: &Row<Piece>,
        label: impl Into<SharedString>,
        does: &Does,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let pressed = self
            .control(&row.key, does.role(), label, does, t, cx)
            .w_full()
            .px(t.scaled(14.))
            .py(t.scaled(9.))
            .border_t_1()
            .border_color(t.border_subtle())
            .hover(|row| row.bg(t.control_highlight()));
        round_as_its_card(pressed, row.frame, t)
    }

    pub(super) fn task(
        &mut self,
        row: &Row<Piece>,
        document: &Digest,
        task: &ThreadTask,
        number: usize,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let mark = task.state.mark();
        let sign = match mark {
            // Its number is what it is called by until somebody works on it.
            Mark::NotStarted => div()
                .text_size(t.scaled(13.))
                .text_color(t.ink_muted())
                .child(SharedString::from(number.to_string()))
                .into_any_element(),
            mark => sign(mark, OPENS_A_ROW, t),
        };
        let run = self.screen(cx).and_then(|screen| screen.window.run());
        let state = run.map_or(task.state.word(), |run| task_word(run, task.state));
        let works = task.state == TaskState::Running;
        let who = task.by.clone().filter(|_| works);
        let at = task.commit.as_deref().map(short_commit).or(who);
        let change = task.change.as_deref().unwrap_or_default();
        // `changed` stands where the eye goes for what is new. The rest reads after it.
        let covers = if change == "changed" { "" } else { change };
        let is_new = at.is_none() && !change.is_empty();
        let beside = match at {
            Some(at) => at,
            None if is_new => "changed".to_string(),
            None => String::new(),
        };
        let says = [task.proof.words(), covers];
        let says: Vec<&str> = says.into_iter().filter(|part| !part.is_empty()).collect();
        let says = says.join(" · ");
        let paths = task.paths.join(", ");
        let said = [state, &*beside, &*paths, &*says];
        let said: Vec<&str> = said.into_iter().filter(|part| !part.is_empty()).collect();
        let shows = Does::Show(
            Evidence::Task {
                document: document.clone(),
                task: task.id.clone(),
            },
            None,
        );
        let here = self.is_on_show(&shows, cx);
        let beside_paths = if paths.is_empty() || says.is_empty() {
            says.clone()
        } else {
            format!("· {says}")
        };
        let paths = (!paths.is_empty()).then(|| {
            div()
                .font_family(mono_font_family())
                .text_size(t.scaled(12.))
                .child(SharedString::from(paths.clone()))
        });
        self.card_row(row, task.title.clone(), &shows, t, cx)
            .aria_description(said.join(", "))
            .when(here, |row| row.bg(t.control_selected()))
            .flex()
            .gap(t.scaled(10.))
            .child(
                div()
                    .flex_shrink_0()
                    .w(t.scaled(SIGN_WIDTH))
                    .h(t.scaled(21.))
                    .flex()
                    .items_center()
                    .child(sign),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(t.scaled(10.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(t.ink_primary())
                                    .child(SharedString::from(task.title.clone())),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(t.scaled(12.))
                                    .map(|beside| {
                                        if is_new {
                                            beside
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(t.tone_accent_fg())
                                        } else {
                                            beside.text_color(t.ink_muted())
                                        }
                                    })
                                    .child(SharedString::from(beside.clone())),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_baseline()
                            .gap_x(t.scaled(5.))
                            .mt(t.scaled(2.))
                            .text_size(t.scaled(12.5))
                            .line_height(t.scaled(18.))
                            .text_color(t.ink_muted())
                            .children(paths)
                            .child(SharedString::from(beside_paths)),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn choice(
        &mut self,
        row: &Row<Piece>,
        choice: &PlanChoice,
        open: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        // Its reason is all there is to read of it, so it counts as opened here too.
        let opens = Does::Unfold {
            row: row.key.clone(),
            open: !open,
            part: Part::Choice {
                id: choice.id.clone(),
            },
        };
        self.card_row(row, choice.choice.clone(), &opens, t, cx)
            .aria_description(choice.question.clone())
            .aria_expanded(open)
            .flex()
            .items_center()
            .gap(t.scaled(10.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(t.scaled(12.5))
                            .line_height(t.scaled(18.))
                            .text_color(t.ink_muted())
                            .child(SharedString::from(choice.question.clone())),
                    )
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(t.ink_primary())
                            .child(SharedString::from(choice.choice.clone())),
                    ),
            )
            .child(chevron(open, t))
            .into_any_element()
    }

    pub(super) fn rest(
        &mut self,
        row: &Row<Piece>,
        document: &Digest,
        says: &SharedString,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let document = document.clone();
        let shows = Does::Show(Evidence::Plan { document }, None);
        self.card_row(row, says.clone(), &shows, t, cx)
            .aria_description("The rest of the plan")
            .text_size(t.scaled(13.))
            .text_color(t.ink_muted())
            .child(says.clone())
            .into_any_element()
    }

    pub(super) fn file(
        &mut self,
        row: &Row<Piece>,
        file: &ChangedFile,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let path = file.path.clone();
        let shows = Does::Show(Evidence::File { path }, None);
        let here = self.is_on_show(&shows, cx);
        let counts: SharedString = format!("+{} −{}", file.added, file.removed).into();
        let before = file.previous_path.as_ref();
        let before = before.map(|before| moved_says(before));
        let said = [Some(counts.to_string()), before.clone()];
        let said: Vec<String> = said.into_iter().flatten().collect();
        self.card_row(row, file.path.clone(), &shows, t, cx)
            .aria_description(said.join(", "))
            .when(here, |row| row.bg(t.control_selected()))
            .flex()
            .items_baseline()
            .gap(t.scaled(10.))
            .child(
                div()
                    .self_start()
                    .flex_shrink_0()
                    .mt(t.scaled(2.))
                    .child(Icon::Changes.draw(t, 15., t.ink_muted())),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .font_family(mono_font_family())
                    .text_size(t.scaled(12.5))
                    .text_color(t.ink_primary())
                    .child(SharedString::from(file.path.clone()))
                    .children(before.map(|before| {
                        div()
                            .text_size(t.scaled(12.))
                            .text_color(t.ink_muted())
                            .child(SharedString::from(before))
                    })),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(t.scaled(12.))
                    .child(counted(&counts, t)),
            )
            .into_any_element()
    }

    pub(super) fn finding(
        &mut self,
        row: &Row<Piece>,
        finding: &FindingView,
        in_card: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let id = finding.id.clone();
        let shows = Does::Show(Evidence::Finding { id }, None);
        let (words, bad) = severity(finding.severity);
        let settled = if finding.settled { "settled" } else { "" };
        let at = finding.location.as_deref().unwrap_or_default();
        let said = [words, at, settled];
        let said: Vec<&str> = said.into_iter().filter(|part| !part.is_empty()).collect();
        let line = if in_card {
            self.card_row(row, finding.summary.clone(), &shows, t, cx)
        } else {
            self.control(&row.key, Role::Link, finding.summary.clone(), &shows, t, cx)
                .px(t.scaled(6.))
                .mx(t.scaled(-6.))
                .py(t.scaled(4.))
                .rounded(t.scaled(6.))
                .hover(|row| row.bg(t.control_highlight()))
        };
        line.aria_description(said.join(", "))
            .flex()
            .items_start()
            .gap(t.scaled(10.))
            .line_height(t.scaled(20.))
            .child(severity_word(&words.into(), bad, t))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(t.scaled(13.))
                    .text_color(t.ink_primary())
                    .child(SharedString::from(finding.summary.clone()))
                    .when(!at.is_empty(), |words| {
                        words.child(
                            div()
                                .font_family(mono_font_family())
                                .text_size(t.scaled(12.))
                                .text_color(t.ink_muted())
                                .child(SharedString::from(at.to_string())),
                        )
                    }),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(t.scaled(12.))
                    .text_color(t.ink_muted())
                    .child(settled),
            )
            .into_any_element()
    }

    /// A decision that is not in the box: what it asks, with the way to it for whoever answers.
    pub(super) fn waits(
        &mut self,
        row: &Row<Piece>,
        waits: &WaitingDecision,
        mark: Mark,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let question = &waits.question;
        let detail = waits.detail.lines().map(|line| (line, t.ink_muted()));
        let caution = waits.caution.as_deref();
        let caution = caution.map(|line| (line, t.tone_warning_fg()));
        let says: Vec<(&str, Hsla)> = detail.chain(caution).collect();
        let told: Vec<&str> = says.iter().map(|(line, _)| *line).collect();
        let asks = if waits.answerable {
            let does = Does::Act(Action::GoTo(waits.decision.clone()));
            let label = format!("{ANSWER}: {question}");
            let pressed = self.control(&row.key, Role::Button, label, &does, t, cx);
            round_as_its_card(pressed, row.frame, t).hover(|row| row.bg(t.control_highlight()))
        } else {
            let read = div().id(row.key.clone()).role(Role::Note);
            read.aria_label(question.clone())
        };
        asks.aria_description(told.join("\n"))
            .w_full()
            .flex()
            .items_center()
            .gap(t.scaled(10.))
            .px(t.scaled(14.))
            .py(t.scaled(10.))
            .child(sign(mark, OPENS_A_ROW, t))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(t.ink_primary())
                            .child(with_code(question, t).1),
                    )
                    .children(says.into_iter().map(|(line, ink)| {
                        div()
                            .text_size(t.scaled(13.))
                            .line_height(t.scaled(20.))
                            .text_color(ink)
                            .child(with_code(line, t).1)
                    })),
            )
            .children(waits.answerable.then(|| {
                div()
                    .flex_shrink_0()
                    .text_size(t.scaled(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.tone_accent_fg())
                    .child(ANSWER)
            }))
            .into_any_element()
    }

    /// Something the run asks before it goes on, with the way to answer it.
    pub(super) fn question(
        &mut self,
        row: &Row<Piece>,
        decision: &DecisionId,
        question: &QuestionRow,
        t: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let choices: Option<Vec<(String, String)>> = match &question.control {
            QuestionControl::Text => None,
            QuestionControl::Choice(values) => {
                let values = values.iter();
                Some(values.map(|one| (one.clone(), one.clone())).collect())
            }
            QuestionControl::YesOrNo => Some(vec![
                ("Yes".to_string(), "true".to_string()),
                ("No".to_string(), "false".to_string()),
            ]),
        };
        let control = match choices {
            Some(choices) => {
                let mut line = div()
                    .id(SharedString::from(format!("{}/choices", row.key)))
                    .role(Role::RadioGroup)
                    .aria_label(question.text.clone())
                    .aria_description(question.says)
                    .flex()
                    .flex_wrap()
                    .gap(t.scaled(6.));
                for (at, (label, value)) in choices.into_iter().enumerate() {
                    let id = format!("{}/{at}", row.key).into();
                    let picked = question.answer == label;
                    let answers = Does::Act(Action::AnswerQuestion {
                        decision: decision.clone(),
                        question: question.id.clone(),
                        // A second press on the person's own answer takes it back.
                        answer: (!picked || question.is_assumed()).then_some(value),
                    });
                    let label = label.into();
                    line = line.child(self.choice_chip(&id, &label, picked, &answers, t, cx));
                }
                line.into_any_element()
            }
            None => {
                let field = Field::Question {
                    decision: decision.clone(),
                    question: question.id.clone(),
                };
                let selector = format!("{}/0", row.key);
                match self.input(&field) {
                    Some(input) => div()
                        .debug_selector(move || selector.clone())
                        .w_full()
                        .child(input)
                        .into_any_element(),
                    None => div().into_any_element(),
                }
            }
        };
        div()
            .w_full()
            .px(t.scaled(14.))
            .py(t.scaled(10.))
            .border_t_1()
            .border_color(t.border_subtle())
            .flex()
            .flex_col()
            .gap(t.scaled(6.))
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap(t.scaled(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(t.ink_primary())
                            .child(SharedString::from(question.text.clone())),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(t.scaled(12.))
                            .text_color(t.ink_muted())
                            .child(question.says),
                    ),
            )
            .child(control)
            .into_any_element()
    }

    pub(in crate::views::run_window) fn choice_chip(
        &mut self,
        id: &SharedString,
        label: &SharedString,
        picked: bool,
        answers: &Does,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        self.control(id, Role::RadioButton, label.clone(), answers, t, cx)
            .aria_toggled(picked.into())
            .flex()
            .items_center()
            .gap(t.scaled(6.))
            .min_h(t.scaled(30.))
            .max_w_full()
            .px(t.scaled(10.))
            .rounded(t.scaled(8.))
            .border_1()
            .text_size(t.scaled(13.))
            .map(|chip| {
                if picked {
                    chip.border_color(t.tone_accent_border())
                        .bg(t.tone_accent_bg())
                        .text_color(t.tone_accent_fg())
                } else {
                    chip.border_color(t.border_default())
                        .bg(t.surface_raised())
                        .text_color(t.ink_primary())
                        .hover(|chip| chip.bg(t.control_highlight()))
                }
            })
            .focus_visible(|chip| chip.shadow(focus_ring(t)))
            .when(picked, |chip| {
                chip.child(Icon::Check.draw(t, 14., t.tone_accent_fg()))
            })
            .child(div().min_w_0().child(label.clone()))
    }
}
