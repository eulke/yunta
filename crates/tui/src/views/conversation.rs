//! What the agents of a run say and do, as it comes, and the box to write to one of them.
//!
//! Where another model comes in, the conversation has a line of its own, and a dashed line runs
//! down the side of everything said until that model leaves. Who wrote what and why it changed is
//! `yunta_render::relay`'s: here an entry is only laid out.
//!
//! A row keeps its sign in [`Gutter`], apart from its words, so the words of a conversation are
//! the ones that were said, whatever runs beside them. The rows are laid out again on every frame.
//! What the keys need of them stays in the state: where the tail begins, and whose list
//! `Choose who takes over` opens while that line is on the screen.

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use surco_tokens::Tone;
use yunta_domain::relay::{conversations, Conversation};
use yunta_protocol::views::{SessionView, ToolCallView, VoiceMessage};
use yunta_render::relay::{role_of, Beside, Entry, Relay, Said};
use yunta_render::voice::{details, duration, preview, status, Group};

use super::figure::{in_a_row, models, Inks, Item};
use super::popup::flow;
use super::text_box::{wrapped, written_text, WrittenText};
use super::{cell_at, render_key_bar};
use crate::geometry::{keep_end, truncate_to_width};
use crate::state::message_box::{message_cells, MESSAGE_ROWS, MESSAGE_SIDE};
use crate::state::{TuiApp, CHOOSE_KEY};
use crate::theme::TuiTheme;

/// The fewest rows the message box shows, so it reads as a place to write more than a word in.
const MIN_MESSAGE_TEXT_ROWS: usize = 2;

/// The cells before the words of a row: the sign of a change of model, and a space.
const GUTTER: usize = 2;

/// What runs down the side of the conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gutter {
    /// The model a person picked answers.
    Empty,
    /// Another one comes in.
    Relay,
    /// Another one is at work.
    Along,
}

impl Gutter {
    fn of(said: Option<&Said>) -> Self {
        if said.is_some_and(Said::along) {
            Self::Along
        } else {
            Self::Empty
        }
    }

    fn sign(self, theme: &TuiTheme) -> Span<'static> {
        let (sign, style) = match self {
            Self::Empty => (" ", theme.muted()),
            Self::Relay => (theme.relay_glyph(), theme.primary()),
            Self::Along => (theme.along_glyph(), theme.muted()),
        };
        Span::styled(format!("{sign} "), style)
    }
}

/// One row of the conversation.
struct Row {
    gutter: Gutter,
    words: Line<'static>,
    /// The runner whose list this row offers to open.
    chooses: Option<String>,
}

impl Row {
    fn paint(self, theme: &TuiTheme) -> Line<'static> {
        let mut line = Line::from(self.gutter.sign(theme));
        line.spans.extend(self.words.spans.into_iter().map(|span| {
            let style = self.words.style.patch(span.style);
            span.style(style)
        }));
        line
    }
}

/// The rows of a conversation while they are laid out.
struct Rows<'a> {
    app: &'a TuiApp,
    theme: &'a TuiTheme,
    /// The cells the words have.
    width: usize,
    conversations: Vec<Conversation<'a, SessionView>>,
    rows: Vec<Row>,
}

impl<'a> Rows<'a> {
    fn of(app: &'a TuiApp, width: usize, theme: &'a TuiTheme) -> Vec<Row> {
        let sessions = app.active_run.as_ref().map(|run| &run.sessions[..]);
        let sessions = sessions.unwrap_or_default();
        let entries = app.voice.iter().enumerate();
        let entries: Vec<_> = entries
            .map(|(at, said)| Entry::of_message(at, said))
            .collect();
        let beside = Beside::of(sessions, &entries);
        let mut rows = Self {
            app,
            theme,
            width: width.saturating_sub(GUTTER).max(1),
            conversations: conversations(sessions),
            rows: Vec::new(),
        };
        rows.lay_out(&beside);
        rows.rows
    }

