//! What a screen looks like, kept in files. A text test says that a word is there; only its
//! picture says where, in what ink and beside what.
//!
//! A color never moves a cell, so every terminal at every width would say most things many times.
//! [`TERMINALS`] keeps each fact in one place: the terminal with no color has every width, because
//! it holds the layout; the ones with color have one, because they hold the inks; and the one with
//! ASCII glyphs has the narrowest, where a mark written in more cells (`...`, `->`) breaks a row
//! first.
//!
//! `YUNTA_RECORD=1` writes the files, and their diff is what a reviewer reads. An escape reads as
//! `^[`, so a file with color opens as text.

use std::path::Path;

use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use surco_term::{ColorDepth, GlyphSet};
use surco_tokens::Theme;

use crate::theme::TuiTheme;

/// Set it to write the files instead of comparing with them.
const RECORD: &str = "YUNTA_RECORD";

/// A way a terminal has of painting, and the sizes it is painted at.
struct Terminal {
    /// What its files are called.
    name: &'static str,
    depth: ColorDepth,
    glyphs: GlyphSet,
    sizes: &'static [(u16, u16)],
}

/// The size every program expects.
const NARROW: (u16, u16) = (80, 24);

/// One a little roomier.
const ROOMIER: (u16, u16) = (100, 24);

const WIDE: (u16, u16) = (140, 30);

const TERMINALS: [Terminal; 4] = [
    Terminal {
        name: "no-color",
        depth: ColorDepth::Plain,
        glyphs: GlyphSet::Unicode,
        sizes: &[NARROW, ROOMIER, WIDE],
    },
    Terminal {
        name: "24-bit",
        depth: ColorDepth::Truecolor,
        glyphs: GlyphSet::Unicode,
        sizes: &[ROOMIER],
    },
    Terminal {
        name: "16-colors",
        depth: ColorDepth::Ansi16,
        glyphs: GlyphSet::Unicode,
        sizes: &[ROOMIER],
    },
    Terminal {
        name: "ascii",
        depth: ColorDepth::Plain,
        glyphs: GlyphSet::Ascii,
        sizes: &[NARROW],
    },
];

/// What a file keeps of a painted grid, behind its title.
pub(in crate::views) struct Picture {
    title: String,
    grid: Buffer,
    area: Rect,
}

impl Picture {
    /// All of `grid`, which shows `what`.
    pub(in crate::views) fn whole(what: &str, grid: Buffer) -> Self {
        let area = grid.area;
        Self::of(what, grid, area)
    }

    /// `area` of `grid`, which shows `what`.
    pub(in crate::views) fn of(what: &str, grid: Buffer, area: Rect) -> Self {
        Self {
            title: format!("{} columns, {what}", grid.area.width),
            area: area.intersection(grid.area),
            grid,
        }
    }

    /// The rows with the escapes that ink them, over `canvas`. What has the ink of the canvas
    /// needs none, and nothing trails a row.
    fn rows(&self, canvas: Style) -> String {
        let area = self.area;
        let rows = (area.top()..area.bottom()).map(|y| {
            let cells = (area.left()..area.right()).filter_map(|x| self.grid.cell((x, y)));
            let cells: Vec<(&str, String)> = cells
                .map(|cell| (cell.symbol(), ink(cell, canvas)))
                .collect();
            let blank = |cell: &&(&str, String)| cell.0 == " " && cell.1.is_empty();
            let ends = cells.len() - cells.iter().rev().take_while(blank).count();
            let mut row = String::new();
            let mut inked = String::new();
            // A wide glyph has the cell behind it too.
            let mut covered = 0;
            for (symbol, ink) in cells.into_iter().take(ends) {
                if covered > 0 {
                    covered -= 1;
                    continue;
                }
                covered = surco_term::display_width(symbol).saturating_sub(1);
                if ink != inked {
                    row.push_str(&format!("^[[0{ink}m"));
                    inked = ink;
                }
                row.push_str(symbol);
            }
            if !inked.is_empty() {
                row.push_str("^[[0m");
            }
            row
        });
        rows.collect::<Vec<_>>().join("\n")
    }
}

/// Compares the pictures `take` takes in each terminal, once for each of its sizes, with the files
/// of `name`, or writes them.
#[track_caller]
pub(in crate::views) fn hold(name: &str, take: impl Fn(&TuiTheme, (u16, u16)) -> Vec<Picture>) {
    compare(name, |terminal| terminal.sizes, take);
}

/// [`hold`] for what is as wide on every terminal, so one size of each says it all.
#[track_caller]
pub(in crate::views) fn hold_at_one_size(
    name: &str,
    take: impl Fn(&TuiTheme, (u16, u16)) -> Vec<Picture>,
) {
    compare(name, |terminal| &terminal.sizes[..1], take);
}

#[track_caller]
fn compare(
    name: &str,
    sizes: impl Fn(&Terminal) -> &'static [(u16, u16)],
    take: impl Fn(&TuiTheme, (u16, u16)) -> Vec<Picture>,
) {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/views/tests/pictures");
    let mut differ = Vec::new();
    for terminal in &TERMINALS {
        let theme = TuiTheme::new(Theme::dark(), terminal.depth, terminal.glyphs, true, false);
        let taken = sizes(terminal).iter().flat_map(|size| take(&theme, *size));
        let pictures = taken.map(|picture| {
            let rows = picture.rows(theme.canvas());
            format!("== {}\n{rows}\n", picture.title)
        });
        let painted = pictures.collect::<Vec<_>>().join("\n");
        if terminal.glyphs == GlyphSet::Ascii {
            assert!(painted.is_ascii(), "{name} in ASCII has\n{painted}");
        }
        let file = folder.join(format!("{name}.{}.txt", terminal.name));
        if std::env::var_os(RECORD).is_some() {
            std::fs::write(&file, painted).expect("the picture is written");
        } else if std::fs::read_to_string(&file).unwrap_or_default() != painted {
            differ.push(format!("{} differs. It has\n{painted}", file.display()));
        }
    }
    assert!(differ.is_empty(), "{}", differ.join("\n\n"));
}

