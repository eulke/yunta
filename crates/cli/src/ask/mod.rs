//! How a person answers a run at a terminal.
//!
//! Two shapes reach a person, and they differ in kind. Almost every
//! blocking decision the product has is one of them — an internal gate,
//! an exhausted reroute, a promotion, an external gate with no
//! reachable forge, a scope expansion, a budget cap, a loop cap — and
//! all of them arrive as the same object: a summary, the evidence the
//! engine attached to it, and options that each declare what they trade
//! off. [`decide`] renders that object, once, for all of them. The
//! other shape is a `kind: questions` artifact, which is a round of
//! questions rather than a menu, and [`answer`] holds it in one place.
//!
//! Escape ends any prompt here with no answer: the run parks with its
//! state intact, which is the gesture for "not me, not now". Ctrl-C is
//! the other one and means the opposite — it stops the run — and
//! reaches the one cancellation bridge from inside a prompt too
//! ([`Console::interrupt`]).

use std::io::IsTerminal;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use surco::look::Look;
use surco::prompt::{Answerable as SurcoAnswerable, Laid, Press, Stroke};
use surco::surface::{SurcoBlock, Terminal};
use surco_cli::interact::{CrosstermHost, HostEvent, PromptHost};
use surco_cli::{EnvNames, TerminalEnv as SurcoTerminalEnv, Theme};
use yunta_core::process::signal::{signal_process, Signal};
use yunta_core::{Env, Pid, Responder};
use yunta_render::prompt::Escape;
use yunta_ui::prompt::Answerable as YuntaAnswerable;

use crate::output::warn;
use crate::surface::{Diagnostics, TerminalEnv};

mod choose;
mod decision;
mod line;
mod round;

pub(crate) use choose::choose;
pub(crate) use decision::decide;
pub(crate) use line::ask_line;
pub(crate) use round::answer;
pub(crate) use surco_cli::interact::{Answered, NoAnswer};

/// Warns that `--interactive` has no terminal to ask on, before the `fallback` the
/// command takes instead.
pub(crate) fn no_terminal(fallback: &str) {
    warn(yunta_render::prompt::no_terminal(fallback));
}

/// Hands the terminal back as this process leaves: the line discipline
/// a key read turned off, the alternate screen, and the cursor a list hid.
///
/// Handing back happens once: what is taken is gone, so a second call is
/// no second put-back.
pub(crate) fn restore_terminal() {
    surco_cli::interact::restore_terminal();
}

/// Host adapter delegating terminal I/O and restoration to [`CrosstermHost`] while
/// supplying Yunta's settled [`Look`] and discarding buffered input after `Press::Moved`,
/// before the next question is drawn.
struct YuntaHost {
    inner: CrosstermHost,
    last_columns: Arc<AtomicUsize>,
    just_moved: Arc<AtomicBool>,
}

impl YuntaHost {
    fn new(
        inner: CrosstermHost,
        last_columns: Arc<AtomicUsize>,
        just_moved: Arc<AtomicBool>,
    ) -> Self {
        Self {
            inner,
            last_columns,
            just_moved,
        }
    }

    /// Drops the keys typed before a question was answered, once per move
    /// to the next one. It runs before that question is drawn, never after:
    /// dropping at the next read of a key would also drop the key a person
    /// pressed on seeing the question.
    fn discard_typed_ahead(&mut self) -> std::io::Result<()> {
        if self.just_moved.swap(false, Ordering::AcqRel) {
            self.inner.discard_pending()?;
        }
        Ok(())
    }
}

impl PromptHost for YuntaHost {
    fn is_attended(&self) -> bool {
        self.inner.is_attended()
    }

    fn look(&self, columns: usize) -> Look {
        self.last_columns.store(columns, Ordering::Release);
        Look {
            glyphs: crate::output::glyphs(),
            paint: crate::output::stderr_paint(),
            width: crate::output::row_width(columns),
            motion: TerminalEnv::settled().motion,
        }
    }

    fn size(&self) -> std::io::Result<(usize, usize)> {
        if let Some((rows, cols)) = console::Term::stderr().size_checked() {
            if cols > 0 && rows > 0 {
                return Ok((usize::from(cols), usize::from(rows)));
            }
        }
        self.inner.size()
    }

    fn enter_raw(&mut self) -> std::io::Result<()> {
        self.inner.enter_raw()
    }

    fn leave_raw(&mut self) -> std::io::Result<()> {
        self.inner.leave_raw()
    }

    fn enter_alt_screen(&mut self) -> std::io::Result<()> {
        self.inner.enter_alt_screen()
    }

    fn leave_alt_screen(&mut self) -> std::io::Result<()> {
        self.inner.leave_alt_screen()
    }

    fn discard_pending(&mut self) -> std::io::Result<()> {
        self.inner.discard_pending()
    }

