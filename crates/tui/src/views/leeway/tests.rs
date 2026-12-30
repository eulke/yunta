//! The control as a person works it: by the keys, against what the daemon answers for the layer it
//! holds, and read back from what the terminal shows.

use ratatui::buffer::{Buffer, Cell};
use serde_json::json;
use surco_term::{ColorDepth, GlyphSet};
use surco_tokens::Theme;
use surco_tty::{KeyCode, KeyEvent, KeyModifiers};
use yunta_domain::config::{parse_config, ConfigLayer, ConfigScope};
use yunta_domain::outside_plan::OutsidePlan;
use yunta_domain::path_pattern::PathPattern;
use yunta_domain::settings::layered_form;
use yunta_protocol::methods::Role;
use yunta_protocol::views::ProjectView;

use super::super::tests::pictures::{hold, popup, position, Picture};
use super::*;
use crate::intent::{Effect, News, SettingsScope};
use crate::state::ScreenId;
use crate::views::render_app_to_buffer;

const TITLE: &str = "When a step needs something outside the plan";
const GO_ON: &str = "Go on and say so";
const ASK_SOME: &str = "Ask first in some cases";
const ASK: &str = "Always ask first";
const NEVER: &str = "Stay inside the plan";
const NEEDS: &str = "Name a place or a number of files.";
const FLOOR: &str = "Your organization picked “Always ask first”. Here you can only be stricter.";
const STRICTER: &str = "This project is stricter, and the strictest wins.";

/// Rows for the whole control under the list, so a test reads all of it at once.
const TALL: u16 = 44;

/// More presses than the control has lines, so a walk that never ends fails.
const MOST_STOPS: usize = 20;

fn source(said: &str) -> String {
    match said {
        "" => "version: 1\n".to_owned(),
        said => format!("version: 1\npermissions: {{ outside_plan: {said} }}\n"),
    }
}

fn choice(said: &str) -> OutsidePlan {
    said.parse().expect("a choice")
}

/// The settings of a person on a terminal, and the layers the daemon reads beside theirs.
struct Desk {
    app: TuiApp,
    organization: Option<ConfigLayer>,
    project: Option<OutsidePlan>,
    /// The project each question to the daemon named.
    named: Vec<Option<String>>,
}

impl Desk {
    /// Of a person who says `own` under an organization that says `above`, with the cursor on the
    /// field.
    fn of(own: &str, above: &str) -> Self {
        let mut app = TuiApp::new();
        app.connected_role = Some(Role::Admin);
        app.connection.connected = true;
        app.screen = ScreenId::Settings;
        app.settings_scope = SettingsScope::Person;
        let above = Some(above).filter(|above| !above.is_empty());
        let layer = |said| parse_config(&source(said), ConfigScope::Organization);
        let mut desk = Self {
            app,
            organization: above.map(|said| layer(said).expect("a layer")),
            project: None,
            named: Vec::new(),
        };
        desk.hear(News::ConfigLoaded {
            scope: Some(SettingsScope::Person),
            source: source(own),
            revision: Some("rev".into()),
            req_id: 0,
        });
        desk.app.notice = None;
        desk.types("/outside_plan");
        desk.press(KeyCode::Enter);
        desk
    }

    fn open(own: &str, above: &str) -> Self {
        let mut desk = Self::of(own, above);
        desk.press(KeyCode::Enter);
        desk
    }

    fn hear(&mut self, news: News) {
        let effects = self.app.apply_news(news);
        self.answer(effects);
    }

