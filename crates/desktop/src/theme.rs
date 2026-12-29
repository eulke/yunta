//! Direct mapper from `surco_tokens::Theme` to GPUI colors, typography, spacing,
//! elevation shadows, and platform font stacks.
//!
//! Desktop uses a dense `13px` base interface scale and `12px`/`13px` monospace code
//! buffers with `1px` structural hairlines, live OS dark/light appearance tracking,
//! manual theme overrides (Dark, Light, High-Contrast Dark, High-Contrast Light),
//! and `Cmd+`/`Cmd-`/`Cmd+0` UI zoom scaling.

use gpui::{px, rgba, BoxShadow, FontWeight, Hsla, Pixels, SharedString, WindowAppearance};
use serde::{Deserialize, Serialize};
use surco_tokens::{
    CubicBezier, ElevationShadow, RadiusStep, Rgb, Rgba as TokenRgba, Space, Theme, Tone, TypeRole,
    TypeWeight,
};

/// Base desktop UI text size in logical pixels (`13px` dense workstation default).
pub const DESKTOP_UI_BASE_PX: f32 = 13.0;

/// Base monospace buffer text size in logical pixels (`12px` dense metadata/logs).
pub const DESKTOP_MONO_COMPACT_PX: f32 = 12.0;

/// Base code editor and terminal text size in logical pixels (`13px` with `20px` line height).
pub const DESKTOP_CODE_PX: f32 = 13.0;

/// Base code editor and terminal line height in logical pixels (`20px`).
pub const DESKTOP_CODE_LINE_PX: f32 = 20.0;

/// Minimum UI zoom scale factor (`75%`).
pub const MIN_ZOOM: f32 = 0.75;

/// Maximum UI zoom scale factor (`175%`).
pub const MAX_ZOOM: f32 = 1.75;

/// Incremental zoom step applied per `Cmd+` / `Cmd-` action (`10%`).
pub const ZOOM_STEP: f32 = 0.10;

/// Base atomic pixel unit corresponding to one `surco_tokens::Spacing` step (`2px`).
const SPACING_ATOMIC_PX: f32 = 2.0;

/// Base atomic pixel unit corresponding to one `surco_tokens::Radius` step (`1px`).
const RADIUS_ATOMIC_PX: f32 = 1.0;

/// User-selectable theme polarity mode.
///
/// Unknown serialized variants fall back cleanly to [`ThemeMode::System`] so
/// forward-versioned geometry files never discard the rest of the user's layout.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    /// Track the operating system appearance (`Light` / `Dark`) live.
    #[default]
    System,
    /// Force standard dark palette.
    Dark,
    /// Force standard light palette.
    Light,
    /// Force WCAG AAA high-contrast dark palette.
    HighContrastDark,
    /// Force WCAG AAA high-contrast light palette.
    HighContrastLight,
}

impl<'de> Deserialize<'de> for ThemeMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Ok(match raw.as_str() {
            "system" => Self::System,
            "dark" => Self::Dark,
            "light" => Self::Light,
            "high_contrast_dark" => Self::HighContrastDark,
            "high_contrast_light" => Self::HighContrastLight,
            _ => Self::System,
        })
    }
}

impl ThemeMode {
    /// Advances to the next mode in the cycle (`System -> Dark -> Light -> HC Dark -> HC Light`).
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::System => Self::Dark,
            Self::Dark => Self::Light,
            Self::Light => Self::HighContrastDark,
            Self::HighContrastDark => Self::HighContrastLight,
            Self::HighContrastLight => Self::System,
        }
    }

    /// Short English label shown in the status bar and command palette.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Dark => "Dark",
            Self::Light => "Light",
            Self::HighContrastDark => "HC Dark",
            Self::HighContrastLight => "HC Light",
        }
    }

    /// Resolves the authoritative `surco_tokens::Theme` given the OS `appearance`.
    #[must_use]
    pub const fn resolve(self, appearance: WindowAppearance) -> Theme {
        match self {
            Self::System => match appearance {
                WindowAppearance::Light | WindowAppearance::VibrantLight => Theme::light(),
                WindowAppearance::Dark | WindowAppearance::VibrantDark => Theme::dark(),
            },
            Self::Dark => Theme::dark(),
            Self::Light => Theme::light(),
            Self::HighContrastDark => Theme::high_contrast_dark(),
            Self::HighContrastLight => Theme::high_contrast_light(),
        }
    }
}

