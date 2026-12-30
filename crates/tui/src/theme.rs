//! Terminal visual theme adapting [`surco_tokens::Theme`] and
//! [`surco_term::TermPalette`] directly to [`ratatui::style::Style`].
//!
//! Honors `NO_COLOR`, `YUNTA_LOOK`, `YUNTA_GLYPHS`, and `YUNTA_MOTION`, and
//! ensures monochrome (`Plain`) output remains fully legible through reverse
//! video, bold weight, and explicit textual markers.

use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::border;
use surco_cli::{ColorWhen, EnvNames, TerminalEnv};
use surco_term::{Ansi16, ColorDepth, GlyphSet, TermColor, TermPalette};
use surco_tokens::{Theme, Tone};
use yunta_domain::breakdown::counted;
use yunta_domain::config::AgentProfileIcon;
use yunta_domain::grant::grouped;
use yunta_domain::mark::Mark;
use yunta_render::mark::tone_of;

/// Terminals disagree on the width of pictographs. The icon's name fits the same cells in
/// plain, ASCII and color terminals.
pub(crate) fn with_agent_profile_icon(label: &str, icon: Option<AgentProfileIcon>) -> String {
    match icon {
        Some(icon) => format!("[{}] {label}", icon.label()),
        None => label.to_owned(),
    }
}

/// Names the configured agent profile beside its work. Where the label already gives the role,
/// only a fallback or a reviewer working under another name needs both names.
pub(crate) fn with_agent_profile(
    words: &str,
    role: Option<&str>,
    agent_profile: &str,
    icon: Option<AgentProfileIcon>,
) -> String {
    match icon {
        Some(_) if role == Some(agent_profile) => with_agent_profile_icon(words, icon),
        Some(_) if !agent_profile.is_empty() => {
            format!("{} · {words}", with_agent_profile_icon(agent_profile, icon))
        }
        _ => words.to_owned(),
    }
}

/// Environment variable names governing Yunta TUI theme, hyperlinks, glyphs, and motion.
pub const YUNTA_TUI_ENV_NAMES: EnvNames = EnvNames::new(
    "YUNTA_LOOK",
    "YUNTA_HYPERLINKS",
    "YUNTA_GLYPHS",
    "YUNTA_MOTION",
);

/// Resolved Ratatui theme and glyph bundle derived from `surco-tokens`.
#[derive(Debug, Clone)]
pub struct TuiTheme {
    pub surco_theme: Theme,
    pub palette: TermPalette,
    pub depth: ColorDepth,
    pub glyphs: GlyphSet,
    pub reduced_motion: bool,
    pub hyperlinks: bool,
}

impl TuiTheme {
    /// Detects terminal capabilities from process environment variables and `--color`.
    #[must_use]
    pub fn detect(color_when: ColorWhen) -> Self {
        Self::from_lookup(|k| std::env::var(k).ok(), color_when)
    }