    fn poll_event(&mut self, timeout: Duration) -> std::io::Result<Option<HostEvent>> {
        self.discard_typed_ahead()?;
        self.inner.poll_event(timeout)
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        // Before the next question reaches the screen: a key that comes
        // after it is an answer to it.
        self.discard_typed_ahead()?;
        self.inner.write_bytes(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }

    fn emit_line(&mut self, line: &str) -> std::io::Result<()> {
        self.inner.emit_line(line)
    }

    fn cursor_escape(&self, shown: bool) -> &'static str {
        self.inner.cursor_escape(shown)
    }

    fn should_stop(&self) -> bool {
        self.inner.should_stop()
    }

    fn theme(&self) -> Option<&Theme> {
        self.inner.theme()
    }
}

/// Bridges a Yunta domain prompt onto [`SurcoAnswerable`], adapting its block via
/// [`Terminal::to_surco_held`] and signalling when a key advances between questions.
struct Bridged<'a, P> {
    inner: &'a mut P,
    last_columns: Arc<AtomicUsize>,
    just_moved: Arc<AtomicBool>,
}

impl<P: YuntaAnswerable> SurcoAnswerable for Bridged<'_, P> {
    type Answer = P::Answer;

    fn press(&mut self, stroke: Stroke) -> Press<Self::Answer> {
        let outcome = self.inner.press(stroke);
        if matches!(outcome, Press::Moved) {
            self.just_moved.store(true, Ordering::Release);
        }
        outcome
    }

    fn typing(&self) -> bool {
        self.inner.typing()
    }

    fn block(&self, look: &Look) -> SurcoBlock {
        let block = self.inner.block(look);
        let columns = self.last_columns.load(Ordering::Acquire);
        Terminal::on(*look).to_surco_held(&block, columns)
    }

    fn laid(&mut self, laid: Laid) {
        self.inner.laid(laid);
    }
}

/// A terminal a person can be prompted on: keystrokes read from stdin,
/// lines drawn on stderr, leaving stdout to whatever the caller pipes.
pub(crate) struct Console {
    /// What Escape ends a prompt on this console with — the console
    /// knows, because whoever opened it knows whether a run is behind
    /// it, and every prompt then says the same thing without being
    /// told.
    escape: Escape,
    host: Mutex<YuntaHost>,
    last_columns: Arc<AtomicUsize>,
    just_moved: Arc<AtomicBool>,
    /// Whether the run this console asks for says what was answered and by whom, in its own
    /// history. Nobody else does at `resolve-gate` or under `--quiet`, where the console says it.
    chronicled: bool,
    /// Told by whoever stopped waiting on a prompt: the prompt hears it
    /// within a tick of its read, takes what it drew off the screen and
    /// hands the terminal back, before anything else is drawn.
    stopped: Arc<AtomicBool>,
}

impl Console {
    /// Whether a prompt here reaches a person: stdin and stderr both on
    /// a terminal, which is what [`Console::open`] asks before it opens.
    pub(crate) fn attended() -> bool {
        std::io::stdin().is_terminal()
            && std::io::stderr().is_terminal()
            && !TerminalEnv::settled().is_dumb()
    }

    /// The console this process can prompt on, or `None` when it has
    /// none.
    ///
    /// Both ends are established here because no prompt below checks
    /// them: with stdin redirected, the key reader waits for a person who
    /// is not there; with stderr redirected, there is nowhere to draw.
    /// A caller that gets `None` has no surface and degrades to parking
    /// the run.
    pub(crate) async fn open(diagnostics: &Diagnostics, escape: Escape) -> Option<Self> {
        if TerminalEnv::settled().is_dumb() || !std::io::stdin().is_terminal() {
            return None;
        }
        if !std::io::stderr().is_terminal() {
            diagnostics
                .raise(format!(
                    "{}: nothing was asked here, since a prompt draws on stderr and this run's is \
                     redirected: the run parks with its state intact; run it again with \
                     stderr on a terminal to be asked",
                    crate::error::warning_word()
                ))
                .await;
            return None;
        }
        let surco_env = surco_terminal_env(
            TerminalEnv::settled(),
            std::io::stdout().is_terminal(),
            true,
        );
        let stopped = Arc::new(AtomicBool::new(false));
        let last_columns = Arc::new(AtomicUsize::new(0));
        let just_moved = Arc::new(AtomicBool::new(false));
        let inner = CrosstermHost::new(surco_env)
            .with_tty(true, true)
            .with_stop(Arc::clone(&stopped));
        let host = YuntaHost::new(inner, Arc::clone(&last_columns), Arc::clone(&just_moved));
        Some(Self {
            escape,
            host: Mutex::new(host),
            last_columns,
            just_moved,
            chronicled: false,
            stopped,
        })
    }

    /// What Escape ends a prompt on this console with, for the line
    /// every prompt names the keys on.
    pub(crate) fn escape(&self) -> Escape {
        self.escape
    }