/// Platform-native proportional interface font family.
#[must_use]
pub fn ui_font_family() -> SharedString {
    #[cfg(target_os = "macos")]
    {
        SharedString::from(".AppleSystemUIFont")
    }
    #[cfg(target_os = "linux")]
    {
        SharedString::from("DejaVu Sans")
    }
    #[cfg(target_os = "windows")]
    {
        SharedString::from("Segoe UI")
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        SharedString::from("sans-serif")
    }
}

/// Platform-native monospace font family for code, diffs, and embedded PTY cells.
#[must_use]
pub fn mono_font_family() -> SharedString {
    #[cfg(target_os = "macos")]
    {
        // The system's own SF Mono. The family called so is there only when somebody installed it,
        // and without it every line of code paints in a face that is not monospaced.
        SharedString::from(".AppleSystemUIFontMonospaced")
    }
    #[cfg(target_os = "linux")]
    {
        SharedString::from("DejaVu Sans Mono")
    }
    #[cfg(target_os = "windows")]
    {
        SharedString::from("Cascadia Mono")
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        SharedString::from("monospace")
    }
}

/// How far along its way something is at `progress` of its time, moving along `curve`.
#[must_use]
pub fn eased(curve: CubicBezier, progress: f32) -> f32 {
    let [x1, y1, x2, y2] = curve.as_f32s();
    let at = |a: f32, b: f32, t: f32| {
        let left = 1. - t;
        3. * left * left * t * a + 3. * left * t * t * b + t * t * t
    };
    let (mut low, mut high) = (0., 1.);
    // Twelve halvings leave an error under a thousandth, less than a pixel of any travel.
    for _ in 0..12 {
        let middle = (low + high) / 2.;
        if at(x1, x2, middle) < progress {
            low = middle;
        } else {
            high = middle;
        }
    }
    at(y1, y2, (low + high) / 2.)
}

/// Converts an opaque `surco_tokens::Rgb` into a GPUI [`Hsla`].
#[must_use]
pub fn rgb_to_hsla(c: Rgb) -> Hsla {
    let packed = (u32::from(c.0) << 24) | (u32::from(c.1) << 16) | (u32::from(c.2) << 8) | 0xFF;
    rgba(packed).into()
}

/// Converts a translucent `surco_tokens::Rgba` into a GPUI [`Hsla`].
#[must_use]
pub fn rgba_to_hsla(c: TokenRgba) -> Hsla {
    let packed =
        (u32::from(c.0) << 24) | (u32::from(c.1) << 16) | (u32::from(c.2) << 8) | u32::from(c.3);
    rgba(packed).into()
}

/// `share` of `over` laid on `under`, both opaque: a tint that hides what it is painted over.
#[must_use]
pub fn tinted(over: Rgb, share: f32, under: Rgb) -> Hsla {
    let mixed = |over: u8, under: u8| {
        let under = f32::from(under);
        (f32::from(over) - under).mul_add(share, under).round() as u8
    };
    rgb_to_hsla(Rgb(
        mixed(over.0, under.0),
        mixed(over.1, under.1),
        mixed(over.2, under.2),
    ))
}

/// Maps `surco_tokens::TypeWeight` to GPUI [`FontWeight`].
#[must_use]
pub const fn font_weight(weight: TypeWeight) -> FontWeight {
    match weight {
        TypeWeight::Regular => FontWeight::NORMAL,
        TypeWeight::Medium => FontWeight::MEDIUM,
        TypeWeight::Semibold => FontWeight::SEMIBOLD,
        TypeWeight::Bold => FontWeight::BOLD,
    }
}

