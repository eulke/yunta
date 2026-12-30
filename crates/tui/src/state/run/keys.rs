//! The keys of a run's window: one table that says which key works where the person is, what it
//! does in words, and what it does.
//!
//! [`RunScreen::keys`] makes it for the place the keys are in. The row at the bottom paints the
//! entries a person needs most, `?` paints them all, and [`RunScreen::key`] looks a key up in the
//! same table and does what it says. A key that is not in the table does nothing, or is a letter
//! of the text being written.
//!
//! The picker of models is the exception. It is the same in every place that opens one, so its
//! keys are its own, [`ModelKeys`](crate::state::model_picker::ModelKeys) does what they say, and
//! the table has only the terminal's while it is open.
//!
//! To add a key, add its entry where it works. An entry that would do nothing at this time is
//! left out, not painted off: a person who reads it can press it.

use std::borrow::Cow;

use surco_tty::{KeyCode, KeyEvent, KeyModifiers};
use yunta_domain::document::Part;
use yunta_domain::id::DecisionId;
use yunta_domain::plan::card::PlanTarget;
use yunta_protocol::thread::AddresseeKind;
use yunta_render::relay::CHOOSE_WHO_TAKES_OVER;
use yunta_render::run_window::{
    Action, Button, ChatAct, MenuAct, NoteOn, Press, UsageAct, UsageCard, Writing, WritingBox,
    ANSWER, OPEN_USAGE, RAISE_THE_LIMIT, READ_AGAIN, RESUME_FROM_CHECKPOINT, SEND_AGAIN, TAKE_BACK,
};

use super::evidence::{About, Evidence, ItemAct, Section};
use super::laid::{Pane, Position, Stop};
use super::{as_open, Fold, Keyboard, RunScreen, Turn, Wants};

/// How far an arrow goes: one row, one line, one thing.
const ONE: isize = 1;

/// A key as the terminal reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Chord {
    code: KeyCode,
    modifiers: KeyModifiers,
}

const fn key(code: KeyCode) -> Chord {
    Chord {
        code,
        modifiers: KeyModifiers::NONE,
    }
}

const fn letter(letter: char) -> Chord {
    key(KeyCode::Char(letter))
}

const fn ctrl(letter: char) -> Chord {
    Chord {
        code: KeyCode::Char(letter),
        modifiers: KeyModifiers::CONTROL,
    }
}

const fn shift(code: KeyCode) -> Chord {
    Chord {
        code,
        modifiers: KeyModifiers::SHIFT,
    }
}

/// Why an Enter did nothing. A terminal does not tell a key held down from one pressed twice.
const TOO_SOON: &str = "Enter came too soon after the last one. Press it again.";

/// What the key that starts a question about what the cursor is on says.
const ASK_ABOUT_THIS: &str = "Ask about this";

/// Opens and closes the card of the header's meter: the sign its amounts start with.
const USAGE: char = '$';

/// What the key that opens the ways a run can go says. What is picked there holds for no other.
const CHANGE_FOR_THIS_PLAN: &str = "Change it for this plan";

/// The option of a failure that opens the session that stopped again.
const RETRY: &str = "retry";

impl Chord {
    /// Whether `key` is this chord. Shift is part of a letter, and terminals differ on whether
    /// they also report it.
    fn is(self, key: KeyEvent) -> bool {
        let mut modifiers = key.modifiers;
        if matches!(key.code, KeyCode::Char(_) | KeyCode::BackTab) {
            modifiers = modifiers.without(KeyModifiers::SHIFT);
        }
        self.code == key.code && self.modifiers == modifiers
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Does {
    Next,
    Previous,
    Press(Stop),
    Button(Press),
    Scroll(isize),
    ToTheStart,
    ToTheEnd,
    Write,
    /// Ends the writing of a field and goes on to what follows it.
    Done,
    StopWriting,
    NewLine,
    EditText,
    SideChat,
    CloseChat,
    Record,
    ToTheDecision(DecisionId),
    /// Out of a confirmation that needs the answer of a question, and to that question.
    ToTheQuestion,
    TurnToolsOver,
    Pick(MenuAct),
    ReadOn,
    /// What the item under the cursor does.
    Item,
    Verify,
    Line(isize),
    Extend(isize),
    Quote,
    AskAbout,
    /// To the part of a plan's card so many places away.
    Part(isize),
    OpenFile,
    Beside(isize),
    CloseEvidence,
    DropRange,
    ToListItem(isize),
    TakeListItem,
    CloseList,
    CloseModels,
    /// The next of the amounts to choose from, up for more.
    Amount(isize),
    /// The way the run can go that is so many places down.
    Way(isize),
    Usage(UsageAct),
    Leave,
    Inbox,
    Palette,
    Keys,
    Suspend,
    Quit,
}

impl Does {
    /// Whether it signs, sends or takes something. A key held down does none of that: it repeats
    /// the press that brought the person here.
    const fn acts(&self) -> bool {
        matches!(
            self,
            Self::Button(_)
                | Self::Pick(_)
                | Self::Item
                | Self::TakeListItem
                | Self::Press(
                    Stop::Button(_)
                        | Stop::Confirm
                        | Stop::KeepNote
                        | Stop::RemoveNote(_)
                        | Stop::SendAgain(_)
                        | Stop::TakeBack(_)
                        | Stop::Suggestion(_)
                        | Stop::AskAgain(_)
                        | Stop::EndAnswer
                        | Stop::ChatText
                        | Stop::PlanLink {
                            to: PlanTarget::Note { .. },
                            ..
                        }
                )
        )
    }
}

/// One entry of the table.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Key {
    /// The key as a person reads it.
    pub(crate) keys: Cow<'static, str>,
    pub(crate) word: Cow<'static, str>,
    chords: Vec<Chord>,
    pub(crate) does: Does,
    shown: Shown,
}

/// Where an entry shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    /// In the row at the bottom and in the list of `?`.
    Row,
    List,
    /// In the row alone: the list has an entry for each key it stands for.
    RowAlone,
}

impl Key {
    pub(crate) const fn in_row(&self) -> bool {
        !matches!(self.shown, Shown::List)
    }

