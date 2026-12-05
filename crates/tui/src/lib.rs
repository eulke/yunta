//! Yunta's application at a terminal: each screen `yunta-ui` makes, laid out in cells and
//! drawn in Surco's lines, the keys a person presses read as strokes, and the terminal held
//! while the application is open and given back on every way out.
//!
//! It composes no word, no tone and no mark. Every word reaches it through `yunta-ui`,
//! which says it in render's words; every line, mark and color is Surco's, so the
//! desktop finds nothing here it would have to decide again. It delegates full-screen
//! holding, layout geometry, cell writing, and key translation to `surco-tui`, keeping
//! Yunta's domain screens and async application loop.
//!
//! Its map:
//!
//! - `application`: the loop, as [`Application`]; how it ended, as [`Exit`], and how the
//!   terminal failed it, as [`TerminalFailure`]: the terminal held, what arrives handed
//!   in, the work carried out, the screen drawn.
//! - `drawn`: a screen drawn into a Ratatui frame ([`drawn()`]), what any Ratatui program
//!   draws a Yunta screen with, and what this crate's tests and its walk draw through.
//! - `unix_events`: level-triggered Unix terminal input polling and VT byte decoding.

mod application;
mod drawn;
#[cfg(unix)]
mod unix_events;

pub use application::Application;
pub use drawn::drawn;
pub use surco_tui::{Exit, TerminalFailure};

#[cfg(test)]
mod cells {
    pub(crate) use surco_tui::cells::write;
    mod tests;
}
#[cfg(test)]
mod full_screen {
    pub(crate) use surco_tui::full_screen::{FullScreen, WindowTitle};
    mod tests;
}
#[cfg(test)]
mod keys {
    pub(crate) use surco_tui::keys::{pasted, stroke, suspends};
    mod tests;
}
#[cfg(test)]
mod layout {
    pub(crate) use surco_tui::layout::{areas, Areas, Beside, Boxed, Holds};
    mod tests;
}