/// Active desktop theme carrying the resolved `surco_tokens::Theme`, mode, and zoom factor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DesktopTheme {
    pub tokens: Theme,
    pub mode: ThemeMode,
    pub zoom: f32,
}

impl Default for DesktopTheme {
    fn default() -> Self {
        Self::new(ThemeMode::System, WindowAppearance::Dark, 1.0)
    }
}

impl DesktopTheme {
    /// Builds a resolved [`DesktopTheme`] from `mode`, OS `appearance`, and clamped `zoom`.
    #[must_use]
    pub fn new(mode: ThemeMode, appearance: WindowAppearance, zoom: f32) -> Self {
        let clamped = if zoom.is_finite() {
            zoom.clamp(MIN_ZOOM, MAX_ZOOM)
        } else {
            1.0
        };
        Self {
            tokens: mode.resolve(appearance),
            mode,
            zoom: clamped,
        }
    }

    /// Updates tokens for a newly reported OS [`WindowAppearance`].
    pub fn sync_appearance(&mut self, appearance: WindowAppearance) {
        self.tokens = self.mode.resolve(appearance);
    }

    /// Sets a new [`ThemeMode`] and immediately resolves tokens for `appearance`.
    pub fn set_mode(&mut self, mode: ThemeMode, appearance: WindowAppearance) {
        self.mode = mode;
        self.tokens = mode.resolve(appearance);
    }

    /// Adjusts zoom by `delta`, clamping within `[MIN_ZOOM, MAX_ZOOM]`.
    pub fn adjust_zoom(&mut self, delta: f32) {
        self.zoom = ((self.zoom + delta) * 100.0).round() / 100.0;
        self.zoom = self.zoom.clamp(MIN_ZOOM, MAX_ZOOM);
    }

    /// Resets zoom to `100%` (`1.0`).
    pub fn reset_zoom(&mut self) {
        self.zoom = 1.0;
    }

    /// Formats zoom as a concise integer percentage label (for example `"100%"`).
    #[must_use]
    pub fn zoom_percent_label(&self) -> String {
        format!("{}%", (self.zoom * 100.0).round() as u32)
    }

    /// Scales a logical pixel measurement by the active zoom factor.
    #[must_use]
    pub fn scaled(&self, base_px: f32) -> Pixels {
        px((base_px * self.zoom).round())
    }

    /// Resolves a semantic typography role against the desktop `13px` base and zoom.
    #[must_use]
    pub fn type_px(&self, role: TypeRole) -> Pixels {
        let raw = self
            .tokens
            .typography
            .style(role)
            .size_from(DESKTOP_UI_BASE_PX);
        px((raw * self.zoom).max(10.0))
    }

    /// Resolves the code editor and terminal font size scaled by zoom.
    #[must_use]
    pub fn code_px(&self) -> Pixels {
        px((DESKTOP_CODE_PX * self.zoom).max(10.0))
    }

    /// Resolves compact monospace font size (`12px * zoom`) for metadata, badges, and logs.
    #[must_use]
    pub fn mono_compact_px(&self) -> Pixels {
        px((DESKTOP_MONO_COMPACT_PX * self.zoom).max(10.0))
    }

    /// Resolves the code editor and terminal line height scaled by zoom.
    #[must_use]
    pub fn code_line_px(&self) -> Pixels {
        px((DESKTOP_CODE_LINE_PX * self.zoom).round().max(14.0))
    }

    /// Resolves a `surco_tokens::Space` step into scaled GPUI pixels.
    #[must_use]
    pub fn space(&self, step: Space) -> Pixels {
        px(self.tokens.spacing.resolve(step, SPACING_ATOMIC_PX) * self.zoom)
    }

    /// Resolves a `surco_tokens::RadiusStep` into GPUI pixels.
    #[must_use]
    pub fn radius(&self, step: RadiusStep) -> Pixels {
        px(self.tokens.radius.resolve(step, RADIUS_ATOMIC_PX))
    }

