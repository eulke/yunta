//! How long a frame takes with a lot on it: composed whole and compared with the one before.
//!
//! Three loads, each at `120x35`, `80x24` and `60x24`: a list of [`LISTED_RUNS`] runs, the window
//! of one run that went on for days, while its agent talks and somebody scrolls it, and two rounds
//! of a long plan open whole, while somebody reads them row by row. Each stays under
//! [`P95_BUDGET_US`] in a release build.
//!
//! The budget is for what the program does. Whatever else the machine does only adds time, and
//! seldom to the same frame twice, so every round paints the same frames and each one counts for
//! its fastest round. A frame that the program itself makes slow is slow in all of them.

use std::time::Instant;

use ratatui::backend::TestBackend;
use ratatui::Terminal;
use surco_tty::{KeyCode, KeyEvent};
use yunta_domain::id::RunId;
use yunta_tui::views::render_frame;
use yunta_tui::{seeded_app, ScreenId, TuiApp, TuiTheme};

type Outcome = Result<(), Box<dyn std::error::Error>>;

/// The runs of the list: more than a person starts in a week.
const LISTED_RUNS: u64 = 200;

/// Frames painted before anything is timed, so that what is painted once is not counted.
const WARMUP_FRAMES: usize = 10;

/// Frames timed at each size: enough for the slowest twentieth to be more than an accident.
const MEASURED_FRAMES: usize = 200;

/// The times each frame is painted and timed. With three, the slowest twentieth is the program's
/// own while the machine delays fewer than one frame in three.
const ROUNDS: usize = 3;

/// The longest the slowest twentieth of the frames may take, in microseconds. A key held down
/// repeats every 30 ms, and a frame leaves most of that to the terminal.
const P95_BUDGET_US: u128 = 5_000;

const SIZES: [(u16, u16); 3] = [(120, 35), (80, 24), (60, 24)];

fn main() -> Outcome {
    measure("a list of runs", &listed_runs()?, |app, frame| {
        let key = if frame % 2 == 0 { 'j' } else { 'k' };
        app.handle_key(KeyEvent::plain(KeyCode::Char(key)), false);
    })?;
    #[cfg(unix)]
    one_run::measured()?;
    Ok(())
}

/// Times `app` at every size, with `goes_on` before each frame.
fn measure(what: &str, app: &TuiApp, goes_on: impl Fn(&mut TuiApp, usize)) -> Outcome {
    for size @ (cols, rows) in SIZES {
        let mut fastest_us = vec![u128::MAX; MEASURED_FRAMES];
        for _ in 0..ROUNDS {
            let round_us = round(app, size, &goes_on)?;
            for (fastest, took) in fastest_us.iter_mut().zip(round_us) {
                *fastest = took.min(*fastest);
            }
        }
        fastest_us.sort_unstable();
        let part = |hundredths: usize| {
            let at = fastest_us.len() * hundredths / 100;
            fastest_us.get(at).copied().unwrap_or_default()
        };
        let (p50, p95) = (part(50), part(95));
        let max = fastest_us.last().copied().unwrap_or_default();
        println!(
            "{what} {cols}x{rows}, {MEASURED_FRAMES} frames, the fastest of {ROUNDS} rounds: \
             p50={p50}us p95={p95}us max={max}us"
        );
        if !cfg!(debug_assertions) && p95 >= P95_BUDGET_US {
            return Err(
                format!("{what} {cols}x{rows}: p95 {p95}us, over {P95_BUDGET_US}us").into(),
            );
        }
    }
    Ok(())
}

/// What each frame takes, in microseconds, from `app` as it is given.
fn round(
    app: &TuiApp,
    (cols, rows): (u16, u16),
    goes_on: impl Fn(&mut TuiApp, usize),
) -> Result<Vec<u128>, Box<dyn std::error::Error>> {
    let theme = TuiTheme::plain_unicode();
    let mut app = app.clone();
    app.on_resize(cols, rows);
    let mut terminal = Terminal::new(TestBackend::new(cols, rows))?;
    let mut frames_us = Vec::with_capacity(MEASURED_FRAMES);
    for frame in 0..WARMUP_FRAMES + MEASURED_FRAMES {
        goes_on(&mut app, frame);
        let start = Instant::now();
        terminal.draw(|f| render_frame(f, &mut app, &theme))?;
        if frame >= WARMUP_FRAMES {
            frames_us.push(start.elapsed().as_micros());
        }
    }
    Ok(frames_us)
}

fn listed_runs() -> Result<TuiApp, Box<dyn std::error::Error>> {
    let mut app = seeded_app();
    app.show_all_runs = true;
    app.screen = ScreenId::Runs;
    let first = app
        .runs
        .first()
        .cloned()
        .ok_or("the seeded app has no run")?;
    app.runs = (1..=LISTED_RUNS)
        .map(|at| {
            let mut run = first.clone();
            run.id = RunId::from_parts(1_700_000_000_000 + at, u128::from(at));
            run.workflow = format!("workflow-{at:03}");
            run.request = Some(format!("Task #{at}: verify framing and wide glyph 確認"));
            run
        })
        .collect();
    Ok(app)
}

#[cfg(unix)]
mod one_run {
    use serde_json::{json, Value};
    use surco_tty::{KeyCode, KeyEvent};
    use yunta_domain::id::SessionId;
    use yunta_domain::plan::telling::Telling;
    use yunta_protocol::methods::Role;
    use yunta_protocol::thread::{ThreadEntry, ThreadEntryBody, VisitState};
    use yunta_protocol::views::{Page, VoiceMessage};
    use yunta_render::run_window::Call;
    use yunta_testkit::plans;
    use yunta_testkit::run_thread::RecordedRun;
    use yunta_tui::{Effect, InitialView, News, RunCall, TuiApp};