    pub(crate) const fn in_list(&self) -> bool {
        !matches!(self.shown, Shown::RowAlone)
    }

    /// What a terminal reports for each key of the entry.
    #[cfg(all(test, unix))]
    pub(crate) fn events(&self) -> Vec<KeyEvent> {
        let events = self.chords.iter().map(|chord| KeyEvent {
            modifiers: chord.modifiers,
            ..KeyEvent::plain(chord.code)
        });
        events.collect()
    }
}

/// Which way there is something to go to.
#[derive(Debug, Clone, Copy)]
struct Way {
    back: bool,
    on: bool,
}

impl Way {
    const fn of(pane: &Pane) -> Self {
        Self {
            back: pane.above() > 0,
            on: pane.below() > 0,
        }
    }
}

#[derive(Default)]
struct Table(Vec<Key>);

impl Table {
    fn add(
        &mut self,
        shown: Shown,
        keys: impl Into<Cow<'static, str>>,
        chords: &[Chord],
        word: impl Into<Cow<'static, str>>,
        does: Does,
    ) {
        self.0.push(Key {
            keys: keys.into(),
            word: word.into(),
            chords: chords.to_vec(),
            does,
            shown,
        });
    }

    fn row(
        &mut self,
        keys: impl Into<Cow<'static, str>>,
        chords: &[Chord],
        word: impl Into<Cow<'static, str>>,
        does: Does,
    ) {
        self.add(Shown::Row, keys, chords, word, does);
    }

    fn list(
        &mut self,
        keys: impl Into<Cow<'static, str>>,
        chords: &[Chord],
        word: impl Into<Cow<'static, str>>,
        does: Does,
    ) {
        self.add(Shown::List, keys, chords, word, does);
    }

    /// The keys that go over something from one end to the other: one step each way by `goes`, and
    /// the [`Self::pages`].
    fn moves(&mut self, way: Way, page: isize, goes: fn(isize) -> Does) {
        if way.back {
            self.list("↑ k", &[key(KeyCode::Up), letter('k')], "Up", goes(-ONE));
        }
        if way.on {
            self.list("↓ j", &[key(KeyCode::Down), letter('j')], "Down", goes(ONE));
        }
        self.pages(way, page, goes);
    }

    /// A page each way, and to each end.
    fn pages(&mut self, way: Way, page: isize, goes: fn(isize) -> Does) {
        if way.back {
            self.list("PgUp", &[key(KeyCode::PageUp)], "A page up", goes(-page));
        }
        if way.on {
            self.list("PgDn", &[key(KeyCode::PageDown)], "A page down", goes(page));
        }
        if way.back {
            self.list(
                "Home",
                &[key(KeyCode::Home)],
                "To the start",
                Does::ToTheStart,
            );
        }
        if way.on {
            self.list(
                "G",
                &[letter('G'), key(KeyCode::End)],
                "To the end",
                Does::ToTheEnd,
            );
        }
    }

    /// What works anywhere a letter is not a letter of a text.
    fn everywhere(&mut self) {
        self.list(
            ":",
            &[letter(':'), ctrl('k')],
            "Every command",
            Does::Palette,
        );
        self.list("i", &[letter('i')], "Inbox", Does::Inbox);
        self.list("q", &[letter('q')], "Leave", Does::Leave);
        self.row("?", &[letter('?')], "Keys", Does::Keys);
    }

    /// The keys of the terminal itself. Ctrl+C takes one step back while there is one to take, so
    /// nobody quits out of a text they were writing.
    fn terminal(&mut self, back: Option<Does>) {
        self.list("Ctrl+Z", &[ctrl('z')], "Suspend", Does::Suspend);
        let (word, does) = back.map_or(("Quit Yunta", Does::Quit), |back| ("Back", back));
        self.list("Ctrl+C", &[ctrl('c')], word, does);
    }
}

impl RunScreen {
    /// Every key that works where the person is, the ones they need first at the front.
    pub(crate) fn keys(&self) -> Vec<Key> {
        let mut table = Table::default();
        if self.picking.is_some() {
            self.list_keys(&mut table);
            return table.0;
        }
        if self.models().is_some() {
            table.terminal(Some(Does::CloseModels));
            return table.0;
        }
        if let Some(card) = self.usage_card() {
            Self::card_keys(&mut table, &card);
            return table.0;
        }
        match (self.keyboard, self.field()) {
            (Keyboard::Chat, _) => self.chat_keys(&mut table),
            (Keyboard::Evidence, _) => self.evidence_keys(&mut table),
            (Keyboard::Run, Some(field)) => self.writing_keys(&mut table, &field),
            (Keyboard::Run, None) if self.confirmation().is_some() => {
                self.confirming_keys(&mut table);
            }
            (Keyboard::Run, None) => self.reading_keys(&mut table),
        }
        table.0
    }

    fn list_keys(&self, table: &mut Table) {
        table.row(
            "Enter",
            &[key(KeyCode::Enter)],
            "Choose",
            Does::TakeListItem,
        );
        let (at, rows) = (self.picking.as_ref()).map_or((0, 0), |list| (list.at, list.rows.len()));
        if at > 0 {
            table.list(
                "↑ k",
                &[key(KeyCode::Up), letter('k')],
                "Up",
                Does::ToListItem(-ONE),
            );
        }
        if at + 1 < rows {
            table.list(
                "↓ j",
                &[key(KeyCode::Down), letter('j')],
                "Down",
                Does::ToListItem(ONE),
            );
        }
        if rows > 1 {
            table.add(Shown::RowAlone, "↑↓", &[], "Move", Does::ToListItem(ONE));
        }
        table.row("Esc", &[key(KeyCode::Esc)], "Close", Does::CloseList);
        table.terminal(Some(Does::CloseList));
    }