    /// Converts a two-layer `surco_tokens::ElevationShadow` into GPUI [`BoxShadow`]s.
    #[must_use]
    pub fn shadow(&self, elevation: ElevationShadow) -> Vec<BoxShadow> {
        elevation
            .layers
            .iter()
            .map(|layer| {
                BoxShadow::new(
                    px(0.0),
                    px(f32::from(layer.offset_y)),
                    rgba_to_hsla(layer.color),
                )
                .blur_radius(px(f32::from(layer.blur)))
                .spread_radius(px(f32::from(layer.spread)))
            })
            .collect()
    }

    // Surface colors.
    #[must_use]
    pub fn surface_canvas(&self) -> Hsla {
        rgb_to_hsla(self.tokens.surfaces.canvas)
    }

    #[must_use]
    pub fn surface_subtle(&self) -> Hsla {
        rgb_to_hsla(self.tokens.surfaces.subtle)
    }

    #[must_use]
    pub fn surface_base(&self) -> Hsla {
        rgb_to_hsla(self.tokens.surfaces.base)
    }

    #[must_use]
    pub fn surface_raised(&self) -> Hsla {
        rgb_to_hsla(self.tokens.surfaces.raised)
    }

    #[must_use]
    pub fn surface_overlay(&self) -> Hsla {
        rgb_to_hsla(self.tokens.surfaces.overlay)
    }

    #[must_use]
    pub fn surface_scrim(&self) -> Hsla {
        rgba_to_hsla(self.tokens.surfaces.scrim)
    }

    // Ink colors.
    #[must_use]
    pub fn ink_primary(&self) -> Hsla {
        rgb_to_hsla(self.tokens.ink.primary)
    }

    #[must_use]
    pub fn ink_body(&self) -> Hsla {
        rgb_to_hsla(self.tokens.ink.body)
    }

    #[must_use]
    pub fn ink_muted(&self) -> Hsla {
        rgb_to_hsla(self.tokens.ink.muted)
    }

    #[must_use]
    pub fn ink_disabled(&self) -> Hsla {
        rgb_to_hsla(self.tokens.ink.disabled)
    }

    #[must_use]
    pub fn ink_inverse(&self) -> Hsla {
        rgb_to_hsla(self.tokens.ink.inverse)
    }

    // Borders.
    #[must_use]
    pub fn border_subtle(&self) -> Hsla {
        rgb_to_hsla(self.tokens.borders.subtle)
    }

    #[must_use]
    pub fn border_default(&self) -> Hsla {
        rgb_to_hsla(self.tokens.borders.default)
    }

    #[must_use]
    pub fn border_strong(&self) -> Hsla {
        rgb_to_hsla(self.tokens.borders.strong)
    }

    #[must_use]
    pub fn border_focus(&self) -> Hsla {
        rgb_to_hsla(self.tokens.borders.focus)
    }

    // Controls.
    #[must_use]
    pub fn control_highlight(&self) -> Hsla {
        rgb_to_hsla(self.tokens.controls.highlight)
    }

    #[must_use]
    pub fn control_active(&self) -> Hsla {
        rgb_to_hsla(self.tokens.controls.active)
    }

    #[must_use]
    pub fn control_selected(&self) -> Hsla {
        rgb_to_hsla(self.tokens.controls.selected)
    }

    #[must_use]
    pub fn control_selected_border(&self) -> Hsla {
        rgb_to_hsla(self.tokens.controls.selected_border)
    }

    #[must_use]
    pub fn control_primary_bg(&self) -> Hsla {
        rgb_to_hsla(self.tokens.controls.primary_bg)
    }

    #[must_use]
    pub fn control_primary_highlight(&self) -> Hsla {
        rgb_to_hsla(self.tokens.controls.primary_highlight)
    }

    #[must_use]
    pub fn control_primary_active(&self) -> Hsla {
        rgb_to_hsla(self.tokens.controls.primary_active)
    }

    #[must_use]
    pub fn control_primary_ink(&self) -> Hsla {
        rgb_to_hsla(self.tokens.controls.primary_ink)
    }

    // Bars.
    /// The ground that the unused length of a bar is drawn in.
    #[must_use]
    pub fn track(&self) -> Hsla {
        rgb_to_hsla(self.tokens.track())
    }

