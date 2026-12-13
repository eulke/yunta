//! Direct [`ratatui::backend::Backend`] implementation over [`surco_tty::RawTerminal`].
//!
//! Translates Ratatui buffer diffs into SGR escape sequences quantized through
//! [`surco_term::ColorDepth`] and flushes each frame inside a single `surco-tty`
//! synchronized update (`SYNC_BEGIN`..`SYNC_END`) with zero `crossterm` dependency.

use std::cell::Cell as StdCell;
use std::io;

use ratatui::backend::{Backend, ClearType, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Size};
use ratatui::style::{Color, Modifier};
use surco_term::{Ansi16, ColorDepth, ResolvedTermStyle, TermColor};
use surco_tty::{
    move_to, sgr_sequence, RawTerminal, CLEAR_DOWN, CLEAR_LINE, HIDE_CURSOR, HOME, SGR_RESET,
    SHOW_CURSOR, SYNC_BEGIN, SYNC_END,
};

use crate::geometry::{display_width, sanitize_terminal_text};

/// Fallback terminal width when the host cannot report window dimensions.
const FALLBACK_COLS: u16 = 80;

/// Fallback terminal height when the host cannot report window dimensions.
const FALLBACK_ROWS: u16 = 24;

/// Output sink abstraction allowing [`SurcoTtyBackend`] to drive either a real
/// [`RawTerminal`] or an in-memory capture buffer in unit tests.
pub trait FrameSink {
    /// Writes one complete synchronized terminal frame.
    fn write_frame(&mut self, bytes: &[u8]) -> io::Result<()>;

    /// Returns the current `(cols, rows)` terminal dimensions.
    fn terminal_size(&self) -> io::Result<(u16, u16)>;
}

impl FrameSink for &mut RawTerminal {
    fn write_frame(&mut self, bytes: &[u8]) -> io::Result<()> {
        RawTerminal::write_frame(self, bytes)
    }

    fn terminal_size(&self) -> io::Result<(u16, u16)> {
        self.size()
    }
}

/// Ratatui [`Backend`] backed directly by `surco-tty`.
pub struct SurcoTtyBackend<S: FrameSink> {
    sink: S,
    depth: ColorDepth,
    pending: String,
    cursor: Position,
    cursor_visible: bool,
    last_size: StdCell<Size>,
}

impl<'a> SurcoTtyBackend<&'a mut RawTerminal> {
    /// Wraps an entered [`RawTerminal`] with `depth` color quantization.
    #[must_use]
    pub fn new(terminal: &'a mut RawTerminal, depth: ColorDepth) -> Self {
        let (cols, rows) = terminal.size().unwrap_or((FALLBACK_COLS, FALLBACK_ROWS));
        Self::with_sink(terminal, depth, Size::new(cols, rows))
    }
}

impl<S: FrameSink> SurcoTtyBackend<S> {
    /// Constructs a backend over any [`FrameSink`] with initial `size`.
    #[must_use]
    pub fn with_sink(sink: S, depth: ColorDepth, size: Size) -> Self {
        Self {
            sink,
            depth,
            pending: String::with_capacity(4096),
            cursor: Position::new(0, 0),
            cursor_visible: false,
            last_size: StdCell::new(size),
        }
    }

    /// Grants shared access to the underlying sink.
    #[must_use]
    pub fn sink(&self) -> &S {
        &self.sink
    }

    /// Grants mutable access to the underlying sink (for suspend or editor handoff).
    pub fn sink_mut(&mut self) -> &mut S {
        &mut self.sink
    }

    /// Updates the color depth used when emitting SGR sequences.
    pub fn set_color_depth(&mut self, depth: ColorDepth) {
        self.depth = depth;
    }
}

impl<S: FrameSink> Backend for SurcoTtyBackend<S> {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let mut last_pos: Option<(u16, u16)> = None;
        let mut active_style: Option<ResolvedTermStyle> = None;