    /// The keys of the card of the header's meter. What raises the limit has the letter it has
    /// with the card closed.
    fn card_keys(table: &mut Table, card: &UsageCard) {
        let closes = Does::Usage(UsageAct::Close);
        table.row(
            "Enter",
            &[key(KeyCode::Enter)],
            OPEN_USAGE,
            Does::Usage(UsageAct::OpenRecord),
        );
        if card.raises_the_limit {
            let raises = Does::Usage(UsageAct::RaiseTheLimit);
            table.row("g", &[letter('g')], RAISE_THE_LIMIT, raises);
        }
        let back = [key(KeyCode::Esc), letter(USAGE)];
        table.row("Esc", &back, "Close", closes.clone());
        table.terminal(Some(closes));
        table.row("?", &[letter('?')], "Keys", Does::Keys);
    }

    /// The way to the card of the header's meter, once the run used something or has a limit.
    fn usage_key(&self, table: &mut Table) {
        if self.header().is_some_and(|header| header.meter.is_some()) {
            let opens = Does::Usage(UsageAct::Open);
            table.list(USAGE.to_string(), &[letter(USAGE)], "Usage", opens);
        }
    }

    /// The arrows of a field with amounts to choose from. Whether they are taken.
    fn amount_keys(&self, table: &mut Table) -> bool {
        if self.amounts().is_empty() {
            return false;
        }
        let ways = [
            (ONE, "↑", KeyCode::Up, "More"),
            (-ONE, "↓", KeyCode::Down, "Less"),
        ];
        for (by, name, code, word) in ways {
            if self.amount_beside(by).is_some() {
                table.list(name, &[key(code)], word, Does::Amount(by));
            }
        }
        table.add(Shown::RowAlone, "↑↓", &[], "Amount", Does::Amount(ONE));
        true
    }

    /// The arrows of whoever stands on one of the ways the run can go. Whether they are taken.
    fn way_keys(&self, table: &mut Table) -> bool {
        if !matches!(self.on, Some(Stop::Way(_))) {
            return false;
        }
        let ways = [
            (-ONE, "↑ k", KeyCode::Up, 'k', "Up"),
            (ONE, "↓ j", KeyCode::Down, 'j', "Down"),
        ];
        for (by, name, code, shortcut, word) in ways {
            if self.way_beside(by).is_some() {
                table.list(name, &[key(code), letter(shortcut)], word, Does::Way(by));
            }
        }
        true
    }

    /// `o`, where the box says how far the run goes by itself. `shown` is where the table has it.
    fn leeway_key(&self, table: &mut Table, shown: Shown) {
        if let Some(word) = self.word_of(&Stop::Leeway) {
            let turns = Does::Press(Stop::Leeway);
            table.add(shown, "o", &[letter('o')], word, turns);
        }
    }

    fn reading_keys(&self, table: &mut Table) {
        if let Some((stop, word)) = self
            .on
            .as_ref()
            .and_then(|on| Some((on, self.word_of(on)?)))
        {
            table.row(
                "Enter",
                &[key(KeyCode::Enter)],
                word,
                Does::Press(stop.clone()),
            );
        }
        if matches!(self.on, Some(Stop::Way(_))) {
            // The keys of each are in the list, which has a line for each.
            table.add(Shown::RowAlone, "↑↓", &[], "Choose", Does::Way(ONE));
        }
        self.place_keys(table);
        if let Some(choice) = self.choice_in_sight() {
            let choose = Does::Press(choice.clone());
            table.row("f", &[letter('f')], CHOOSE_WHO_TAKES_OVER, choose);
        }
        self.option_keys(table, true);
        // The row says once how to open the ways and how to close them: beside `Enter` and `Esc`
        // where those do it.
        let in_the_ways = matches!(self.on, Some(Stop::Way(_) | Stop::Leeway));
        let shown = if in_the_ways { Shown::List } else { Shown::Row };
        self.leeway_key(table, shown);
        self.way_on_keys(table);
        if let Some(writing) = self.writing() {
            let messages = matches!(
                writing.to,
                AddresseeKind::Session { .. } | AddresseeKind::NextAgent { .. }
            );
            let word = if messages { "Message" } else { "Write" };
            table.row("m", &[letter('m')], word, Does::Write);
        }
        if self.has_something_to_stand_on() {
            table.row("Tab", &[key(KeyCode::Tab)], "Next", Does::Next);
            table.list(
                "Shift+Tab",
                &[key(KeyCode::BackTab), shift(KeyCode::Tab)],
                "Previous",
                Does::Previous,
            );
        }
        self.part_keys(table);
        if self.quoted().is_none() {
            table.row("a", &[letter('a')], "Side chat", Does::SideChat);
        }
        table.row("r", &[letter('r')], "Record", Does::Record);
        // One thing at a time: what the cursor is in, and then the last one opened first.
        let ways = (!self.ways().is_empty()).then_some(Does::Press(Stop::Leeway));
        let closes = if in_the_ways && ways.is_some() {
            ways
        } else if self.evidence.is_some() {
            Some(Does::CloseEvidence)
        } else {
            (self.window.side_chat_is_open())
                .then_some(Does::CloseChat)
                .or(ways)
        };
        let (word, back) = match &closes {
            Some(closes) => ("Close", closes.clone()),
            None => ("Back", Does::Leave),
        };
        table.row("Esc", &[key(KeyCode::Esc)], word, back);
        let scrolled = if self.reads_the_box() {
            &self.laid.above_text
        } else {
            &self.laid.thread
        };
        if self.amount_keys(table) || self.way_keys(table) {
            table.pages(Way::of(scrolled), self.page(), Does::Scroll);
        } else {
            table.moves(Way::of(scrolled), self.page(), Does::Scroll);
        }
        self.decision_key(table);
        let tools = self.tools_of_the_step();
        if !tools.is_empty() {
            table.list(
                "t",
                &[letter('t')],
                "Open or fold every tool",
                Does::TurnToolsOver,
            );
        }
        self.usage_key(table);
        self.act_keys(table);
        table.everywhere();
        table.terminal(closes);
    }