    /// The color of words, signs and bars with `tone`.
    #[must_use]
    pub fn tone_fg(&self, tone: Tone) -> Hsla {
        rgb_to_hsla(self.tokens.tone_fg(tone))
    }

    /// The shade of `tone` for a part of a bar that is lighter than the one in
    /// [`DesktopTheme::tone_fg`].
    #[must_use]
    pub fn tone_soft(&self, tone: Tone) -> Hsla {
        rgb_to_hsla(self.tokens.tone_soft(tone))
    }

    // Semantic tone foregrounds and backgrounds.

    #[must_use]
    pub fn tone_accent_fg(&self) -> Hsla {
        rgb_to_hsla(self.tokens.tones.accent.fg)
    }

    #[must_use]
    pub fn tone_accent_bg(&self) -> Hsla {
        rgb_to_hsla(self.tokens.tones.accent.bg)
    }

    #[must_use]
    pub fn tone_accent_border(&self) -> Hsla {
        rgb_to_hsla(self.tokens.tones.accent.border)
    }

    #[must_use]
    pub fn tone_success_fg(&self) -> Hsla {
        rgb_to_hsla(self.tokens.tones.success.fg)
    }

    #[must_use]
    pub fn tone_success_bg(&self) -> Hsla {
        rgb_to_hsla(self.tokens.tones.success.bg)
    }

    #[must_use]
    pub fn tone_warning_fg(&self) -> Hsla {
        rgb_to_hsla(self.tokens.tones.warning.fg)
    }

    #[must_use]
    pub fn tone_warning_bg(&self) -> Hsla {
        rgb_to_hsla(self.tokens.tones.warning.bg)
    }

    #[must_use]
    pub fn tone_warning_border(&self) -> Hsla {
        rgb_to_hsla(self.tokens.tones.warning.border)
    }

    #[must_use]
    pub fn tone_danger_fg(&self) -> Hsla {
        rgb_to_hsla(self.tokens.tones.danger.fg)
    }

    #[must_use]
    pub fn tone_danger_bg(&self) -> Hsla {
        rgb_to_hsla(self.tokens.tones.danger.bg)
    }

    #[must_use]
    pub fn tone_info_fg(&self) -> Hsla {
        rgb_to_hsla(self.tokens.tones.info.fg)
    }

    #[must_use]
    pub fn tone_info_bg(&self) -> Hsla {
        rgb_to_hsla(self.tokens.tones.info.bg)
    }

    // The marks of a drawing.

    /// The color of the marks of the `nth` thing a drawing tells apart, from zero.
    #[must_use]
    pub fn series(&self, nth: usize) -> Hsla {
        rgb_to_hsla(self.tokens.dataviz.at(nth))
    }

    /// `share` of the first of them on the ground of a card, for a mark that says less.
    #[must_use]
    pub fn data(&self, share: f32) -> Hsla {
        let data = self.tokens.dataviz.at(0);
        tinted(data, share, self.tokens.surfaces.base)
    }

    /// A mark of what is over, or not yet: it says that something is there and no more.
    #[must_use]
    pub fn data_faint(&self) -> Hsla {
        /// Under it, the mark does not stand out from the light ground.
        const FAINT: f32 = 0.72;
        tinted(self.tokens.borders.strong, FAINT, self.tokens.surfaces.base)
    }

    // Diff colors.
    #[must_use]
    pub fn diff_added_fg(&self) -> Hsla {
        rgb_to_hsla(self.tokens.diff.added_fg)
    }

    #[must_use]
    pub fn diff_added_bg(&self) -> Hsla {
        rgb_to_hsla(self.tokens.diff.added_bg)
    }

    #[must_use]
    pub fn diff_removed_fg(&self) -> Hsla {
        rgb_to_hsla(self.tokens.diff.removed_fg)
    }

    #[must_use]
    pub fn diff_removed_bg(&self) -> Hsla {
        rgb_to_hsla(self.tokens.diff.removed_bg)
    }