    fn lay_out(&mut self, beside: &Beside) {
        // The conversation the entry before is of.
        let mut last = None;
        let mut messages = self.app.voice.iter().enumerate().peekable();
        while let Some((at, first)) = messages.next() {
            self.relays(beside.relays_before(at));
            let said = beside.said(at);
            let gutter = Gutter::of(said);
            let of = self.conversation_of(first);
            let whose = self.whose(of, last);
            last = of;
            let mut cursor = first.cursor();
            if first.tool_call.is_some() {
                let mut calls = vec![first];
                let same = |next: &VoiceMessage| cursor.groups_with(&next.cursor());
                while let Some((_, next)) = messages.next_if(|(_, next)| same(next)) {
                    calls.push(next);
                }
                self.tools(gutter, &whose, &calls);
                continue;
            }
            // Text joins before it wraps, so a fragment never forces a break.
            let mut text = first.text.clone();
            while let Some((_, next)) =
                messages.next_if(|(_, next)| next.cursor().continues_prose(&cursor))
            {
                cursor = next.cursor();
                text.push_str(&next.text);
            }
            let author = said.and_then(|said| said.author.as_ref());
            if let Some((author, of)) = author.zip(of) {
                self.head(gutter, of, &author.name, author.is_pick);
            } else {
                text = format!("{whose}[#{} {}] {text}", first.seq, first.kind);
            }
            self.text(gutter, &text);
        }
        self.relays(&beside.at_the_end);
    }

    /// The place of the conversation that `message` is of. `None` for a session the run on display
    /// does not say yet.
    fn conversation_of(&self, message: &VoiceMessage) -> Option<usize> {
        let mut all = self.conversations.iter();
        all.position(|conversation| conversation.has(&message.session_id))
    }

    /// Whose an entry without an author is, where the one before it is of another conversation:
    /// `builder  implement  `.
    fn whose(&self, of: Option<usize>, last: Option<usize>) -> String {
        let of = of.filter(|_| self.conversations.len() > 1 && of != last);
        let conversation = of.and_then(|of| self.conversations.get(of));
        conversation.map_or_else(String::new, |conversation| {
            let step = step_of(conversation, self.theme);
            format!("{}  {step}  ", role_of(conversation))
        })
    }

    fn push(&mut self, gutter: Gutter, words: impl Into<Line<'static>>) {
        self.rows.push(Row {
            gutter,
            words: words.into(),
            chooses: None,
        });
    }

    fn text(&mut self, gutter: Gutter, text: &str) {
        for row in wrapped(text, self.width) {
            self.push(gutter, Line::styled(row, self.theme.body()));
        }
    }

    /// Who answers below: the role, its step and the model that wrote it.
    fn head(&mut self, gutter: Gutter, of: usize, name: &str, is_pick: bool) {
        let Some(conversation) = self.conversations.get(of) else {
            return;
        };
        let theme = self.theme;
        let quiet = theme.muted();
        let model = if is_pick { quiet } else { theme.primary() };
        let sep = Span::styled(format!("{} ", theme.sep()), quiet);
        let room = self.width.saturating_sub(sep.width());
        let name = keep_end(name, room, theme.ellipsis());
        let cut = |words: &str| truncate_to_width(words, self.width, theme.ellipsis());
        let role = cut(&format!("{} ", role_of(conversation)));
        let items = [
            vec![Span::styled(role, theme.primary())],
            vec![Span::styled(cut(&step_of(conversation, theme)), quiet)],
            vec![sep, Span::styled(name, model)],
        ];
        self.items(gutter, items);
    }

    /// Lays `items` out one after the other. None of them breaks inside.
    fn items(&mut self, gutter: Gutter, items: impl IntoIterator<Item = Item>) {
        let items = items.into_iter().map(|item| (item, false));
        for line in flow(items, 1, self.width).lines {
            self.push(gutter, line);
        }
    }

    /// The line of each change of model, and under it why it happened once the person opens it.
    fn relays(&mut self, relays: &[Relay]) {
        let theme = self.theme;
        for relay in relays {
            let from = self.rows.len();
            let mut items = models(&relay.figure, self.width, Inks::of(theme), theme);
            let label = relay.figure.label();
            items.extend(label.map(|label| {
                let label = format!("{} {label}", theme.sep());
                vec![Span::styled(label, theme.muted())]
            }));
            self.items(Gutter::Along, items);
            if let Some(line) = self.rows.get_mut(from) {
                line.gutter = Gutter::Relay;
            }
            if self.app.voice_details_open {
                for row in wrapped(&theme.words(&relay.sentence), self.width) {
                    self.push(Gutter::Along, Line::styled(row, theme.muted()));
                }
                self.choice(relay);
            }
        }
    }