    /// Detects terminal capabilities from a custom environment lookup closure.
    #[must_use]
    pub fn from_lookup<F>(mut lookup: F, color_when: ColorWhen) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        let look_override = lookup(YUNTA_TUI_ENV_NAMES.look);
        let env = TerminalEnv::from_lookup(lookup, &YUNTA_TUI_ENV_NAMES, true, true);
        let surco_theme = resolve_theme_from_look(look_override.as_deref(), env.theme());
        let depth = env.color_depth(true, color_when);
        let glyphs = env.glyphs();
        let reduced_motion = env.reduced_motion();
        let hyperlinks = env.hyperlinks(true, color_when);
        Self::new(surco_theme, depth, glyphs, reduced_motion, hyperlinks)
    }

    /// Constructs a deterministic theme for tests or explicit overrides.
    #[must_use]
    pub fn new(
        surco_theme: Theme,
        depth: ColorDepth,
        glyphs: GlyphSet,
        reduced_motion: bool,
        hyperlinks: bool,
    ) -> Self {
        let palette = TermPalette::from_theme(&surco_theme, depth);
        Self {
            surco_theme,
            palette,
            depth,
            glyphs,
            reduced_motion,
            hyperlinks,
        }
    }

    /// Plain monochrome Unicode theme for deterministic headless tests.
    #[must_use]
    pub fn plain_unicode() -> Self {
        Self::new(
            Theme::dark(),
            ColorDepth::Plain,
            GlyphSet::Unicode,
            true,
            false,
        )
    }

    /// Plain monochrome ASCII theme for deterministic fallback tests.
    #[must_use]
    pub fn plain_ascii() -> Self {
        Self::new(
            Theme::dark(),
            ColorDepth::Plain,
            GlyphSet::Ascii,
            true,
            false,
        )
    }

    /// Maps a [`TermColor`] to a [`ratatui::style::Color`].
    #[must_use]
    pub fn to_color(&self, tc: TermColor) -> Color {
        if self.depth == ColorDepth::Plain {
            return Color::Reset;
        }
        match tc {
            TermColor::Default => Color::Reset,
            TermColor::Ansi16(code) => ansi16_to_ratatui(code),
            TermColor::Ansi256(idx) => Color::Indexed(idx),
            TermColor::Rgb(r, g, b) => Color::Rgb(r, g, b),
        }
    }

    /// Base canvas style.
    #[must_use]
    pub fn canvas(&self) -> Style {
        if self.depth == ColorDepth::Plain {
            Style::default()
        } else {
            Style::default()
                .fg(self.to_color(self.palette.ink.body))
                .bg(self.to_color(self.palette.surfaces.canvas))
        }
    }

    /// Pane interior surface style.
    #[must_use]
    pub fn surface(&self) -> Style {
        if self.depth == ColorDepth::Plain {
            Style::default()
        } else {
            Style::default()
                .fg(self.to_color(self.palette.ink.body))
                .bg(self.to_color(self.palette.surfaces.base))
        }
    }

    /// Subtle footer / status strip style.
    #[must_use]
    pub fn subtle(&self) -> Style {
        if self.depth == ColorDepth::Plain {
            Style::default()
        } else {
            Style::default()
                .fg(self.to_color(self.palette.ink.body))
                .bg(self.to_color(self.palette.surfaces.subtle))
        }
    }

    /// Popup / overlay surface style.
    #[must_use]
    pub fn overlay(&self) -> Style {
        if self.depth == ColorDepth::Plain {
            Style::default()
        } else {
            Style::default()
                .fg(self.to_color(self.palette.ink.primary))
                .bg(self.to_color(self.palette.surfaces.overlay))
        }
    }

    /// Primary prominent text style.
    #[must_use]
    pub fn primary(&self) -> Style {
        Style::default()
            .fg(self.to_color(self.palette.ink.primary))
            .add_modifier(Modifier::BOLD)
    }

    /// Standard body text style.
    #[must_use]
    pub fn body(&self) -> Style {
        Style::default().fg(self.to_color(self.palette.ink.body))
    }

    /// Muted metadata style.
    #[must_use]
    pub fn muted(&self) -> Style {
        if self.depth == ColorDepth::Plain {
            Style::default().add_modifier(Modifier::DIM)
        } else {
            Style::default().fg(self.to_color(self.palette.ink.muted))
        }
    }

    /// Selected list row style, falling back to reverse video in monochrome mode.
    #[must_use]
    pub fn selected(&self) -> Style {
        if self.depth == ColorDepth::Plain {
            Style::default()
                .add_modifier(Modifier::REVERSED)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(self.to_color(self.palette.ink.primary))
                .bg(self.to_color(self.palette.controls.selected))
                .add_modifier(Modifier::BOLD)
        }
    }

    /// Default or focused pane border style.
    #[must_use]
    pub fn border(&self, focused: bool) -> Style {
        if self.depth == ColorDepth::Plain {
            if focused {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            }
        } else if focused {
            Style::default().fg(self.to_color(self.palette.borders.focus))
        } else {
            Style::default().fg(self.to_color(self.palette.borders.default))
        }
    }

    /// Semantic tone foreground style.
    #[must_use]
    pub fn tone(&self, tone: Tone) -> Style {
        if self.depth == ColorDepth::Plain {
            return match tone {
                Tone::Strong | Tone::Danger | Tone::Warning => {
                    Style::default().add_modifier(Modifier::BOLD)
                }
                Tone::Muted => Style::default().add_modifier(Modifier::DIM),
                _ => Style::default(),
            };
        }
        match tone {
            Tone::Default => Style::default().fg(self.to_color(self.palette.ink.body)),
            Tone::Strong => Style::default()
                .fg(self.to_color(self.palette.ink.primary))
                .add_modifier(Modifier::BOLD),
            Tone::Muted => Style::default().fg(self.to_color(self.palette.ink.muted)),
            Tone::Accent => Style::default().fg(self.to_color(self.palette.tones.accent.fg)),
            Tone::Success => Style::default().fg(self.to_color(self.palette.tones.success.fg)),
            Tone::Warning => Style::default().fg(self.to_color(self.palette.tones.warning.fg)),
            Tone::Danger => Style::default()
                .fg(self.to_color(self.palette.tones.danger.fg))
                .add_modifier(Modifier::BOLD),
            Tone::Info => Style::default().fg(self.to_color(self.palette.tones.info.fg)),
        }
    }

    /// A choice a person changed from what it was. The accent says so, and an underline where there
    /// is no color.
    #[must_use]
    pub fn changed(&self) -> Style {
        let accent = self.tone(Tone::Accent);
        if self.depth == ColorDepth::Plain {
            accent.add_modifier(Modifier::UNDERLINED)
        } else {
            accent
        }
    }

    /// Words that lead somewhere else. They stand among others, so an underline tells them apart
    /// where the accent does not.
    #[must_use]
    pub fn link(&self) -> Style {
        self.tone(Tone::Accent).add_modifier(Modifier::UNDERLINED)
    }

    /// Diff added line style.
    #[must_use]
    pub fn diff_added(&self, emphasized: bool) -> Style {
        if self.depth == ColorDepth::Plain {
            if emphasized {
                Style::default().add_modifier(Modifier::REVERSED)
            } else {
                Style::default()
            }
        } else {
            let bg = if emphasized {
                self.palette.diff.added_emphasis
            } else {
                self.palette.diff.added_bg
            };
            Style::default()
                .fg(self.to_color(self.palette.diff.added_fg))
                .bg(self.to_color(bg))
        }
    }

    /// Diff removed line style.
    #[must_use]
    pub fn diff_removed(&self, emphasized: bool) -> Style {
        if self.depth == ColorDepth::Plain {
            if emphasized {
                Style::default().add_modifier(Modifier::REVERSED)
            } else {
                Style::default()
            }
        } else {
            let bg = if emphasized {
                self.palette.diff.removed_emphasis
            } else {
                self.palette.diff.removed_bg
            };
            Style::default()
                .fg(self.to_color(self.palette.diff.removed_fg))
                .bg(self.to_color(bg))
        }
    }

    /// Ratatui border glyph set honoring `GlyphSet`.
    #[must_use]
    pub const fn border_set(&self) -> border::Set<'static> {
        match self.glyphs {
            GlyphSet::Unicode => border::PLAIN,
            GlyphSet::Ascii => border::Set {
                top_left: "+",
                top_right: "+",
                bottom_left: "+",
                bottom_right: "+",
                vertical_left: "|",
                vertical_right: "|",
                horizontal_top: "-",
                horizontal_bottom: "-",
            },
        }
    }

    /// Row cursor glyph (`▸` or `>`).
    #[must_use]
    pub const fn cursor_glyph(&self) -> &'static str {
        match self.glyphs {
            GlyphSet::Unicode => "▸",
            GlyphSet::Ascii => ">",
        }
    }

    /// What follows the words of something that opens (`▾` or `v`).
    #[must_use]
    pub const fn opens_glyph(&self) -> &'static str {
        match self.glyphs {
            GlyphSet::Unicode => "▾",
            GlyphSet::Ascii => "v",
        }
    }

    /// Another model comes in (`⇄` or `~`).
    #[must_use]
    pub const fn relay_glyph(&self) -> &'static str {
        match self.glyphs {
            GlyphSet::Unicode => "⇄",
            GlyphSet::Ascii => "~",
        }
    }

    /// What runs down the side of what another model says (`┆` or `:`).
    #[must_use]
    pub const fn along_glyph(&self) -> &'static str {
        match self.glyphs {
            GlyphSet::Unicode => "┆",
            GlyphSet::Ascii => ":",
        }
    }

    /// The choice in force in a list (`●` or `*`).
    #[must_use]
    pub const fn in_force_glyph(&self) -> &'static str {
        match self.glyphs {
            GlyphSet::Unicode => "●",
            GlyphSet::Ascii => "*",
        }
    }

    /// A choice that is not in force, beside the one that is (`○` or `o`).
    #[must_use]
    pub const fn not_in_force_glyph(&self) -> &'static str {
        match self.glyphs {
            GlyphSet::Unicode => "○",
            GlyphSet::Ascii => "o",
        }
    }

    /// What has no way back (`■` or `#`).
    #[must_use]
    pub const fn final_glyph(&self) -> &'static str {
        match self.glyphs {
            GlyphSet::Unicode => "■",
            GlyphSet::Ascii => "#",
        }
    }

    /// What has a way back, or a last moment for it (`↶` or `<`).
    #[must_use]
    pub const fn undo_glyph(&self) -> &'static str {
        match self.glyphs {
            GlyphSet::Unicode => "↶",
            GlyphSet::Ascii => "<",
        }
    }

    /// What goes before the title of a list that has another to go back to (`‹` or `<`).
    #[must_use]
    pub const fn back_glyph(&self) -> &'static str {
        match self.glyphs {
            GlyphSet::Unicode => "‹",
            GlyphSet::Ascii => "<",
        }
    }

    /// The keys that go up and down, as the key bar names them.
    #[must_use]
    pub const fn up_down_keys(&self) -> &'static str {
        match self.glyphs {
            GlyphSet::Unicode => "↑↓",
            GlyphSet::Ascii => "Up/Down",
        }
    }

    #[must_use]
    pub const fn down_key(&self) -> &'static str {
        match self.glyphs {
            GlyphSet::Unicode => "↓",
            GlyphSet::Ascii => "Down",
        }
    }

    #[must_use]
    pub const fn left_right_keys(&self) -> &'static str {
        match self.glyphs {
            GlyphSet::Unicode => "←→",
            GlyphSet::Ascii => "Left/Right",
        }
    }

    /// What joins two stops of a route (`──` or `--`).
    #[must_use]
    pub const fn route_link(&self) -> &'static str {
        match self.glyphs {
            GlyphSet::Unicode => "──",
            GlyphSet::Ascii => "--",
        }
    }

    /// What follows the words of something open, which closes (`▴` or `^`).
    #[must_use]
    pub const fn closes_glyph(&self) -> &'static str {
        match self.glyphs {
            GlyphSet::Unicode => "▴",
            GlyphSet::Ascii => "^",
        }
    }

    /// What the words of a person start with in a conversation (`›` or `>`).
    #[must_use]
    pub const fn said_glyph(&self) -> &'static str {
        match self.glyphs {
            GlyphSet::Unicode => "›",
            GlyphSet::Ascii => ">",
        }
    }

    /// `text` of a drawing in the glyphs this terminal has. Each sign gives one of as many cells,
    /// so that what stands in columns stays in them.
    #[must_use]
    pub fn drawn(&self, text: &str) -> String {
        // The shades keep how dense they are.
        const IN_ASCII: [(char, char); 26] = [
            ('█', '#'),
            ('▓', '%'),
            ('▒', ':'),
            ('░', '.'),
            ('▚', 'x'),
            ('▞', '?'),
            ('▄', '_'),
            ('═', '='),
            ('─', '-'),
            ('│', '|'),
            ('├', '+'),
            ('┤', '+'),
            ('┼', '+'),
            ('┌', '+'),
            ('┐', '+'),
            ('└', '+'),
            ('┘', '+'),
            ('◆', '?'),
            ('·', ','),
            ('→', '>'),
            ('←', '<'),
            ('↓', 'v'),
            ('↑', '^'),
            ('↗', '^'),
            ('‹', '<'),
            ('…', '.'),
        ];
        if self.glyphs == GlyphSet::Unicode || text.is_ascii() {
            return text.to_string();
        }
        let sign = |sign: char| {
            let known = IN_ASCII.iter().find(|(glyph, _)| *glyph == sign);
            known.map_or(sign, |(_, ascii)| *ascii)
        };
        self.words(&text.chars().map(sign).collect::<String>())
    }

    /// `text` with the marks a shared model and a screen write in, in the glyphs this terminal
    /// has.
    #[must_use]
    pub fn words(&self, text: &str) -> String {
        const IN_ASCII: [(char, &str); 17] = [
            ('·', "-"),
            ('…', "..."),
            ('→', "->"),
            ('↩', "<-"),
            ('←', "<-"),
            ('›', ">"),
            ('−', "-"),
            ('×', "x"),
            ('±', "~"),
            ('▾', "v"),
            ('↑', "Up"),
            ('↓', "Down"),
            ('“', "\""),
            ('”', "\""),
            ('’', "'"),
            // The two dashes a text may have.
            ('\u{2013}', "-"),
            ('\u{2014}', "-"),
        ];
        if self.glyphs == GlyphSet::Unicode || text.is_ascii() {
            return text.to_string();
        }
        let mut words = String::with_capacity(text.len());
        for sign in text.chars() {
            match IN_ASCII.iter().find(|(glyph, _)| *glyph == sign) {
                Some((_, ascii)) => words.push_str(ascii),
                None => words.push(sign),
            }
        }
        words
    }

    /// Whether nothing here can be told apart by its color.
    #[must_use]
    pub fn is_plain(&self) -> bool {
        self.depth == ColorDepth::Plain
    }

    /// Something to press. The main one stands out, by its weight where there is no color.
    #[must_use]
    pub fn button(&self, main: bool) -> Style {
        let controls = &self.palette.controls;
        let style = match (self.is_plain(), main) {
            (true, _) => Style::default(),
            (false, true) => Style::default()
                .fg(self.to_color(controls.primary_ink))
                .bg(self.to_color(controls.primary_bg)),
            (false, false) => Style::default()
                .fg(self.to_color(self.palette.ink.body))
                .bg(self.to_color(self.palette.surfaces.raised)),
        };
        if main {
            style.add_modifier(Modifier::BOLD)
        } else {
            style
        }
    }

    /// What stands around the words of a button, which no color tells apart without a frame.
    #[must_use]
    pub fn button_frame(&self) -> [&'static str; 2] {
        if self.is_plain() {
            ["[", "]"]
        } else {
            [" ", " "]
        }
    }

    /// What the engine says, as a terminal shows it. The backticks mark code for a surface that has
    /// a typeface for it.
    #[must_use]
    pub fn said(&self, text: &str) -> String {
        self.words(&text.replace('`', ""))
    }

    /// Selected passage bar glyph (`┃` or `#`).
    #[must_use]
    pub const fn passage_bar(&self) -> &'static str {
        match self.glyphs {
            GlyphSet::Unicode => "┃",
            GlyphSet::Ascii => "#",
        }
    }

    /// Ellipsis token (`…` or `...`).
    #[must_use]
    pub const fn ellipsis(&self) -> &'static str {
        match self.glyphs {
            GlyphSet::Unicode => "…",
            GlyphSet::Ascii => "...",
        }
    }

    /// What goes between two facts of a row. Its plain form is no bar, which marks a limit.
    #[must_use]
    pub const fn sep(&self) -> &'static str {
        match self.glyphs {
            GlyphSet::Unicode => "·",
            GlyphSet::Ascii => "-",
        }
    }

    /// The drawing of a state, painted in the style of [`Self::sign`]. Alone it does not tell a
    /// failure that waits for a person from one that nobody is asked about.
    #[must_use]
    pub const fn glyph(&self, mark: Mark) -> &'static str {
        // by hand: the one drawing of each mark
        match (self.glyphs, mark) {
            (GlyphSet::Unicode, Mark::FailedNeedsYou | Mark::Failed) => "✕",
            (GlyphSet::Unicode, Mark::NeedsYou | Mark::Asked) => "?",
            (GlyphSet::Unicode, Mark::Running) => "●",
            (GlyphSet::Unicode, Mark::Stopped) => "■",
            (GlyphSet::Unicode, Mark::NotStarted) => "·",
            (GlyphSet::Unicode, Mark::NotNeeded) => "−",
            (GlyphSet::Unicode, Mark::Done) => "✓",
            (GlyphSet::Unicode, Mark::SentBack) => "←",
            (GlyphSet::Ascii, Mark::FailedNeedsYou | Mark::Failed) => "x",
            (GlyphSet::Ascii, Mark::NeedsYou) => "?",
            (GlyphSet::Ascii, Mark::Asked) => "q",
            (GlyphSet::Ascii, Mark::Running) => "*",
            (GlyphSet::Ascii, Mark::Stopped) => "#",
            (GlyphSet::Ascii, Mark::NotStarted) => ".",
            (GlyphSet::Ascii, Mark::NotNeeded) => "-",
            (GlyphSet::Ascii, Mark::Done) => "+",
            (GlyphSet::Ascii, Mark::SentBack) => "<",
        }
    }

    /// The style of the glyph of a state: its cell reversed, which reads as a solid sign, while a
    /// person's answer is missing.
    #[must_use]
    pub fn sign(&self, mark: Mark) -> Style {
        let style = self.tone(tone_of(mark));
        if mark.asks() {
            style.add_modifier(Modifier::REVERSED)
        } else {
            style
        }
    }

    /// How many times the run came to a step: `↻ 4`, or `4 visits`.
    #[must_use]
    pub fn visits(&self, total: u32) -> String {
        match self.glyphs {
            GlyphSet::Unicode => format!("↻ {}", grouped(u64::from(total))),
            GlyphSet::Ascii => counted(total as usize, "visit", "visits"),
        }
    }

    /// The icon of a gate that the run has not reached. It is the kind of the step and no state.
    #[must_use]
    pub const fn gate_glyph(&self) -> &'static str {
        match self.glyphs {
            GlyphSet::Unicode => "◆",
            GlyphSet::Ascii => "<>",
        }
    }
}