    fn answer(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            if let Effect::PreviewSettings {
                source, project, ..
            } = &effect
            {
                self.named.push(project.clone());
                let beside = self.project.as_ref().filter(|_| project.is_some());
                let above = self.organization.clone().into_iter().collect();
                let scope = ConfigScope::Person;
                let form = layered_form(source, scope, &[], above, beside, |_| {});
                let form = json!(form.expect("the draft stays a configuration"));
                self.hear(effect.decode_response(form));
            }
        }
    }

    fn press(&mut self, code: KeyCode) {
        let effects = self.app.handle_key(KeyEvent::plain(code), false).effects;
        self.answer(effects);
    }

    fn types(&mut self, text: &str) {
        for letter in text.chars() {
            self.press(KeyCode::Char(letter));
        }
    }

    /// What a person sees, in so many cells.
    fn grid(&mut self, size: (u16, u16), theme: &TuiTheme) -> Buffer {
        self.app.on_resize(size.0, size.1);
        render_app_to_buffer(&mut self.app, size.0, size.1, theme)
    }

    /// The rows of the control, without its frame.
    fn rows(&mut self) -> Vec<String> {
        let theme = TuiTheme::plain_unicode();
        let grid = self.grid((110, TALL), &theme);
        let Some(area) = popup(&grid, TITLE, &theme) else {
            panic!("the control is open:\n{}", text_of(&grid));
        };
        let row = |y: u16| {
            let cells = area.left() + 1..area.right() - 1;
            let symbols = cells.filter_map(|x| grid.cell((x, y)).map(Cell::symbol));
            symbols.collect::<String>().trim_end().to_owned()
        };
        (area.top() + 1..area.bottom() - 1).map(row).collect()
    }

    fn shows(&mut self, words: &str) -> bool {
        self.rows().iter().any(|row| row.contains(words))
    }

    /// The row the cursor is on, without its sign.
    fn on(&mut self) -> String {
        let rows = self.rows();
        let on: Vec<&String> = rows.iter().filter(|row| row.contains('▸')).collect();
        let [on] = on.as_slice() else {
            panic!("one line has the cursor:\n{}", rows.join("\n"));
        };
        on.replacen('▸', "", 1).trim().to_owned()
    }

    fn goes_to(&mut self, words: &str) {
        self.press(KeyCode::Home);
        for _ in 0..MOST_STOPS {
            if self.on().contains(words) {
                return;
            }
            self.press(KeyCode::Down);
        }
        panic!("no line says {words}:\n{}", self.rows().join("\n"));
    }

    fn picks(&mut self, name: &str) {
        self.goes_to(name);
        self.press(KeyCode::Enter);
    }

    /// Writes `another` where `place` was.
    fn writes_over(&mut self, place: &str, another: &str) {
        self.picks(place);
        let clear = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        let effects = self.app.handle_key(clear, false).effects;
        self.answer(effects);
        self.app.handle_paste(another);
        self.press(KeyCode::Enter);
    }

    /// The option with the sign of the one picked.
    fn picked(&mut self) -> Option<&'static str> {
        let rows = self.rows();
        let names = [GO_ON, ASK_SOME, ASK, NEVER].into_iter();
        let picked =
            names.filter(|name| rows.iter().any(|row| row.contains(&format!("●  {name}"))));
        let picked: Vec<&str> = picked.collect();
        assert!(picked.len() < 2, "{picked:?}");
        picked.first().copied()
    }

    /// The places under the option picked, and the count of files when there is one.
    fn cases(&mut self) -> Vec<String> {
        let view = self.view();
        let rows = self.rows();
        let Some(way) = view.with_cases() else {
            assert!(!self.shows("in one step") && !self.shows(" these places"));
            return Vec::new();
        };
        let places = way.places.iter().flat_map(|list| &list.places);
        let mut cases: Vec<String> = places.map(ToString::to_string).collect();
        let most = way.files.as_ref().and_then(|files| files.most);
        cases.extend(most.map(|most| format!("Or past [ {most} ]")));
        for case in &cases {
            assert!(
                rows.iter().any(|row| row.contains(case)),
                "{case}: {rows:?}"
            );
        }
        cases
    }

    fn view(&self) -> LeewayView {
        let fields = &self.app.config_state(SettingsScope::Person).fields;
        fields.leeway().expect("the control")
    }

    /// What the layer says, as whoever reads its file has it.
    fn written(&self) -> Option<OutsidePlan> {
        let source = &self.app.config_state(SettingsScope::Person).source;
        let form = yunta_domain::settings::form(source, ConfigScope::Person, &[], None);
        let said = form.expect("a configuration").values;
        let said = said.get("permissions")?.get("outside_plan")?.clone();
        Some(serde_json::from_value(said).expect("a choice"))
    }

    /// Saves, and returns the file it asks the daemon to write.
    fn saves(&mut self) -> Option<String> {
        // Out of a line being written, and out of the control.
        for _ in 0..2 {
            if self.app.editing_settings {
                self.press(KeyCode::Esc);
            }
        }
        let key = KeyEvent::plain(KeyCode::Char('w'));
        let effects = self.app.handle_key(key, false).effects;
        effects.into_iter().find_map(|effect| match effect {
            Effect::CheckConfig { source, .. } => Some(source),
            _ => None,
        })
    }
}