    /// The ways to write about the place of a plan's card under the cursor.
    fn place_keys(&self, table: &mut Table) {
        let Some(place) = self.quoted() else {
            return;
        };
        let opens = matches!(place.part, Part::Step { .. });
        if let Some(quoting) = self.window.quoting() {
            // Enter says it already where the place has nothing to open.
            let shown = if opens { Shown::Row } else { Shown::List };
            table.add(
                shown,
                "n",
                &[letter('n')],
                quoting.words(&place),
                Does::Quote,
            );
        }
        table.row("a", &[letter('a')], ASK_ABOUT_THIS, Does::AskAbout);
    }

    /// The ways between the parts of the card that is read.
    fn part_keys(&self, table: &mut Table) {
        let before = self.part_beside(-ONE).is_some();
        let after = self.part_beside(ONE).is_some();
        if before || after {
            table.add(Shown::RowAlone, "[ ]", &[], "Parts", Does::Part(ONE));
        }
        if before {
            let chords = [letter('['), key(KeyCode::Left)];
            table.list("[ ←", &chords, "Previous part", Does::Part(-ONE));
        }
        if after {
            let chords = [letter(']'), key(KeyCode::Right)];
            table.list("] →", &chords, "Next part", Does::Part(ONE));
        }
    }

    /// The way to who takes over that is on the screen, the last one where there are several.
    fn choice_in_sight(&self) -> Option<&Stop> {
        let Pane { roll, top, height } = &self.laid.thread;
        let stops = roll.stops().filter(|_| self.laid.covers.is_none());
        let in_sight = stops.filter(|(row, _)| (*top..top + height).contains(row));
        let ways = in_sight.filter(|(_, stop)| matches!(stop, Stop::TakesOver { .. }));
        ways.last().map(|(_, stop)| stop)
    }

    /// What the header offers at every moment, also to somebody who is about to sign.
    fn what_opens_beside(table: &mut Table) {
        table.row("a", &[letter('a')], "Side chat", Does::SideChat);
        table.row("r", &[letter('r')], "Record", Does::Record);
    }

    /// The options of the decision in the box, by their order. `in_row` is whether the row at the
    /// bottom has them too.
    fn option_keys(&self, table: &mut Table, in_row: bool) {
        let Some(writing) = self.writing().filter(|writing| writing.off.is_none()) else {
            return;
        };
        let options = numbered(writing);
        for (button, digit) in &options {
            table.list(
                digit.to_string(),
                &[letter(*digit)],
                button.label.clone(),
                Does::Button(button.press.clone()),
            );
        }
        // The row has room for one entry, and the options say what each does.
        if let Some((button, _)) = options.first().filter(|_| in_row) {
            let digits: Vec<String> = options.iter().map(|(_, digit)| digit.to_string()).collect();
            let answers = Does::Button(button.press.clone());
            table.add(Shown::RowAlone, digits.join(" "), &[], "Answer", answers);
        }
    }

    /// The button that goes on from where a session stopped: the main one of the two ways, else
    /// the one that takes what the pill says.
    fn way_on(&self) -> Option<&Button> {
        let writing = self.writing().filter(|writing| writing.off.is_none())?;
        let stopped = writing.buttons.iter().any(|button| button.model.is_some());
        let goes_on = |button: &&Button| match &button.press {
            Press::Resume | Press::Continue => true,
            Press::Option(option) => stopped && option.as_str() == RETRY,
            _ => false,
        };
        let ways = writing.buttons.iter().filter(goes_on);
        let mut ways = ways.filter(|button| button.off.is_none());
        let leads = ways.clone().find(|button| button.main);
        let says = ways.clone().find(|button| button.model.is_some());
        leads.or(says).or_else(|| ways.next())
    }

    fn way_on_keys(&self, table: &mut Table) {
        let Some(way_on) = self.way_on() else {
            return;
        };
        let goes_on = Does::Button(way_on.press.clone());
        table.row("u", &[letter('u')], way_on.label.clone(), goes_on);
        if self.has_a_pill() {
            table.row("o", &[letter('o')], "Model", Does::Press(Stop::Model));
        }
    }

    /// Whether the box says a model that a person can change now.
    fn has_a_pill(&self) -> bool {
        let writing = self.writing().filter(|writing| writing.off.is_none());
        let mut buttons = writing.iter().flat_map(|writing| &writing.buttons);
        buttons.any(|button| button.model.is_some())
    }

    /// `d`, where a decision waits and the person looks at something else.
    fn decision_key(&self, table: &mut Table) {
        let in_the_box = self.writing().and_then(|writing| match &writing.to {
            AddresseeKind::Decision { decision } => Some(decision.clone()),
            _ => None,
        });
        let elsewhere =
            self.evidence.is_some() || self.on.is_some() || self.position != Position::Tail;
        let next = || {
            let mut waiting = self.window.waiting().into_iter();
            waiting
                .find(|waits| waits.answerable)
                .map(|waits| waits.decision)
        };
        let sought = match in_the_box {
            Some(decision) => elsewhere.then_some(decision),
            None => next(),
        };
        if let Some(decision) = sought {
            table.list(
                "d",
                &[letter('d')],
                "To the decision",
                Does::ToTheDecision(decision),
            );
        }
    }

    /// What the reader may do to the run: the header's menu, and what the box offers beside it.
    fn act_keys(&self, table: &mut Table) {
        let writing = self.writing().filter(|writing| writing.off.is_none());
        let button = |press: &Press| {
            let mut buttons = writing.iter().flat_map(|writing| &writing.buttons);
            buttons.find(|button| button.press == *press && button.off.is_none())
        };
        if let Some(interrupt) = button(&Press::Interrupt) {
            table.list(
                "!",
                &[letter('!')],
                interrupt.label.clone(),
                Does::Button(Press::Interrupt),
            );
        }
        let checkpoint = self.header();
        if self.way_on().is_none() && checkpoint.is_some_and(|header| header.offers_checkpoint) {
            table.list(
                "u",
                &[letter('u')],
                RESUME_FROM_CHECKPOINT,
                Does::Press(Stop::Checkpoint),
            );
        }
        for item in self.window.menu() {
            let letters = match item.does {
                MenuAct::RefreshPullRequest => 'y',
                MenuAct::RaiseLimit => 'g',
                MenuAct::Stop => 'x',
                MenuAct::Close => 'c',
                MenuAct::Delete => 'D',
                MenuAct::OpenWorkflow => 'e',
                MenuAct::CopyLink => 'l',
                MenuAct::CopyRunId => 'I',
                MenuAct::CompareInHealth => 'H',
            };
            table.list(
                letters.to_string(),
                &[letter(letters)],
                item.label,
                Does::Pick(item.does),
            );
        }
    }

