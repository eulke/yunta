//! Native GPUI OS windows: the focus-first 5-dock main workstation window
//! (`main_window`) and true multi-window tear-off manager (`tearoff`).

pub mod main_window;
pub mod tearoff;

pub use main_window::{FrameStats, MainWindow};
pub use tearoff::{open_tear_off_window, render_tab_body, TearOffWindow};