fn text_of(grid: &Buffer) -> String {
    let rows = grid.content.chunks(usize::from(grid.area.width));
    let rows = rows.map(|row| row.iter().map(Cell::symbol).collect::<String>());
    rows.collect::<Vec<_>>().join("\n")
}

/// What a person does in a layer that says `own`, and what it comes to.
struct Form {
    own: &'static str,
    does: fn(&mut Desk),
    /// What the file says then.
    value: &'static str,
    picked: &'static str,
    cases: &'static [&'static str],
}

/// Every form the choice has is picked and written in the control, saved, and read back from the
/// file it was saved in.
///
/// Reached by: `crates/domain/src/settings/leeway.rs`, `crates/domain/src/outside_plan.rs`
#[test]
fn each_form_of_the_choice_is_written_and_reads_back() {
    let forms = [
        Form {
            own: "never",
            does: |it| it.picks(GO_ON),
            value: "go_on",
            picked: GO_ON,
            cases: &[],
        },
        Form {
            own: "never",
            does: |it| it.picks(ASK),
            value: "ask",
            picked: ASK,
            cases: &[],
        },
        Form {
            own: "ask",
            does: |it| it.picks(NEVER),
            value: "never",
            picked: NEVER,
            cases: &[],
        },
        // Two places and a count. What is around a place and what is no digit stay out.
        Form {
            own: "ask",
            does: |it| {
                it.picks(ASK_SOME);
                it.types("migrations/**");
                it.press(KeyCode::Enter);
                it.picks("Add a place");
                it.types(" src/billing/** ");
                it.press(KeyCode::Enter);
                it.picks("Or past");
                it.types("4x");
                it.press(KeyCode::Enter);
            },
            value: "{ask_in: [migrations/**, src/billing/**], ask_after_files: 4}",
            picked: ASK_SOME,
            cases: &["migrations/**", "src/billing/**", "Or past [ 4 ]"],
        },
        // The count alone, once its only place is out.
        Form {
            own: "{ask_in: [migrations/**], ask_after_files: 4}",
            does: |it| {
                it.goes_to("migrations/**");
                it.press(KeyCode::Char('x'));
            },
            value: "{ask_after_files: 4}",
            picked: ASK_SOME,
            cases: &["Or past [ 4 ]"],
        },
        // Another place where one was.
        Form {
            own: "{ask_in: [migrations/**, docs/**]}",
            does: |it| it.writes_over("migrations/**", "db/**"),
            value: "{ask_in: [db/**, docs/**]}",
            picked: ASK_SOME,
            cases: &["db/**", "docs/**"],
        },
        // The place that another line has: one of them stays.
        Form {
            own: "{ask_in: [migrations/**, docs/**]}",
            does: |it| it.writes_over("migrations/**", "docs/**"),
            value: "{ask_in: [docs/**]}",
            picked: ASK_SOME,
            cases: &["docs/**"],
        },
        Form {
            own: "ask",
            does: |it| {
                it.picks("Except in some places");
                it.types("docs/**");
                it.press(KeyCode::Enter);
            },
            value: "{go_on_in: [docs/**]}",
            picked: ASK,
            cases: &["docs/**"],
        },
        // Asking everywhere but in no place is asking everywhere.
        Form {
            own: "{go_on_in: [docs/**]}",
            does: |it| {
                it.press(KeyCode::Char('e'));
                assert_eq!(it.on(), "docs/**", "`e` goes to the places");
                it.press(KeyCode::Char('x'));
            },
            value: "ask",
            picked: ASK,
            cases: &[],
        },
    ];
    for form in forms {
        let name = format!("{} from {}", form.value, form.own);
        let mut desk = Desk::open(form.own, "");
        (form.does)(&mut desk);
        assert_eq!(desk.written(), Some(choice(form.value)), "{name}");
        let saved = desk.saves().expect("it is saved");
        let mut back = Desk::of("", "");
        back.hear(News::ConfigLoaded {
            scope: Some(SettingsScope::Person),
            source: saved,
            revision: Some("next".into()),
            req_id: 1,
        });
        back.press(KeyCode::Enter);
        assert_eq!(back.picked(), Some(form.picked), "{name}");
        assert_eq!(back.cases(), form.cases, "{name}");
        assert!(back.shows("Set here"), "{name}");
    }
}