    /// This console, for a run that does or does not say what was answered on it.
    pub(crate) fn chronicled_by_the_run(mut self, chronicled: bool) -> Self {
        self.chronicled = chronicled;
        self
    }

    /// The flag that stops any prompt on this console.
    pub(crate) fn stopper(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stopped)
    }

    /// One line, drawn as it is.
    pub(crate) fn say(&self, line: &str) -> std::io::Result<()> {
        self.lock_host().emit_line(line)
    }

    /// Says `line` unless the run says the same thing in its own history a moment later.
    pub(crate) fn say_unless_chronicled(&self, line: &str) -> std::io::Result<()> {
        match self.chronicled {
            true => Ok(()),
            false => self.say(line),
        }
    }

    /// The columns and the rows of this terminal.
    pub(crate) fn size(&self) -> (usize, usize) {
        self.lock_host().size().unwrap_or_default()
    }

    /// How a line drawn on this terminal looks: the paint stderr gets,
    /// and rows no wider than the terminal's edge, since a prompt redraws
    /// its rows in place.
    pub(crate) fn look(&self) -> Look {
        let host = self.lock_host();
        let (columns, _) = host.size().unwrap_or_default();
        host.look(columns)
    }

    /// Puts `prompt` to the person inline until it is answered, declined, or interrupted.
    pub(crate) fn hold<P: YuntaAnswerable>(&self, prompt: &mut P) -> Answered<P::Answer> {
        self.just_moved.store(false, Ordering::Release);
        let mut bridged = Bridged {
            inner: prompt,
            last_columns: Arc::clone(&self.last_columns),
            just_moved: Arc::clone(&self.just_moved),
        };
        let res = {
            let mut host = self.lock_host();
            surco_cli::interact::hold(&mut *host, &mut bridged)
        };
        if matches!(res, Err(NoAnswer::Interrupted)) && !self.stopped.load(Ordering::Acquire) {
            self.interrupt();
        }
        res
    }

    /// Puts `prompt` to the person on the alternate screen until it is answered,
    /// leaving the alternate screen before raising any typed Ctrl-C interrupt.
    pub(crate) fn hold_on_alt_screen<P: YuntaAnswerable>(
        &self,
        prompt: &mut P,
    ) -> Answered<P::Answer> {
        self.just_moved.store(false, Ordering::Release);
        let mut bridged = Bridged {
            inner: prompt,
            last_columns: Arc::clone(&self.last_columns),
            just_moved: Arc::clone(&self.just_moved),
        };
        let (res, leave) = {
            let mut host = self.lock_host();
            host.enter_alt_screen()?;
            let res = surco_cli::interact::hold(&mut *host, &mut bridged);
            let leave = host.leave_alt_screen();
            (res, leave)
        };
        if matches!(res, Err(NoAnswer::Interrupted)) && !self.stopped.load(Ordering::Acquire) {
            self.interrupt();
        }
        let answer = res?;
        leave?;
        Ok(answer)
    }

    /// Sends this process the interrupt the terminal did not.
    ///
    /// A typed Ctrl-C then stops the run through the same bridge a
    /// signal from outside takes — one source of truth about whether a
    /// person stopped the run, rather than a second decision taken at
    /// the prompt.
    pub(crate) fn interrupt(&self) {
        if let Err(e) = signal_process(Pid::current(), Signal::SIGINT) {
            warn(format!("could not stop the run from this prompt: {e}"));
        }
    }

    fn lock_host(&self) -> MutexGuard<'_, YuntaHost> {
        self.host.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Builds a [`SurcoTerminalEnv`] from Yunta's captured [`TerminalEnv`], forwarding
/// all `TERMINAL_VARS` (`COLORFGBG`, `COLUMNS`, `NO_COLOR`, `YUNTA_*`, etc.) plus
/// any explicit `term` override.
fn surco_terminal_env(
    settled: &TerminalEnv,
    stdout_tty: bool,
    stderr_tty: bool,
) -> SurcoTerminalEnv {
    let names = EnvNames::new(
        surco::paint::LOOK_VAR,
        "YUNTA_HYPERLINKS",
        surco::glyphs::OVERRIDE_VAR,
        surco::motion::OVERRIDE_VAR,
    );
    SurcoTerminalEnv::from_lookup(
        |name| settled.var(name).map(str::to_string),
        &names,
        stdout_tty,
        stderr_tty,
    )
}

/// Names the identity the answer is about to be recorded under, and
/// returns it.
fn attributed(console: &Console, env: &Env) -> std::io::Result<Responder> {
    let responder = Responder::answering(None, env.user.as_deref());
    console.say_unless_chronicled(&yunta_render::prompt::attributed(&responder))?;
    Ok(responder)
}

#[cfg(test)]
mod tests;