    fn writing_keys(&self, table: &mut Table, field: &Stop) {
        match field {
            Stop::Text => {
                let main = self.writing().and_then(|writing| {
                    let main = writing.main().filter(|main| main.off.is_none())?;
                    let written = !writing.text.trim().is_empty() || writing.quote.is_some();
                    let option = matches!(main.press, Press::Option(_));
                    // An answer with no words is chosen among the options, never from an empty
                    // text by the key that ends a line.
                    (writing.off.is_none() && (written || !option)).then_some(main)
                });
                if let Some(main) = main {
                    table.row(
                        "Enter",
                        &[key(KeyCode::Enter)],
                        main.label.clone(),
                        Does::Button(main.press.clone()),
                    );
                }
                table.row("Ctrl+N", &[ctrl('n')], "New line", Does::NewLine);
                table.row("Tab", &[key(KeyCode::Tab)], "Options", Does::Next);
                table.list("Ctrl+E", &[ctrl('e')], "Edit in $EDITOR", Does::EditText);
            }
            _ => {
                table.row("Enter", &[key(KeyCode::Enter)], "Done", Does::Done);
                self.amount_keys(table);
                table.row("Tab", &[key(KeyCode::Tab)], "Next", Does::Next);
            }
        }
        table.list(
            "Shift+Tab",
            &[key(KeyCode::BackTab), shift(KeyCode::Tab)],
            "Previous",
            Does::Previous,
        );
        let (word, back) = if self.confirmation().is_some() {
            ("Back", Does::Press(Stop::Back))
        } else {
            ("Back to reading", Does::StopWriting)
        };
        table.row("Esc", &[key(KeyCode::Esc)], word, back.clone());
        table.terminal(Some(back));
    }

    fn confirming_keys(&self, table: &mut Table) {
        let Some(open) = self.confirmation() else {
            return;
        };
        let on = self.on.clone().unwrap_or(Stop::Confirm);
        let read = self.saw_it_all();
        if on == Stop::Confirm && !read {
            table.row("Enter", &[key(KeyCode::Enter)], "Read on", Does::ReadOn);
        } else if on == Stop::Confirm {
            let enter = [key(KeyCode::Enter)];
            if open.blocked.is_none() {
                table.row(
                    "Enter",
                    &enter,
                    open.confirm.clone(),
                    Does::Press(Stop::Confirm),
                );
            } else if self.question_left().is_some() {
                table.row("Enter", &enter, "To the question", Does::ToTheQuestion);
            }
        } else if let Some(word) = self.word_of(&on) {
            table.row("Enter", &[key(KeyCode::Enter)], word, Does::Press(on));
        }
        if let Some(asks) = &open.acknowledge {
            let word = if asks.accepted { "Uncheck" } else { "Check" };
            table.row("Space", &[letter(' ')], word, Does::Press(Stop::Accept));
        }
        table.row("Tab", &[key(KeyCode::Tab)], "Next", Does::Next);
        table.list(
            "Shift+Tab",
            &[key(KeyCode::BackTab), shift(KeyCode::Tab)],
            "Previous",
            Does::Previous,
        );
        table.row("Esc", &[key(KeyCode::Esc)], "Back", Does::Press(Stop::Back));
        Self::what_opens_beside(table);
        table.moves(Way::of(&self.laid.above_text), self.page(), Does::Scroll);
        table.terminal(Some(Does::Press(Stop::Back)));
        table.row("?", &[letter('?')], "Keys", Does::Keys);
    }

    fn evidence_keys(&self, table: &mut Table) {
        let Some(open) = &self.evidence else {
            return;
        };
        let item = self.item();
        if let Some(word) = item
            .and_then(|item| item.does.as_ref())
            .map(|does| self.item_word(does))
        {
            table.row("Enter", &[key(KeyCode::Enter)], word, Does::Item);
        }
        let marked = item.is_some_and(|item| item.mark.is_some());
        if let (Some(place), Some(quoting)) = (self.quoted(), self.window.quoting()) {
            table.row("n", &[letter('n')], quoting.words(&place), Does::Quote);
        }
        if marked {
            table.row("a", &[letter('a')], ASK_ABOUT_THIS, Does::AskAbout);
        } else {
            table.list("a", &[letter('a')], "Side chat", Does::SideChat);
        }
        let (first, last) = (self.sheet.first(), self.sheet.last());
        if first < last {
            table.add(Shown::RowAlone, "↑↓", &[], "Move", Does::Line(ONE));
        }
        let page = isize::try_from(self.sheet.height.saturating_sub(1).max(1)).unwrap_or(ONE);
        let way = Way {
            back: open.on > first,
            on: open.on < last,
        };
        table.moves(way, page, Does::Line);
        if matches!(&open.about, About::File { .. } | About::Step { .. }) {
            if way.back {
                table.list(
                    "Shift+↑",
                    &[shift(KeyCode::Up)],
                    "Choose more up",
                    Does::Extend(-ONE),
                );
            }
            if way.on {
                table.list(
                    "Shift+↓",
                    &[shift(KeyCode::Down)],
                    "Choose more down",
                    Does::Extend(ONE),
                );
            }
        }
        self.beside_keys(table, &open.about, marked);
        // The box stands beside what is read, with its digits.
        self.option_keys(table, false);
        self.leeway_key(table, Shown::List);
        if self.file_of_the_evidence().is_some() {
            table.list("e", &[letter('e')], "Open in $EDITOR", Does::OpenFile);
        }
        if open.about == About::Record(Section::Receipt) && self.reads.receipt.here.is_some() {
            table.list("v", &[letter('v')], "Verify", Does::Verify);
        }
        if open.from.is_some() {
            table.row("Esc", &[key(KeyCode::Esc)], "One line", Does::DropRange);
        } else {
            table.row("Esc", &[key(KeyCode::Esc)], "Close", Does::CloseEvidence);
        }
        let chat = self.window.side_chat_is_open();
        let word = if chat {
            "To the side chat"
        } else {
            "To the run"
        };
        table.list("Tab", &[key(KeyCode::Tab)], word, Does::Next);
        table.list(
            "Shift+Tab",
            &[key(KeyCode::BackTab), shift(KeyCode::Tab)],
            "To the run",
            Does::Previous,
        );
        if !matches!(open.about, About::Record(_)) {
            table.list("r", &[letter('r')], "Record", Does::Record);
        }
        if self.writing().is_some() {
            table.list("m", &[letter('m')], "Write", Does::Write);
        }
        self.decision_key(table);
        self.usage_key(table);
        table.everywhere();
        table.terminal(Some(Does::CloseEvidence));
    }