/// One option under a stricter layer keeps its place, the keys get to it, and it says why nobody
/// picks it. Only the stricter one is written.
///
/// Reached by: `crates/domain/src/settings/leeway.rs`, `crates/domain/src/outside_plan.rs`
#[test]
fn an_option_a_stricter_layer_closes_says_why_and_is_not_picked() {
    let mut desk = Desk::open("", "ask");
    assert!(desk.shows("From your organization"));
    assert_eq!(desk.picked(), Some(ASK));
    assert_eq!(desk.cases(), Vec::<String>::new());
    let why = |desk: &mut Desk| {
        let said = desk.rows().join(" ");
        let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
        said.matches(FLOOR).count()
    };
    assert_eq!(why(&mut desk), 1, "the control says who is stricter");
    for name in [GO_ON, ASK_SOME] {
        desk.goes_to(name);
        assert_eq!(why(&mut desk), 2, "{name} says it where the keys are");
        desk.press(KeyCode::Enter);
        assert_eq!(desk.picked(), Some(ASK), "{name}");
        assert_eq!(desk.written(), None, "{name}");
    }
    desk.picks(NEVER);
    assert_eq!(desk.written(), Some(OutsidePlan::Never));
    assert!(desk.shows("Set here"));
}

/// Until the daemon answers for the new draft, the control goes on saying what it said of the other
/// layers: an option they close does not open for the time of an answer.
#[test]
fn an_edit_opens_no_option_while_the_daemon_answers() {
    let mut desk = Desk::open("", "ask");
    desk.goes_to(NEVER);
    let effects = desk.app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
    assert_eq!(desk.picked(), Some(NEVER));
    assert!(desk.shows("Your organization picked"));
    desk.goes_to(GO_ON);
    let more = desk.app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
    assert!(more.effects.is_empty());
    assert_eq!(desk.written(), Some(OutsidePlan::Never));
    desk.answer(effects.effects);
    assert_eq!(desk.picked(), Some(NEVER));
    let reset = desk
        .app
        .handle_key(KeyEvent::plain(KeyCode::Char('r')), false);
    assert_eq!(desk.written(), None);
    assert_eq!(desk.picked(), Some(ASK));
    desk.answer(reset.effects);
    assert_eq!(desk.picked(), Some(ASK));
}

/// Before the daemon says what the other layers have, no option reads as the one in force.
#[test]
fn nothing_reads_as_picked_before_the_daemon_answers() {
    let mut desk = Desk::of("", "never");
    let news = News::ConfigLoaded {
        scope: Some(SettingsScope::Person),
        source: source(""),
        revision: Some("next".into()),
        req_id: 1,
    };
    let asked = desk.app.apply_news(news);
    desk.press(KeyCode::Enter);
    assert_eq!(desk.picked(), None);
    desk.answer(asked);
    assert_eq!(desk.picked(), Some(NEVER));
}

/// A person's settings belong to no project, so the terminal names the one they look at. Without
/// its name the daemon cannot tell them that the project is stricter.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/tui/src/state/new_run.rs`
#[test]
fn a_person_reads_that_the_project_they_look_at_is_stricter() {
    let mut desk = Desk::open("go_on", "");
    desk.project = Some(OutsidePlan::Never);
    assert!(!desk.shows(STRICTER));
    let shop = json!({ "name": "shop", "has_config": true, "base": "main", "branches": [], "uncommitted_files": 0 });
    let shop: ProjectView = serde_json::from_value(shop).expect("a project");
    desk.hear(News::ProjectLoaded {
        project: None,
        view: shop,
    });
    assert_eq!(desk.named.last(), Some(&Some("shop".to_owned())));
    assert!(desk.shows(STRICTER));
    desk.press(KeyCode::Esc);
    let list = text_of(&desk.grid((110, TALL), &TuiTheme::plain_unicode()));
    assert!(list.contains(STRICTER), "{list}");
}