    /// The way to choose who takes over the next time, for who can change it.
    fn choice(&mut self, relay: &Relay) {
        if !relay.offers_choice || !self.app.is_admin() {
            return;
        }
        let mut all = self.conversations.iter();
        let of = all.find(|conversation| conversation.has(&relay.session));
        let chooses = of.map(|conversation| conversation.first().runner.clone());
        let words = Line::from(vec![
            Span::styled(format!("{CHOOSE_KEY} "), self.theme.primary()),
            Span::styled("Choose who takes over", self.theme.changed()),
        ]);
        self.rows.push(Row {
            gutter: Gutter::Along,
            words,
            chooses,
        });
    }

    /// The tools an agent called one after the other: how they went, and while they are folded
    /// only the ones that did not finish.
    fn tools(&mut self, gutter: Gutter, whose: &str, calls: &[&VoiceMessage]) {
        let mut group = Group::default();
        for call in calls {
            group.add(status(&call.kind));
        }
        let is_group = group.count > 1;
        if is_group {
            let summary = self.theme.words(&group.summary());
            self.text(gutter, &format!("{whose}{summary}"));
        }
        let before = if is_group { "  " } else { whose };
        for call in calls {
            let Some(tool) = &call.tool_call else {
                continue;
            };
            let state = status(&call.kind);
            if is_group && !self.app.voice_details_open && state == "finished" {
                continue;
            }
            let line = self.tool(tool, state);
            self.text(gutter, &format!("{before}{line}"));
        }
    }

    fn tool(&self, tool: &ToolCallView, state: &str) -> String {
        let theme = self.theme;
        let time = tool.duration_ms.map(duration);
        let time = time.map_or_else(String::new, |time| format!(" {} {time}", theme.sep()));
        if self.app.voice_details_open {
            return format!("[{state}{time}] {}", theme.words(&details(tool, state)));
        }
        let mut line = format!("[{state}{time}] {}", tool.name);
        let summary = preview(tool);
        if !summary.is_empty() {
            let summary = truncate_to_width(&summary, self.width / 2, theme.ellipsis());
            line.push_str(&format!(" {summary}"));
        }
        let result = tool.result.as_deref().filter(|_| state == "failed");
        if let Some(issue) = result.and_then(|result| result.lines().next()) {
            let issue = truncate_to_width(issue, self.width, theme.ellipsis());
            line.push_str(&format!(" {} {issue}", theme.sep()));
        }
        line
    }
}

/// `implement`, with the visit of it from the second on.
fn step_of(conversation: &Conversation<'_, SessionView>, theme: &TuiTheme) -> String {
    let SessionView { node, visit, .. } = conversation.first();
    if *visit > 1 {
        format!("{node} {} visit {visit}", theme.sep())
    } else {
        node.to_string()
    }
}

/// Renders the conversation in `area`, over the box to write in while that is open.
pub(super) fn render_conversation(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &mut TuiApp,
    theme: &TuiTheme,
) {
    let message = app.message_box.open.then(|| message_text(app, area, theme));
    let box_rows = message.as_ref().map_or(0, |text| text.lines.len() + 2);
    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(3),
            Constraint::Length(u16::try_from(box_rows).unwrap_or(0)),
        ])
        .split(area);
    let stream = split.first().copied().unwrap_or(area);
    let width = usize::from(stream.width.saturating_sub(2)).max(1);
    let height = usize::from(stream.height.saturating_sub(2)).max(1);

    let rows = Rows::of(app, width, theme);
    app.voice_tail = rows.len().saturating_sub(height);
    app.voice_scroll = if app.voice_tailing {
        app.voice_tail
    } else {
        app.voice_scroll.min(app.voice_tail)
    };
    let title = title(app, &rows, theme);
    let title = truncate_to_width(&title, width, theme.ellipsis());
    // The quiet border is too faint to read words in.
    let title_style = if app.message_box.open {
        theme.muted()
    } else {
        theme.border(true)
    };
    let shown = rows.into_iter().skip(app.voice_scroll).take(height);
    let shown: Vec<Row> = shown.collect();
    let mut offers = shown.iter().rev();
    app.voice_offer = offers.find_map(|row| row.chooses.clone());
    let mut lines: Vec<Line<'static>> = shown.into_iter().map(|row| row.paint(theme)).collect();
    if lines.is_empty() {
        let words = if app.awaits_an_agent() {
            "Waiting for the first update from this agent."
        } else {
            "No live voice messages yet."
        };
        lines.push(Line::styled(words, theme.muted()));
    }
    let block = Block::default()
        .title(Span::styled(title, title_style))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(!app.message_box.open))
        .style(theme.surface());
    frame.render_widget(Paragraph::new(lines).block(block), stream);

    if let Some((text, &area)) = message.zip(split.get(1)) {
        render_message_box(frame, area, text, app, theme);
    }
}