    /// `marked` is whether the cursor is on a line that can be quoted, whose own keys fill the row.
    fn beside_keys(&self, table: &mut Table, about: &About, marked: bool) {
        let beside = self.beside_the_evidence();
        let Some(at) = beside.iter().position(|held| held == about) else {
            return;
        };
        let before = at.checked_sub(1).and_then(|at| beside.get(at));
        if before.is_some() {
            table.list(
                "[ ←",
                &[letter('['), key(KeyCode::Left)],
                "Previous",
                Does::Beside(-ONE),
            );
        }
        if beside.get(at + 1).is_some() {
            let chords = [letter(']'), key(KeyCode::Right)];
            let shown = if marked { Shown::List } else { Shown::Row };
            table.add(shown, "] →", &chords, "Next", Does::Beside(ONE));
        }
    }

    fn chat_keys(&self, table: &mut Table) {
        let on = &self.chat_on;
        let asks = self.window.chat_box();
        match on {
            Stop::ChatText => {
                if asks.can_ask {
                    table.row(
                        "Enter",
                        &[key(KeyCode::Enter)],
                        "Ask",
                        Does::Press(Stop::ChatText),
                    );
                }
                if self.texts.question.is_empty() && !asks.suggestions.is_empty() {
                    table.row("↑", &[key(KeyCode::Up)], "Suggestions", Does::Previous);
                }
                table.list("Ctrl+N", &[ctrl('n')], "New line", Does::NewLine);
            }
            Stop::Suggestion(_) => {
                table.row(
                    "Enter",
                    &[key(KeyCode::Enter)],
                    "Ask",
                    Does::Press(on.clone()),
                );
                table.row("↑", &[key(KeyCode::Up)], "Previous", Does::Previous);
                table.row("↓", &[key(KeyCode::Down)], "Next", Does::Next);
            }
            on => {
                if let Some(word) = self.word_of(on) {
                    table.row(
                        "Enter",
                        &[key(KeyCode::Enter)],
                        word,
                        Does::Press(on.clone()),
                    );
                }
            }
        }
        table.list(
            "Shift+Tab",
            &[key(KeyCode::BackTab), shift(KeyCode::Tab)],
            "Previous",
            Does::Previous,
        );
        let last = self.chat_stops().last() == Some(on);
        let word = if last { "To the run" } else { "Next" };
        table.row("Tab", &[key(KeyCode::Tab)], word, Does::Next);
        let (way, page) = (Way::of(&self.laid.chat), self.page());
        if way.back {
            table.list(
                "PgUp",
                &[key(KeyCode::PageUp)],
                "A page up",
                Does::Scroll(-page),
            );
        }
        if way.on {
            table.list(
                "PgDn",
                &[key(KeyCode::PageDown)],
                "A page down",
                Does::Scroll(page),
            );
        }
        table.row(
            "Esc",
            &[key(KeyCode::Esc)],
            "Back to the run",
            Does::CloseChat,
        );
        table.terminal(Some(Does::CloseChat));
    }