/// An option that means nothing without a case stays picked while a person names one, and is not
/// saved until they do.
///
/// Reached by: `crates/domain/src/settings/leeway.rs`
#[test]
fn an_option_that_lacks_its_case_says_so_and_is_not_saved() {
    let mut desk = Desk::open("ask", "");
    desk.picks(ASK_SOME);
    assert_eq!(desk.on(), "docs/**", "it goes on to its first place");
    desk.press(KeyCode::Enter);
    assert_eq!(desk.picked(), Some(ASK_SOME));
    assert!(desk.shows(NEEDS));
    assert_eq!(
        desk.written(),
        Some(choice("ask")),
        "the file keeps its own"
    );
    assert_eq!(desk.saves(), None);
    let said = desk.app.notice.clone().unwrap_or_default();
    assert_eq!(said, format!("{TITLE}: {NEEDS}"));
    let list = text_of(&desk.grid((110, TALL), &TuiTheme::plain_unicode()));
    assert!(list.contains(&format!("{ASK_SOME} {NEEDS}")), "{list}");

    desk.press(KeyCode::Enter);
    desk.picks("Or past");
    desk.types("0");
    desk.press(KeyCode::Enter);
    assert!(desk.shows("Enter at least 1."));
    assert!(desk.shows(NEEDS), "nothing is kept of a count of none");
    desk.press(KeyCode::Backspace);
    desk.types("9");
    desk.press(KeyCode::Enter);
    assert!(!desk.shows(NEEDS));
    assert_eq!(desk.written(), Some(choice("{ask_after_files: 9}")));
    desk.goes_to("Or past");
    desk.press(KeyCode::Char('x'));
    assert!(desk.shows(NEEDS), "it lacks one again");
    assert_eq!(desk.saves(), None);
}

/// A line that is no place inside the project says why under it, and the file does not change.
///
/// Reached by: `crates/domain/src/path_pattern.rs`
#[test]
fn a_place_that_is_none_says_why_and_is_not_written() {
    let mut desk = Desk::open("{ask_in: [migrations/**]}", "");
    let before = desk.written();
    desk.picks("Add a place");
    desk.types("../other");
    desk.press(KeyCode::Enter);
    let why = PathPattern::parse("../other").expect_err("it leaves the project");
    let said = desk.rows().join(" ");
    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(said.contains(&why), "{said}");
    assert_eq!(desk.written(), before);
    desk.press(KeyCode::Esc);
    assert_eq!(desk.on(), "Add a place");
    assert_eq!(desk.cases(), ["migrations/**"]);
}

#[test]
fn a_reset_goes_back_to_what_the_others_say() {
    for own in ["{ask_in: [migrations/**]}", "never"] {
        let mut desk = Desk::open(own, "");
        assert!(desk.shows("Set here"));
        desk.press(KeyCode::Char('r'));
        assert_eq!(desk.written(), None);
        assert!(desk.shows("Not set here"));
        assert_eq!(desk.picked(), Some(GO_ON));
        assert_eq!(desk.cases(), Vec::<String>::new());
    }
}

/// One that lacks its case is not in the file, and leaves with the same keys: `r` in the control
/// and `x` in the list, as any other field.
#[test]
fn a_reset_leaves_no_option_without_its_case() {
    for in_the_list in [false, true] {
        for own in ["", "never"] {
            let mut desk = Desk::open(own, "");
            desk.picks(ASK_SOME);
            desk.press(KeyCode::Esc);
            if in_the_list {
                desk.press(KeyCode::Esc);
                desk.press(KeyCode::Char('x'));
                desk.press(KeyCode::Enter);
            } else {
                desk.press(KeyCode::Char('r'));
            }
            assert_eq!(desk.picked(), Some(GO_ON), "{own}, {in_the_list}");
            assert_eq!(desk.written(), None);
            assert!(desk.saves().is_some());
        }
    }
}