/// Where the reader is, and what the key of the details opens.
fn title(app: &TuiApp, rows: &[Row], theme: &TuiTheme) -> String {
    let sep = theme.sep();
    let place = if app.voice_tailing {
        "tailing".to_owned()
    } else if app.voice_unread_below > 0 {
        format!("+{} new (End to tail)", app.voice_unread_below)
    } else {
        "paused".to_owned()
    };
    let has_tools = app.voice.iter().any(|said| said.tool_call.is_some());
    let has_relays = rows.iter().any(|row| row.gutter == Gutter::Relay);
    let opens = match (has_tools, has_relays) {
        (true, true) => "tools and reasons",
        (true, false) => "tools",
        (false, true) => "reasons",
        (false, false) => return format!(" Voice {sep} {place} "),
    };
    let how = if app.voice_details_open {
        "fold"
    } else {
        "expand"
    };
    format!(" Voice {sep} {place}  t {how} {opens} ")
}

pub(super) fn render_message_keys(frame: &mut Frame<'_>, area: Rect, theme: &TuiTheme) {
    let hints = [("Enter", "send"), ("Ctrl+N", "new line"), ("Esc", "back")];
    render_key_bar(frame, area, "STEER", &hints, theme);
}

/// The message being written, as it wraps in the box.
fn message_text(app: &TuiApp, area: Rect, theme: &TuiTheme) -> WrittenText {
    let placeholder = match app.recipient().and_then(|to| to.runner) {
        Some(runner) => format!("Message {runner}…"),
        None => "Message the agent…".to_string(),
    };
    let cells = message_cells(usize::from(area.width));
    let text = &app.message_box.text;
    let mut text = written_text(text, &placeholder, cells, MESSAGE_ROWS, theme);
    while text.lines.len() < MIN_MESSAGE_TEXT_ROWS {
        text.lines.push(Line::default());
    }
    text
}

/// Whom the message goes to, in `room` cells: the step, the runner, who answers and the visit.
fn addressee(app: &TuiApp, room: usize, theme: &TuiTheme) -> Vec<Span<'static>> {
    let Some(to) = app.recipient() else {
        let (ended, tone) = if app.message_box.text.is_empty() {
            (" Visit ended ", theme.muted())
        } else {
            (" Visit ended · draft kept ", theme.tone(Tone::Warning))
        };
        return vec![Span::styled(theme.words(ended), tone)];
    };
    let sep = theme.sep();
    let body = theme.body();
    let mut title = vec![Span::styled(format!(" To {} ", to.step), theme.primary())];
    title.extend(
        to.runner
            .map(|it| Span::styled(format!("{sep} {it} "), body)),
    );
    let visit = (to.visit > 1).then(|| format!("{sep} visit {} ", to.visit));
    if let Some(model) = &to.model {
        title.push(Span::styled(format!("{sep} "), body));
        let used: usize = title.iter().map(Span::width).sum();
        let after = visit.as_ref().map_or(0, |visit| Span::raw(visit).width());
        let room = room.saturating_sub(used + after + 1);
        title.extend(in_a_row(model, room, Inks::of(theme), theme));
        title.push(Span::raw(" "));
    }
    title.extend(visit.map(|visit| Span::styled(visit, body)));
    title
}

/// The box to write to the agent, with whom the message goes to on its border.
fn render_message_box(
    frame: &mut Frame<'_>,
    area: Rect,
    text: WrittenText,
    app: &TuiApp,
    theme: &TuiTheme,
) {
    let room = usize::from(area.width.saturating_sub(2));
    let block = Block::default()
        .title(Line::from(addressee(app, room, theme)))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());
    frame.render_widget(block, area);
    let side = u16::try_from(MESSAGE_SIDE).unwrap_or(1);
    let inside = Rect {
        x: area.x.saturating_add(side),
        y: area.y.saturating_add(1),
        width: area.width.saturating_sub(2 * side),
        height: area.height.saturating_sub(2),
    };
    let (row, column) = text.cursor;
    frame.render_widget(Paragraph::new(text.lines), inside);
    if !app.is_covered() {
        frame.set_cursor_position(cell_at(inside, column, row));
    }
}
