//! Terminal painting, color policy, styles, and control sequences, delegated
//! to [`surco_cli::paint`] while binding `LOOK_VAR` to `"YUNTA_LOOK"`.

#[cfg(feature = "clap")]
pub use surco_cli::clap_styles;
#[allow(unused_imports)]
pub(crate) use surco_cli::paint::harmless;
pub use surco_cli::paint::{
    control::*, erase, ground_of, look_of, page, strip_sgr, style, Ansi, Color, ColorPolicy,
    ColorWhen, Ground, Layer, Links, LookChoice, Paint, PaintExt, Style,
};

/// The environment variable that names a stream's layer outright: `plain`, `16`
/// or `24`.
pub const LOOK_VAR: &str = "YUNTA_LOOK";