#[test]
fn the_search_finds_it_by_the_name_of_an_option() {
    let mut desk = Desk::of("", "");
    for name in [GO_ON, ASK_SOME, ASK, NEVER] {
        desk.press(KeyCode::Home);
        desk.types(&format!("/{name}"));
        desk.press(KeyCode::Enter);
        desk.press(KeyCode::Enter);
        assert!(desk.shows("Not set here"), "{name}");
        desk.press(KeyCode::Esc);
    }
}

/// The keys stop once at every option, every place and the count, in the order a person reads them,
/// and come back the same way. Going over an option picks nothing.
#[test]
fn the_keys_reach_and_leave_every_line() {
    let own = "{ask_in: [migrations/**, docs/**], ask_after_files: 4}";
    let mut desk = Desk::open(own, "");
    let stops = [
        GO_ON,
        ASK_SOME,
        "migrations/**",
        "docs/**",
        "Add a place",
        "Or past [ 4 ] files in one step",
        ASK,
        NEVER,
    ];
    for (forth, back) in [
        (KeyCode::Down, KeyCode::Up),
        (KeyCode::Char('j'), KeyCode::Char('k')),
        (KeyCode::Tab, KeyCode::BackTab),
    ] {
        desk.press(KeyCode::Home);
        for stop in stops {
            assert!(desk.on().contains(stop), "{stop}: {}", desk.on());
            desk.press(forth);
        }
        assert!(desk.on().contains(NEVER), "it stays on the last one");
        for stop in stops.into_iter().rev() {
            assert!(desk.on().contains(stop), "{stop}: {}", desk.on());
            desk.press(back);
        }
        assert!(desk.on().contains(GO_ON), "it stays on the first one");
    }
    assert_eq!(desk.written(), Some(choice(own)), "nothing was picked");
}

#[test]
fn the_places_of_an_option_come_back_with_it() {
    let own = "{ask_in: [migrations/**], ask_after_files: 4}";
    let mut desk = Desk::open(own, "");
    for name in [ASK, NEVER, GO_ON] {
        desk.picks(name);
        assert_eq!(desk.picked(), Some(name));
    }
    assert_eq!(desk.written(), Some(OutsidePlan::GoOn));
    desk.picks(ASK_SOME);
    assert_eq!(desk.written(), Some(choice(own)));
    assert_eq!(desk.cases(), ["migrations/**", "Or past [ 4 ]"]);
}

/// Every key the row of keys names does something there, and no line leaves a person without a way
/// out.
#[test]
fn the_row_of_keys_names_the_ones_that_work() {
    let mut desk = Desk::open("{ask_in: [migrations/**]}", "");
    let theme = TuiTheme::plain_unicode();
    let keys = |desk: &mut Desk| {
        let grid = desk.grid((110, TALL), &theme);
        let text = text_of(&grid);
        text.lines().last().unwrap_or_default().trim().to_owned()
    };
    desk.goes_to("migrations/**");
    let says = keys(&mut desk);
    let row = "↑↓ choose  Enter edit  x remove  Esc done  r Use default";
    assert_eq!(says, format!("SETTINGS   {row}"));
    desk.goes_to(ASK_SOME);
    let says = keys(&mut desk);
    assert!(!says.contains("Enter"), "it is the one picked: {says}");
    assert!(says.contains("e edit the places"), "{says}");
    desk.goes_to(ASK);
    assert!(keys(&mut desk).contains("Enter set"));
    desk.press(KeyCode::Enter);
    let says = keys(&mut desk);
    assert!(says.contains("e except in some places"), "{says}");
    desk.press(KeyCode::Char('e'));
    let says = keys(&mut desk);
    assert!(says.contains("Enter keep  Esc cancel"), "{says}");
}

