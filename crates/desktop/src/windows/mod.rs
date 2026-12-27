//! Native GPUI OS windows: the focus-first 5-dock main workstation window
//! (`main_window`) and true multi-window tear-off manager (`tearoff`).

pub mod main_window;
pub mod tearoff;

use gpui::App;

pub use main_window::{FrameStats, MainWindow};
pub use tearoff::{open_tear_off_window, render_tab_body, TearOffWindow};

/// Brings the main window to the front, where something that a person did in another one goes on.
pub(crate) fn bring_main_window_forward(cx: &mut App) {
    let main = cx.windows().into_iter();
    let main = main.filter_map(|window| window.downcast::<MainWindow>());
    for main in main {
        // best-effort: the window can close first.
        let _ = main.update(cx, |_, window, _| window.activate_window());
    }
}