    use super::{measure, Outcome};

    /// The entries of its thread.
    const ENTRIES: usize = 300;

    /// What the agent at work said and did: a turn of some hours.
    const SAID: u64 = 2_000;

    /// The files it changed.
    const FILES: usize = 200;

    pub(super) fn measured() -> Outcome {
        let long = Long::new()?;
        let app = long.open();
        // A key that scrolls, and between two of them something the agent said.
        measure("a run of 300 entries, scrolled", &app, |app, frame| {
            let key = if frame % 40 < 20 {
                KeyCode::PageUp
            } else {
                KeyCode::PageDown
            };
            app.handle_key(KeyEvent::plain(key), false);
        })?;
        measure(
            "a run of 300 entries, as its agent talks",
            &app,
            |app, frame| {
                let next = SAID + 1 + frame as u64;
                app.apply_news(News::VoiceReceived(long.message(next)));
            },
        )?;
        let two_rounds = two_rounds_of_a_plan()?;
        measure("a plan of 8 steps, read", &two_rounds, |app, frame| {
            let up = frame % 100 < 50;
            let key = if up { KeyCode::Up } else { KeyCode::Down };
            app.handle_key(KeyEvent::plain(key), false);
        })
    }

    /// A run that waits for an answer to the second round of a plan, with both rounds whole.
    fn two_rounds_of_a_plan() -> Result<TuiApp, String> {
        let mut run = RecordedRun::in_state("plan_gate_round_2")?;
        let plan = plans::named("move");
        for entry in &mut run.thread.entries {
            if let ThreadEntryBody::Plan { card, .. } = &mut entry.body {
                *card = Telling::alone(&plan).card();
            }
        }
        Ok(open(&run, |_| None))
    }

    /// The window of `run`, once it read all that it asks for. `said` answers what an agent said.
    fn open(run: &RecordedRun, said: impl Fn(&SessionId) -> Option<Value>) -> TuiApp {
        let mut app = TuiApp::with_initial_view(InitialView::Run(run.run.id.clone()));
        app.connected_role = Some(Role::Approver);
        app.connection.connected = true;
        let mut asked = app.bootstrap();
        while let Some(effect) = asked.pop() {
            let Effect::Run { run_id, call } = effect else {
                continue;
            };
            let RunCall::Window(read) = &call else {
                continue;
            };
            let answer = match &**read {
                Call::ReadRun(_) => Some(json!(run.run)),
                Call::ReadThread(_) => Some(json!(run.thread)),
                Call::ReadVoice(asked) => said(&asked.session_id),
                _ => None,
            };
            if let Some(answer) = answer {
                asked.extend(app.apply_news(News::RunAnswered {
                    run_id,
                    call,
                    answer: Ok(answer),
                }));
            }
        }
        app
    }

    struct Long {
        run: RecordedRun,
        works: SessionId,
        first: VoiceMessage,
    }

    impl Long {
        fn new() -> Result<Self, String> {
            let mut run = RecordedRun::in_state("building")?;
            let ship = RecordedRun::in_state("ship")?;
            let is_working = |entry: &&ThreadEntry| matches!(&entry.body, ThreadEntryBody::Step { state, .. } if *state == VisitState::Running);
            let entries = &run.thread.entries;
            let working = entries
                .iter()
                .find(is_working)
                .cloned()
                .ok_or("nobody works")?;
            let ended: Vec<ThreadEntry> = (entries.iter())
                .filter(|entry| !is_working(entry))
                .chain(&ship.thread.entries)
                .cloned()
                .collect();
            run.thread.entries = (0..ENTRIES - 1)
                .zip(ended.iter().cycle())
                .map(|(at, entry)| {
                    let mut entry = entry.clone();
                    entry.id = format!("{}:{at}", entry.id);
                    if let ThreadEntryBody::Step { inside, .. }
                    | ThreadEntryBody::Checks { inside, .. } = &mut entry.body
                    {
                        for row in inside {
                            row.id = format!("{}:{at}", row.id);
                        }
                    }
                    if let ThreadEntryBody::Changes { files, .. } = &mut entry.body {
                        let first = files.first().cloned();
                        files.extend(first.into_iter().cycle().take(FILES).enumerate().map(
                            |(at, mut file)| {
                                file.path = format!("src/module_{at}/file.rs");
                                file
                            },
                        ));
                    }
                    entry
                })
                .chain([working.clone()])
                .collect();
            let ThreadEntryBody::Step { sessions, .. } = &working.body else {
                return Err("a step is not a step".to_string());
            };
            let works = sessions
                .first()
                .cloned()
                .ok_or("nobody works in the step")?;
            let said = run.voice.get(&works).and_then(|said| said.first());
            let first = said.cloned().ok_or("the agent said nothing")?;
            Ok(Self { run, works, first })
        }

        /// What it says in its turn `seq`, which nothing joins to the turn before.
        fn message(&self, seq: u64) -> VoiceMessage {
            VoiceMessage {
                seq,
                first_seq: seq,
                turn: u32::try_from(seq).ok(),
                text: format!(
                    "Turn {seq}. `Attempt::factor` shifts by the number of the attempt, which is \
                     why the wait stops being a number at 64."
                ),
                ..self.first.clone()
            }
        }

        fn open(&self) -> TuiApp {
            open(&self.run, |session| {
                let said = (1..=SAID).map(|seq| self.message(seq));
                (*session == self.works).then(|| {
                    json!(Page {
                        items: said.collect::<Vec<_>>(),
                        next_cursor: None,
                    })
                })
            })
        }
    }
}