/// A terminal no wider than a pane still says all of it: nothing is cut, and nothing runs into the
/// frame.
#[test]
fn a_narrow_control_says_every_word() {
    let mut layers = vec![
        Desk::open("", "ask"),
        Desk::open("{go_on_in: [docs/**]}", "ask"),
    ];
    layers.push(Desk::open(
        "{ask_in: [migrations/**, crates/server/src/dispatch/**], ask_after_files: 4}",
        "",
    ));
    for desk in &layers {
        let view = desk.view();
        for theme in [TuiTheme::plain_unicode(), TuiTheme::plain_ascii()] {
            for width in [34, 40, 58, 69, 70, 78, WIDEST] {
                let keys = LeewayKeys::at(Stop::Way(0));
                let painted = control(&view, &keys, width, &theme);
                let inside = Popup::inside(width);
                let mut said = painted.heading.clone();
                for line in [painted.head.lines, painted.list.lines, painted.foot.lines].concat() {
                    assert!(line.width() <= inside, "{width}: {line:?}");
                    for span in &line.spans {
                        said.push_str(&span.content);
                    }
                    said.push(' ');
                }
                let said: String = said.split_whitespace().collect();
                let has = |words: &str| {
                    let words = theme.words(words);
                    let words: String = words.split_whitespace().collect();
                    assert!(said.contains(&words), "{width} cuts {words}: {said}");
                };
                has(&view.label);
                has(&format!("{} {}", view.setting.whom, view.setting.locked));
                has(&view.setting.status);
                view.setting.note.iter().for_each(|note| has(note));
                for way in &view.setting.options {
                    has(&way.name);
                    if width < 70 {
                        has(&way.says);
                    }
                    let picked = way.places.iter().filter(|_| way.picked);
                    for place in picked.flat_map(|list| &list.places) {
                        has(place.as_str());
                    }
                }
            }
        }
    }
}

/// The pictures of the control, over the list it opens from.
///
/// Reached by: `crates/domain/src/settings/leeway.rs`, `crates/domain/src/outside_plan.rs`
#[test]
fn what_a_step_does_outside_its_plan_as_a_person_sets_it() {
    hold("outside-plan", |theme, size| {
        let mut taken = Vec::new();
        let mut take = |what: &str, desk: &mut Desk| {
            let grid = desk.grid(size, theme);
            let area = popup(&grid, TITLE, theme).unwrap_or_else(|| {
                let (_, y) = position(&grid, TITLE).expect("the field is in the list");
                Rect::new(0, y, size.0, 2)
            });
            taken.push(Picture::of(what, grid, area));
        };
        let own = "{ask_in: [migrations/**], ask_after_files: 4}";
        take("its lines in the list", &mut Desk::of(own, ""));
        take(
            "the lines of what another layer says",
            &mut Desk::of("", "ask"),
        );
        take("nothing set here", &mut Desk::open("", ""));
        let mut desk = Desk::open(own, "");
        desk.goes_to("migrations/**");
        take("in some cases, on a place", &mut desk);
        take(
            "but in some places",
            &mut Desk::open("{go_on_in: [docs/**]}", ""),
        );
        let mut desk = Desk::open("", "ask");
        desk.goes_to(GO_ON);
        take(
            "under a stricter organization, on what it closes",
            &mut desk,
        );
        let mut desk = Desk::open("ask", "");
        desk.picks(ASK_SOME);
        take("without the case it needs", &mut desk);
        taken
    });
}

/// The one picked is told by its sign wherever there is no color, and by the same sign where there
/// is, light or dark.
#[test]
fn a_sign_tells_the_option_picked_on_every_terminal() {
    for (base, depth) in [
        (Theme::dark(), ColorDepth::Truecolor),
        (Theme::light(), ColorDepth::Truecolor),
        (Theme::light(), ColorDepth::Ansi16),
        (Theme::dark(), ColorDepth::Plain),
    ] {
        let theme = TuiTheme::new(base, depth, GlyphSet::Unicode, true, false);
        let mut desk = Desk::open("never", "ask");
        let grid = desk.grid((110, TALL), &theme);
        let at = |words: &str| {
            let found = position(&grid, words);
            found.unwrap_or_else(|| panic!("{words}:\n{}", text_of(&grid)))
        };
        let ink = |at: (u16, u16)| grid.cell(at).map(|cell| (cell.fg, cell.modifier));
        let (picked, closed) = (at("●  Stay inside"), at("○  Go on and say so"));
        assert_ne!(ink(picked), ink(closed));
        let open = at("○  Always ask first");
        let [closed, open] = [closed, open].map(|(x, y)| ink((x + 3, y)));
        assert_ne!(closed, open, "one nobody can pick is in the quiet ink");
    }
}