        for (x, y, cell) in content {
            let needs_move = match last_pos {
                Some((lx, ly)) => lx != x || ly != y,
                None => true,
            };
            if needs_move {
                self.pending.push_str(&move_to(x, y));
            }

            let resolved = resolve_ratatui_cell(cell, self.depth);
            if active_style != Some(resolved) {
                self.pending.push_str(SGR_RESET);
                // Under ColorDepth::Plain, fg/bg are already forced to TermColor::Default;
                // encode via Ansi16 depth so non-color attributes (BOLD/DIM/REVERSED/UNDERLINE)
                // remain visible for NO_COLOR legibility with zero color escape codes.
                let attr_depth = if self.depth == ColorDepth::Plain {
                    ColorDepth::Ansi16
                } else {
                    self.depth
                };
                let seq = sgr_sequence(resolved, attr_depth);
                self.pending.push_str(&seq);
                active_style = Some(resolved);
            }

            let sym = sanitize_terminal_text(cell.symbol());
            let sym_w = display_width(&sym);
            let (painted, advance) = if sym.is_empty() || sym_w == 0 {
                (" ", 1_u16)
            } else {
                (sym.as_str(), u16::try_from(sym_w).unwrap_or(1))
            };
            self.pending.push_str(painted);
            last_pos = Some((x.saturating_add(advance), y));
        }

