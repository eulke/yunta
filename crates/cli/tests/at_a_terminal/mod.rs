//! Somebody at the terminal of Yunta, with a real daemon behind it. They press keys and read the
//! screen, and a test asks nothing else of the app: what it sends is read from the daemon.

// Each suite that drives a terminal uses the part of it that it needs.
#![allow(dead_code, clippy::panic)]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use surco_tty::{KeyCode, KeyEvent};
use tokio::sync::mpsc;
use yunta::SocketRpcTransport;
use yunta_domain::event::Surface;
use yunta_domain::id::Timestamp;
use yunta_tui::views::render_app_to_text;
use yunta_tui::{DaemonPerformer, InitialView, News, TuiApp, TuiTheme};

/// The grid they read, wide enough for what opens beside a run to stand at its right.
const GRID: (u16, u16) = (120, 40);

/// How long the daemon has to do what a person waits to read, in seconds. A step runs a real
/// command and a real commit, on a machine that runs other tests at the same time.
pub const DAEMON_SECS: u64 = 20;

/// The most times Tab is pressed on the way to something.
const MOST_TABS: usize = 60;

pub struct Person {
    app: TuiApp,
    performer: DaemonPerformer<SocketRpcTransport>,
    news_tx: mpsc::UnboundedSender<News>,
    news_rx: mpsc::UnboundedReceiver<News>,
}

impl Person {
    pub fn opens(socket: &Path, view: InitialView) -> Self {
        let transport = SocketRpcTransport::new(socket.to_path_buf(), Surface::Tui, false);
        let performer =
            DaemonPerformer::new(Arc::new(transport), tokio::runtime::Handle::current());
        let (news_tx, news_rx) = mpsc::unbounded_channel();
        let mut app = TuiApp::with_initial_view(view);
        app.now = Timestamp::from_millis(1_700_000_000_000);
        app.on_resize(GRID.0, GRID.1);
        let mut person = Self {
            app,
            performer,
            news_tx,
            news_rx,
        };
        let effects = person.app.on_focus(true);
        person.performer.dispatch_all(effects, &person.news_tx);
        let effects = person.app.bootstrap();
        person.performer.dispatch_all(effects, &person.news_tx);
        let _ = person.grid();
        person
    }

    pub fn grid(&mut self) -> String {
        render_app_to_text(&mut self.app, GRID.0, GRID.1, &TuiTheme::plain_unicode())
    }

    /// The row at the bottom, which says what the keys do where the person is.
    fn keys(&mut self) -> String {
        self.grid()
            .trim_end()
            .lines()
            .last()
            .unwrap_or_default()
            .to_string()
    }

    pub fn presses(&mut self, code: KeyCode) {
        let outcome = self.app.handle_key(KeyEvent::plain(code), false);
        self.performer.dispatch_all(outcome.effects, &self.news_tx);
        // A key acts on what the last frame painted.
        let _ = self.grid();
    }

    /// Presses `key` once the list of keys says that it does `what`. What a run did and what can be
    /// done to it are two reads of the daemon, so the words that call for a key can come before the
    /// key does anything.
    pub async fn takes_key(&mut self, key: char, what: &str) {
        self.presses(KeyCode::Char('?'));
        let does = |cell: &str| {
            let after_the_key = cell.trim().strip_prefix(key);
            after_the_key.is_some_and(|says| says.starts_with(' ') && says.trim().starts_with(what))
        };
        self.reads_until(&format!("`{key}` beside {what:?}"), |grid| {
            grid.lines().any(|row| row.split('│').any(does))
        })
        .await;
        self.presses(KeyCode::Esc);
        self.presses(KeyCode::Char(key));
    }

    pub fn types(&mut self, words: &str) {
        for letter in words.chars() {
            self.presses(KeyCode::Char(letter));
        }
    }

    /// Keeps `words` as a note on the plan, and says `also` with the approval.
    pub async fn approves_with_a_note(&mut self, words: &str, also: &str) {
        self.reads(&["How it works", "Approve →"]).await;
        self.goes_to("How it works");
        self.presses(KeyCode::Enter);
        self.reads(&["n Quote in note"]).await;
        self.presses(KeyCode::Char('n'));
        self.types(words);
        self.takes("Keep note");
        self.reads_until("the note, kept", |grid| {
            grid.contains(words) && grid.contains("Remove") && !grid.contains("Keep note")
        })
        .await;
        // The box is still being written in: the next words go on from there.
        self.types(also);
        self.presses(KeyCode::Esc);
        self.presses(KeyCode::Char('1'));
        self.signs("Approve").await;
    }

    pub fn goes_to(&mut self, words: &str) {
        for _ in 0..MOST_TABS {
            let grid = self.grid();
            if grid
                .lines()
                .any(|row| row.contains('▸') && row.contains(words))
            {
                return;
            }
            self.presses(KeyCode::Tab);
        }
        panic!("Tab does not come to {words:?}:\n{}", self.grid());
    }

    pub fn takes(&mut self, does: &str) {
        let sought = format!("Enter {does}");
        for _ in 0..MOST_TABS {
            if self.keys().contains(&sought) {
                return self.presses(KeyCode::Enter);
            }
            self.presses(KeyCode::Tab);
        }
        panic!(
            "Tab comes to nothing where Enter is {does:?}:\n{}",
            self.grid()
        );
    }

    /// Reads on until the screen says each of `words`, while the daemon goes on and the clock with
    /// it.
    pub async fn reads(&mut self, words: &[&str]) -> String {
        self.reads_until(&format!("{words:?}"), |grid| {
            words.iter().all(|words| grid.contains(words))
        })
        .await
    }

    pub async fn reads_until(&mut self, what: &str, sought: impl Fn(&str) -> bool) -> String {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(DAEMON_SECS);
        loop {
            let grid = self.grid();
            if sought(&grid) {
                return grid;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "nobody could read {what}:\n{grid}"
            );
            // The screen's own clock goes on when nothing comes, as far as the window waits for.
            let left = self.app.next_tick().unwrap_or(Duration::from_secs(1));
            match tokio::time::timeout(left, self.news_rx.recv()).await {
                Ok(news) => {
                    let effects = self.app.apply_news(news.expect("the performer lives"));
                    self.performer.dispatch_all(effects, &self.news_tx);
                }
                Err(_) => {
                    let left = i64::try_from(left.as_millis()).unwrap_or(1);
                    self.app.now = self.app.now.saturating_add_millis(left);
                    let effects = self.app.tick();
                    self.performer.dispatch_all(effects, &self.news_tx);
                }
            }
        }
    }

    /// Signs what is being confirmed, once it is ready and was read to its end, saying that it goes
    /// without the places nobody opened.
    pub async fn signs(&mut self, confirm: &str) {
        let ready = format!("Enter {confirm}");
        loop {
            let grid = self
                .reads_until("that it can be signed", |grid| {
                    grid.contains(&ready)
                        || grid.contains("Enter Read on")
                        || grid.contains("Enter Read again")
                        || grid.contains("Space Check")
                })
                .await;
            // What is read again is not agreed to yet.
            if grid.contains("Space Check") {
                self.presses(KeyCode::Char(' '));
                continue;
            }
            self.presses(KeyCode::Enter);
            if grid.contains(&ready) {
                return;
            }
        }
    }
}