    /// What Enter does on `stop`, or `None` when it does nothing at this time.
    fn word_of(&self, stop: &Stop) -> Option<Cow<'static, str>> {
        let open = |open: bool| Cow::from(if open { "Close" } else { "Open" });
        let words = |words: &'static str| Some(Cow::from(words));
        match stop {
            Stop::Route(step) => self.window.entry_of(step).and_then(|_| words("Go to it")),
            Stop::Checkpoint => words(RESUME_FROM_CHECKPOINT),
            Stop::OtherRun(_) => words("Open the run"),
            Stop::Words(entry) => {
                let whole = self.is_open(&Fold::Words(entry.clone()), false);
                words(if whole { "Show less" } else { "Show it whole" })
            }
            Stop::Files(entry) => {
                let whole = self.is_open(&Fold::Files(entry.clone()), false);
                words(if whole { "Show fewer" } else { "Show them all" })
            }
            Stop::Row(id) => self.is_row_open(id).map(open),
            Stop::Visits(id) => Some(open(self.is_open(&Fold::Visits(id.clone()), false))),
            Stop::FurtherBack(_) => words("Read further back"),
            Stop::Relay(at) => {
                let says_why = self.is_open(&Fold::Relay(at.clone()), false);
                words(if says_why { "Close" } else { "Why it changed" })
            }
            Stop::TakesOver { .. } => words(CHOOSE_WHO_TAKES_OVER),
            Stop::Tools(session, call) => {
                let fold = Fold::Tools(session.clone(), *call);
                Some(open(self.is_open(&fold, self.rests_open(session, *call))))
            }
            Stop::Call(session, call) => {
                let fold = Fold::Call(session.clone(), *call);
                Some(open(self.is_open(&fold, false)))
            }
            Stop::PlanRound(entry) => {
                let held = self.held_open.contains(entry);
                Some(open(self.is_open(&Fold::Round(entry.clone()), held)))
            }
            Stop::PlanPart { .. } => words("Go to it"),
            Stop::PlanPlace {
                entry,
                block,
                place,
                nth,
            } => {
                if matches!(place.part, Part::Step { .. }) {
                    return words("Open");
                }
                let place = self.quoted_place(entry, block, (place, *nth))?;
                let quotes = self.window.quoting().map(|it| it.words(&place).into());
                quotes.or_else(|| words(ASK_ABOUT_THIS))
            }
            Stop::PlanLink {
                entry, block, to, ..
            } => match to {
                PlanTarget::Block { .. } => words("Go to it"),
                PlanTarget::Evidence { .. } => {
                    let named = self.name_of_the_sources(entry, block);
                    named.map(Cow::from).or_else(|| words("Open"))
                }
                PlanTarget::Note { .. } => match self.note_of_the_link(entry, to)? {
                    NoteOn::Offered => self.label_of_the_link(entry, block, to).map(Cow::from),
                    NoteOn::Held => words("Remove"),
                },
            },
            Stop::Finding { .. }
            | Stop::File { .. }
            | Stop::Warning(_)
            | Stop::Receipt
            | Stop::OpenNote(_)
            | Stop::Place(_) => words("Open"),
            Stop::SendAgain(_) => words(SEND_AGAIN),
            Stop::TakeBack(_) => words(TAKE_BACK),
            Stop::Question { .. } => words("Write the answer"),
            Stop::Value { chosen, .. } => words(if *chosen { "Take it back" } else { "Choose" }),
            Stop::Answer(_) => words(ANSWER),
            Stop::ReadOn => {
                let ends = self.laid.above_text.ends();
                words(if ends { "Back to its start" } else { "Read on" })
            }
            Stop::OtherDecision(_) => words("The next decision"),
            Stop::Leeway => {
                self.writing()?.leeway.as_ref()?;
                words(if self.ways().is_empty() {
                    CHANGE_FOR_THIS_PLAN
                } else {
                    "Close"
                })
            }
            Stop::Way(choice) => {
                let way = self.ways().iter().find(|way| way.choice == *choice)?;
                let works = !way.picked && way.blocked.is_none();
                works.then_some(Cow::from("Set"))
            }
            Stop::RemoveNote(_) | Stop::DropQuote | Stop::DropAbout => words("Remove"),
            Stop::KeepNote => words("Keep note"),
            Stop::Amount | Stop::LimitAmount => words("Change the amount"),
            Stop::Text => words("Write"),
            Stop::Recipient | Stop::Cap | Stop::Node => words("Choose another"),
            Stop::Model => self.has_a_pill().then_some(Cow::from("Choose another")),
            Stop::Button(press) => {
                let writing = self.writing()?;
                let mut buttons = writing.buttons.iter();
                let button = buttons.find(|button| button.press == *press)?;
                let asks_again = matches!(press, Press::Option(_));
                let works = writing.off.is_none() && (button.off.is_none() || asks_again);
                works.then(|| button.label.clone().into())
            }
            Stop::ReadAgain => words(READ_AGAIN),
            Stop::Accept => {
                let asks = self.confirmation()?.acknowledge.as_ref()?;
                words(if asks.accepted { "Uncheck" } else { "Check" })
            }
            Stop::Confirm => self.confirmation().map(|open| open.confirm.clone().into()),
            Stop::Back => words("Back"),
            Stop::Cite { .. } => words("Go to it"),
            Stop::UseDraft(id) => self.exchange(*id)?.draft.map(Cow::from),
            Stop::CopyAnswer(_) => words("Copy"),
            Stop::EndAnswer => words("Stop"),
            Stop::AskAgain(_) => words("Ask again"),
            Stop::Suggestion(_) | Stop::ChatText => words("Ask"),
        }
    }

    fn item_word(&self, does: &ItemAct) -> Cow<'static, str> {
        match does {
            ItemAct::Fold { open, .. } => if *open { "Open" } else { "Close" }.into(),
            ItemAct::EventsFurtherBack => "Read further back".into(),
            ItemAct::NextStep => "Another step".into(),
            ItemAct::NextKind => "Another kind".into(),
            ItemAct::Verify => "Verify".into(),
            ItemAct::TryAgain => "Try again".into(),
            ItemAct::Press(stop) => self.word_of(stop).unwrap_or("Open".into()),
            ItemAct::Copy { .. } => "Copy".into(),
            ItemAct::SaveReceipt => "Save".into(),
            ItemAct::Open(_) => "Open".into(),
            ItemAct::Entry(_) => "Go to it".into(),
            ItemAct::CompareInHealth => "Open".into(),
        }
    }

    /// The file on display and the line the cursor is on, for the person's editor.
    fn file_of_the_evidence(&self) -> Option<Wants> {
        let About::File { path } = &self.evidence.as_ref()?.about else {
            return None;
        };
        let mark = self.item().and_then(|item| item.mark.as_ref());
        Some(Wants::OpenFile {
            path: path.clone(),
            line: mark.filter(|mark| !mark.removed).and_then(|mark| mark.line),
        })
    }

    /// Does what `event` does where the person is, as of `now`. `held` says that it comes so soon
    /// after the same key that nobody has to have pressed it again.
    pub(crate) fn key(
        &mut self,
        event: KeyEvent,
        held: bool,
        now: yunta_domain::id::Timestamp,
    ) -> Turn {
        self.now = now;
        self.says = None;
        self.comes_to = None;
        let settled = self.settle();
        let keys = self.keys();
        let entry = keys
            .into_iter()
            .find(|entry| entry.chords.iter().any(|chord| chord.is(event)));
        let turn = match entry {
            Some(entry) if held && entry.does.acts() => {
                self.says = Some(TOO_SOON.to_string());
                Turn::default()
            }
            Some(entry) => self.does(entry.does),
            None => match self.models() {
                Some(_) if held => {
                    self.says = Some(TOO_SOON.to_string());
                    Turn::default()
                }
                Some(models) => {
                    let step = self.model_keys.press(event, &as_open(&models));
                    self.step_in_the_models(step)
                }
                None => self.type_in(event),
            },
        };
        settled.and(turn)
    }

    fn type_in(&mut self, event: KeyEvent) -> Turn {
        let typed = matches!(event.code, KeyCode::Char(_))
            && !event.modifiers.contains(KeyModifiers::CONTROL)
            && !event.modifiers.contains(KeyModifiers::ALT);
        if self.keyboard == Keyboard::Chat && self.picking.is_none() && typed {
            self.chat_on = Stop::ChatText;
        }
        let Some(field) = self.field() else {
            return Turn::default();
        };
        let wrap = match field {
            Stop::Text => Some(self.laid.text_cells),
            Stop::ChatText => Some(self.laid.chat_cells),
            _ => None,
        };
        let pressed = self
            .buffer(&field)
            .is_some_and(|text| text.press(event, wrap.map(|cells| cells.max(1))));
        if pressed {
            self.written(&field)
        } else {
            Turn::default()
        }
    }

    fn does(&mut self, does: Does) -> Turn {
        match does {
            Does::Next => self.step(1),
            Does::Previous => self.step(-1),
            Does::Press(stop) => return self.press(stop),
            Does::Button(press) => return self.press_button(press),
            Does::Scroll(by) => self.scroll(by),
            Does::ToTheStart => self.go_to_the_start(),
            Does::ToTheEnd => self.go_to_the_end(),
            Does::Write => {
                if self.writing().is_some() {
                    self.write();
                }
            }
            Does::Done => return self.end_the_field(),
            Does::StopWriting => self.writes = false,
            Does::NewLine => {
                if let Some(field) = self.field() {
                    if let Some(text) = self.buffer(&field) {
                        text.insert_break();
                    }
                    return self.written(&field);
                }
            }
            Does::EditText => return Turn::wants(Wants::EditText),
            Does::SideChat => return self.act(Action::Chat(ChatAct::Open)),
            Does::CloseChat => {
                self.chat_on = Stop::ChatText;
                self.keyboard = Keyboard::Run;
                return self.act(Action::Chat(ChatAct::Close));
            }
            Does::Record => {
                return self.open_evidence(Evidence::new(About::Record(Section::Events)));
            }
            Does::ToTheDecision(decision) => return self.go_to_decision(decision),
            Does::ToTheQuestion => return self.go_to_the_question_left(),
            Does::TurnToolsOver => return self.turn_the_tools_over(),
            Does::Pick(act) => return self.pick(act, self.now),
            Does::ReadOn => self.scroll(self.page()),
            Does::Item => return self.press_item(),
            Does::Verify => return self.verify(),
            Does::Line(by) => self.move_line(by, false),
            Does::Extend(by) => self.move_line(by, true),
            Does::Quote => {
                if let Some(quoted) = self.quoted() {
                    return self.act(Action::Quote(quoted));
                }
            }
            Does::AskAbout => {
                if let Some(quoted) = self.quoted() {
                    return self.act(Action::Chat(ChatAct::About(quoted)));
                }
            }
            Does::Part(by) => self.go_to_the_part_beside(by),
            Does::OpenFile => {
                if let Some(wants) = self.file_of_the_evidence() {
                    return Turn::wants(wants);
                }
            }
            Does::Beside(by) => return self.step_beside(by),
            Does::CloseEvidence => return self.close_evidence(),
            Does::DropRange => {
                if let Some(open) = &mut self.evidence {
                    open.from = None;
                }
            }
            Does::ToListItem(by) => {
                if let Some(picking) = &mut self.picking {
                    let last = picking.rows.len().saturating_sub(1);
                    picking.at = picking.at.saturating_add_signed(by).min(last);
                }
            }
            Does::TakeListItem => return self.take_the_pick(),
            Does::CloseList => self.picking = None,
            Does::CloseModels => return self.close_the_models(),
            Does::Amount(by) => return self.choose_the_amount_beside(by),
            Does::Way(by) => self.go_to_the_way_beside(by),
            Does::Usage(act) => return self.act(Action::Usage(act)),
            Does::Leave => return Turn::wants(Wants::Out),
            Does::Inbox => return Turn::wants(Wants::Inbox),
            Does::Palette => return Turn::wants(Wants::Palette),
            Does::Keys => return Turn::wants(Wants::Keys),
            Does::Suspend => return Turn::wants(Wants::Suspend),
            Does::Quit => return Turn::wants(Wants::Quit),
        }
        Turn::default()
    }

    fn go_to_the_start(&mut self) {
        if let (Keyboard::Evidence, Some(open)) = (self.keyboard, &mut self.evidence) {
            open.from = None;
            open.on = self.sheet.first();
            self.keeps_in_view = true;
            return;
        }
        self.scroll(isize::MIN);
    }

    fn go_to_the_end(&mut self) {
        if let (Keyboard::Evidence, Some(open)) = (self.keyboard, &mut self.evidence) {
            open.from = None;
            open.on = self.sheet.last();
            self.keeps_in_view = true;
            return;
        }
        if self.reads_the_box() {
            self.desk_top = self.laid.above_text.last_top();
            return;
        }
        self.on = None;
        self.follow();
    }

    /// Enter in a field of one line: its words are in, and what follows it is next.
    fn end_the_field(&mut self) -> Turn {
        self.writes = false;
        if self.on == Some(Stop::LimitAmount) {
            self.on = Some(Stop::Confirm);
            self.keeps_in_view = true;
        } else {
            self.step(1);
        }
        Turn::default()
    }

    /// Whether the digits of the options press them where the person is. Where they write, a digit
    /// is a letter.
    pub(crate) fn digits_answer(&self) -> bool {
        !self.writes && self.keyboard != Keyboard::Chat
    }

    pub(crate) fn digit_of(&self, press: &Press) -> Option<char> {
        let WritingBox::Writing(writing) = &self.desk else {
            return None;
        };
        let mut options = numbered(writing).into_iter();
        let (_, digit) = options.find(|(button, _)| button.press == *press)?;
        Some(digit)
    }
}

/// The options of `writing` with the digit that presses each. They count as the decision names
/// them, so `1` goes forward here as it does on the command line, though that one stands last.
fn numbered(writing: &Writing) -> Vec<(&Button, char)> {
    let options = writing.buttons.iter().rev();
    let options = options.filter(|button| matches!(button.press, Press::Option(_)));
    options.zip('1'..='9').collect()
}