/// The popup whose top row says `heading`, with its frame.
pub(in crate::views) fn popup(buffer: &Buffer, heading: &str, theme: &TuiTheme) -> Option<Rect> {
    let set = theme.border_set();
    let (x, y) = position(buffer, &format!("{} {heading} ", set.top_left))?;
    let symbol = |x: u16, y: u16| buffer.cell((x, y)).map_or("", Cell::symbol);
    let bottom = (y + 1..buffer.area.bottom()).find(|y| symbol(x, *y) == set.bottom_left)?;
    let right = (x + 1..buffer.area.right()).find(|x| symbol(*x, bottom) == set.bottom_right)?;
    Some(Rect::new(x, y, right - x + 1, bottom - y + 1))
}

/// The row of `field` and the ones under it that are of it, up to the right edge of the grid.
pub(in crate::views) fn field(buffer: &Buffer, name: &str, cells: u16) -> Option<Rect> {
    let (x, y) = position(buffer, name)?;
    let says = |from: u16, to: u16, y: u16| {
        let symbols = (from..to).filter_map(|x| buffer.cell((x, y)).map(Cell::symbol));
        symbols.collect::<String>().trim().to_string()
    };
    let right = buffer.area.right();
    let goes_on =
        |y: &u16| says(x, x + cells, *y).is_empty() && !says(x + cells, right, *y).is_empty();
    let more = (y + 1..buffer.area.bottom()).take_while(goes_on).count();
    let rows = u16::try_from(more).unwrap_or(u16::MAX).saturating_add(1);
    Some(Rect::new(x, y, right - x, rows))
}

/// Where the grid first says `words`, by rows.
pub(in crate::views) fn position(buffer: &Buffer, words: &str) -> Option<(u16, u16)> {
    let area = buffer.area;
    let letters: Vec<String> = words.chars().map(String::from).collect();
    let mut cells =
        (area.top()..area.bottom()).flat_map(|y| (area.left()..area.right()).map(move |x| (x, y)));
    cells.find(|(x, y)| {
        let cells = (*x..).map(|x| buffer.cell((x, *y)).map(Cell::symbol));
        letters
            .iter()
            .map(|letter| Some(letter.as_str()))
            .eq(cells.take(letters.len()))
    })
}

/// The escape of the ink of `cell`, less its reset. Empty for one in the ink of `canvas`.
fn ink(cell: &Cell, canvas: Style) -> String {
    let marks = [
        (Modifier::BOLD, "1"),
        (Modifier::DIM, "2"),
        (Modifier::ITALIC, "3"),
        (Modifier::UNDERLINED, "4"),
        (Modifier::REVERSED, "7"),
        (Modifier::CROSSED_OUT, "9"),
    ];
    let marks = marks
        .iter()
        .filter(|(mark, _)| cell.modifier.contains(*mark));
    let marks = marks.map(|(_, code)| (*code).to_string());
    // The first of the sixteen colors of a text and of what is behind it, and of the bright ones.
    let text = Some(cell.fg).filter(|it| canvas.fg != Some(*it));
    let behind = Some(cell.bg).filter(|it| canvas.bg != Some(*it));
    let text = text.and_then(|it| color(it, 30, 90));
    let behind = behind.and_then(|it| color(it, 40, 100));
    let codes = marks.chain(text).chain(behind);
    codes.map(|code| format!(";{code}")).collect()
}

fn color(color: Color, first: u8, first_bright: u8) -> Option<String> {
    let (first, at) = match color {
        Color::Reset => return None,
        Color::Rgb(red, green, blue) => {
            return Some(format!("{};2;{red};{green};{blue}", first + 8));
        }
        Color::Indexed(at) => return Some(format!("{};5;{at}", first + 8)),
        Color::Black => (first, 0),
        Color::Red => (first, 1),
        Color::Green => (first, 2),
        Color::Yellow => (first, 3),
        Color::Blue => (first, 4),
        Color::Magenta => (first, 5),
        Color::Cyan => (first, 6),
        Color::Gray => (first, 7),
        Color::DarkGray => (first_bright, 0),
        Color::LightRed => (first_bright, 1),
        Color::LightGreen => (first_bright, 2),
        Color::LightYellow => (first_bright, 3),
        Color::LightBlue => (first_bright, 4),
        Color::LightMagenta => (first_bright, 5),
        Color::LightCyan => (first_bright, 6),
        Color::White => (first_bright, 7),
    };
    Some((first + at).to_string())
}

#[test]
fn a_picture_keeps_the_ink_and_drops_what_trails() {
    let mut grid = Buffer::empty(Rect::new(0, 0, 8, 1));
    let canvas = Style::new().fg(Color::Gray).bg(Color::Black);
    let red = canvas.fg(Color::Red);
    grid.set_string(0, 0, "a", red.add_modifier(Modifier::BOLD));
    grid.set_string(1, 0, "b", canvas.bg(Color::Rgb(1, 2, 3)));
    grid.set_string(2, 0, " c     ", canvas);
    let painted = Picture::whole("letters", grid).rows(canvas);
    assert_eq!(painted, "^[[0;1;31ma^[[0;48;2;1;2;3mb^[[0m c");
}