    /// Maps a `surco_tokens::Syntax` role 1:1 to a GPUI [`Hsla`] color from `SyntaxPalette`.
    #[must_use]
    pub fn syntax_color(&self, role: surco_tokens::Syntax) -> Hsla {
        rgb_to_hsla(self.tokens.syntax.color(role))
    }

    /// Maps an ANSI 0..=15 palette index to a token-derived GPUI color for the embedded PTY.
    #[must_use]
    pub fn ansi_color(&self, idx: u8) -> Hsla {
        let rgb = match idx {
            0 => self.tokens.surfaces.canvas,
            1 | 9 => self.tokens.tones.danger.fg,
            2 | 10 => self.tokens.tones.success.fg,
            3 | 11 => self.tokens.tones.warning.fg,
            4 | 12 => self.tokens.tones.accent.fg,
            5 | 13 => self.tokens.syntax.keyword,
            6 | 14 => self.tokens.tones.info.fg,
            7 => self.tokens.ink.body,
            8 => self.tokens.ink.muted,
            15 => self.tokens.ink.primary,
            other => ansi_256_rgb(other),
        };
        rgb_to_hsla(rgb)
    }
}

/// Converts xterm 256-color indices (`16..=255`) into sRGB triples.
#[must_use]
fn ansi_256_rgb(idx: u8) -> Rgb {
    if idx < 16 {
        return Rgb(211, 214, 221);
    }
    if idx >= 232 {
        let level = 8u8.saturating_add((idx - 232).saturating_mul(10));
        return Rgb(level, level, level);
    }
    let cube = idx - 16;
    let r = cube / 36;
    let g = (cube / 6) % 6;
    let b = cube % 6;
    let step = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
    Rgb(step(r), step(g), step(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_mode_resolves_all_four_surco_token_palettes_and_clamps_zoom() {
        let dark = DesktopTheme::new(ThemeMode::System, WindowAppearance::Dark, 1.0);
        assert_eq!(dark.tokens, Theme::dark());

        let light = DesktopTheme::new(ThemeMode::System, WindowAppearance::Light, 1.0);
        assert_eq!(light.tokens, Theme::light());

        let hc_dark = DesktopTheme::new(ThemeMode::HighContrastDark, WindowAppearance::Light, 1.0);
        assert_eq!(hc_dark.tokens, Theme::high_contrast_dark());
        assert_eq!(hc_dark.tokens.syntax.keyword, Rgb(213, 186, 255));

        let hc_light = DesktopTheme::new(ThemeMode::HighContrastLight, WindowAppearance::Dark, 1.0);
        assert_eq!(hc_light.tokens, Theme::high_contrast_light());

        let mut zoomed = DesktopTheme::new(ThemeMode::Dark, WindowAppearance::Dark, f32::NAN);
        assert_eq!(zoomed.zoom, 1.0);
        zoomed.adjust_zoom(2.0);
        assert_eq!(zoomed.zoom, MAX_ZOOM);
        zoomed.adjust_zoom(-5.0);
        assert_eq!(zoomed.zoom, MIN_ZOOM);
        zoomed.reset_zoom();
        assert_eq!(zoomed.zoom_percent_label(), "100%");
    }

    #[test]
    fn a_tint_goes_from_the_ground_to_the_whole_color() {
        let (ink, ground) = (Rgb(10, 200, 0), Rgb(110, 0, 255));
        assert_eq!(tinted(ink, 0., ground), rgb_to_hsla(ground));
        assert_eq!(tinted(ink, 1., ground), rgb_to_hsla(ink));
        assert_eq!(tinted(ink, 0.5, ground), rgb_to_hsla(Rgb(60, 100, 128)));
    }

    #[test]
    fn theme_mode_unknown_variant_deserializes_to_system() {
        let known: ThemeMode = serde_json::from_str(r#""high_contrast_dark""#).expect("known");
        assert_eq!(known, ThemeMode::HighContrastDark);
        let unknown: ThemeMode = serde_json::from_str(r#""solarized_future""#).expect("unknown");
        assert_eq!(unknown, ThemeMode::System);
    }
}