fn resolve_theme_from_look(raw: Option<&str>, fallback: Theme) -> Theme {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return fallback;
    };
    match val.to_ascii_lowercase().as_str() {
        "dark" => Theme::dark(),
        "light" => Theme::light(),
        "hc-dark" | "high-contrast-dark" | "high_contrast_dark" => Theme::high_contrast_dark(),
        "hc-light" | "high-contrast-light" | "high_contrast_light" => Theme::high_contrast_light(),
        _ => fallback,
    }
}

fn ansi16_to_ratatui(code: Ansi16) -> Color {
    match code {
        Ansi16::Black => Color::Black,
        Ansi16::Red => Color::Red,
        Ansi16::Green => Color::Green,
        Ansi16::Yellow => Color::Yellow,
        Ansi16::Blue => Color::Blue,
        Ansi16::Magenta => Color::Magenta,
        Ansi16::Cyan => Color::Cyan,
        Ansi16::White => Color::Gray,
        Ansi16::BrightBlack => Color::DarkGray,
        Ansi16::BrightRed => Color::LightRed,
        Ansi16::BrightGreen => Color::LightGreen,
        Ansi16::BrightYellow => Color::LightYellow,
        Ansi16::BrightBlue => Color::LightBlue,
        Ansi16::BrightMagenta => Color::LightMagenta,
        Ansi16::BrightCyan => Color::LightCyan,
        Ansi16::BrightWhite => Color::White,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_all_four_surco_themes_and_no_color_monochrome() {
        let hc_dark = TuiTheme::from_lookup(
            |k| (k == "YUNTA_LOOK").then(|| "high-contrast-dark".to_string()),
            ColorWhen::Always,
        );
        assert!(hc_dark.surco_theme.high_contrast);
        assert!(hc_dark.surco_theme.is_dark());

        let hc_light = TuiTheme::from_lookup(
            |k| (k == "YUNTA_LOOK").then(|| "hc-light".to_string()),
            ColorWhen::Always,
        );
        assert!(hc_light.surco_theme.high_contrast);
        assert!(!hc_light.surco_theme.is_dark());

        let mono = TuiTheme::from_lookup(
            |k| (k == "NO_COLOR").then(|| "1".to_string()),
            ColorWhen::Auto,
        );
        assert_eq!(mono.depth, ColorDepth::Plain);
        assert!(mono.selected().add_modifier.contains(Modifier::REVERSED));
    }
}