        if active_style.is_some() {
            self.pending.push_str(SGR_RESET);
        }
        Ok(())
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.cursor_visible = false;
        self.pending.push_str(HIDE_CURSOR);
        Ok(())
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.cursor_visible = true;
        self.pending.push_str(SHOW_CURSOR);
        Ok(())
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        Ok(self.cursor)
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        let pos = position.into();
        self.cursor = pos;
        self.pending.push_str(&move_to(pos.x, pos.y));
        Ok(())
    }

    fn clear(&mut self) -> io::Result<()> {
        self.clear_region(ClearType::All)
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.pending.push_str(SGR_RESET);
        match clear_type {
            ClearType::All => {
                self.pending.push_str(HOME);
                self.pending.push_str(CLEAR_DOWN);
            }
            ClearType::AfterCursor => {
                self.pending.push_str(CLEAR_DOWN);
            }
            ClearType::BeforeCursor => {
                self.pending.push_str("\x1b[1J");
            }
            ClearType::CurrentLine => {
                self.pending.push_str("\x1b[2K");
            }
            ClearType::UntilNewLine => {
                self.pending.push_str(CLEAR_LINE);
            }
        }
        Ok(())
    }

    fn size(&self) -> io::Result<Size> {
        match self.sink.terminal_size() {
            Ok((cols, rows)) if cols > 0 && rows > 0 => {
                let sz = Size::new(cols, rows);
                self.last_size.set(sz);
                Ok(sz)
            }
            _ => Ok(self.last_size.get()),
        }
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        let columns_rows = self.size()?;
        Ok(WindowSize {
            columns_rows,
            pixels: Size::new(0, 0),
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut frame = String::with_capacity(self.pending.len() + 64);
        frame.push_str(SYNC_BEGIN);
        frame.push_str(&self.pending);
        self.pending.clear();
        if self.cursor_visible {
            frame.push_str(&move_to(self.cursor.x, self.cursor.y));
            frame.push_str(SHOW_CURSOR);
        } else {
            frame.push_str(HIDE_CURSOR);
        }
        frame.push_str(SYNC_END);
        self.sink.write_frame(frame.as_bytes())
    }
}

fn resolve_ratatui_cell(cell: &Cell, depth: ColorDepth) -> ResolvedTermStyle {
    let mods = cell.modifier;
    let fg = if depth == ColorDepth::Plain {
        TermColor::Default
    } else {
        ratatui_to_term_color(cell.fg, depth)
    };
    let bg = if depth == ColorDepth::Plain {
        TermColor::Default
    } else {
        ratatui_to_term_color(cell.bg, depth)
    };
    ResolvedTermStyle {
        fg,
        bg,
        bold: mods.contains(Modifier::BOLD),
        dim: mods.contains(Modifier::DIM),
        italic: mods.contains(Modifier::ITALIC),
        underline: mods.contains(Modifier::UNDERLINED),
        strikethrough: mods.contains(Modifier::CROSSED_OUT),
        reverse: mods.contains(Modifier::REVERSED),
    }
}

fn ratatui_to_term_color(color: Color, depth: ColorDepth) -> TermColor {
    match color {
        Color::Reset => TermColor::Default,
        Color::Black => TermColor::Ansi16(Ansi16::Black),
        Color::Red => TermColor::Ansi16(Ansi16::Red),
        Color::Green => TermColor::Ansi16(Ansi16::Green),
        Color::Yellow => TermColor::Ansi16(Ansi16::Yellow),
        Color::Blue => TermColor::Ansi16(Ansi16::Blue),
        Color::Magenta => TermColor::Ansi16(Ansi16::Magenta),
        Color::Cyan => TermColor::Ansi16(Ansi16::Cyan),
        Color::Gray => TermColor::Ansi16(Ansi16::White),
        Color::DarkGray => TermColor::Ansi16(Ansi16::BrightBlack),
        Color::LightRed => TermColor::Ansi16(Ansi16::BrightRed),
        Color::LightGreen => TermColor::Ansi16(Ansi16::BrightGreen),
        Color::LightYellow => TermColor::Ansi16(Ansi16::BrightYellow),
        Color::LightBlue => TermColor::Ansi16(Ansi16::BrightBlue),
        Color::LightMagenta => TermColor::Ansi16(Ansi16::BrightMagenta),
        Color::LightCyan => TermColor::Ansi16(Ansi16::BrightCyan),
        Color::White => TermColor::Ansi16(Ansi16::BrightWhite),
        Color::Indexed(idx) => match depth {
            ColorDepth::Plain => TermColor::Default,
            ColorDepth::Ansi16 => {
                let rgb = surco_term::color::ansi256_rgb(idx);
                TermColor::Ansi16(surco_term::nearest_ansi16(rgb))
            }
            ColorDepth::Ansi256 | ColorDepth::Truecolor => TermColor::Ansi256(idx),
        },
        Color::Rgb(r, g, b) => surco_term::quantize(surco_tokens::Rgb::new(r, g, b), depth),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::widgets::Paragraph;
    use ratatui::Terminal;

    struct MemorySink {
        frames: Vec<String>,
        size: (u16, u16),
    }

    impl FrameSink for MemorySink {
        fn write_frame(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.frames
                .push(String::from_utf8_lossy(bytes).into_owned());
            Ok(())
        }

        fn terminal_size(&self) -> io::Result<(u16, u16)> {
            Ok(self.size)
        }
    }

    #[test]
    fn wraps_every_frame_in_single_synchronized_update_and_honors_plain_depth() {
        let sink = MemorySink {
            frames: Vec::new(),
            size: (40, 6),
        };
        let backend = SurcoTtyBackend::with_sink(sink, ColorDepth::Plain, Size::new(40, 6));
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                use ratatui::style::Style;
                use ratatui::text::{Line, Span};
                let styled = Line::from(vec![
                    Span::styled(
                        "hello",
                        Style::default()
                            .fg(Color::Rgb(255, 100, 0))
                            .add_modifier(Modifier::BOLD | Modifier::REVERSED),
                    ),
                    Span::raw(" 日本語"),
                ]);
                f.render_widget(Paragraph::new(styled), f.area());
            })
            .unwrap();

        let frames = &terminal.backend().sink().frames;
        assert_eq!(frames.len(), 1);
        let frame = &frames[0];
        assert!(frame.starts_with(SYNC_BEGIN));
        assert!(frame.ends_with(SYNC_END));
        // Ratatui diff omits the unchanged space at column 5 and jumps to column 6 before wide CJK chars;
        // once at column 6, our 2-cell width advance keeps all three CJK glyphs contiguous with zero extra moves.
        assert!(
            frame.contains("hello"),
            "expected ASCII prefix in frame: {frame:?}"
        );
        assert!(
            frame.contains("日本語"),
            "expected contiguous CJK wide glyphs in frame: {frame:?}"
        );
        assert!(
            frame.contains("\x1b[1;7m") || (frame.contains(";7m") && frame.contains("1;")),
            "Plain depth must preserve BOLD/REVERSED SGR attributes for monochrome legibility: {frame:?}"
        );
        assert!(
            !frame.contains("\x1b[38;")
                && !frame.contains("\x1b[48;")
                && !frame.contains(";38;")
                && !frame.contains(";48;")
                && !frame.contains(";31")
                && !frame.contains(";41"),
            "Plain depth must not emit color SGR sequences: {frame:?}"
        );
    }
}
