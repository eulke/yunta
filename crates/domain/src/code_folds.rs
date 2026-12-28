//! What rests folded of the code a person reads, and what each line of a plan's code is.
//!
//! A proof shows its tests first, so its other functions rest folded. A change shows what moved,
//! so the long stretches it left alone do. Everything here is data over the lines of the code,
//! which a screen paints: a fold is folded until the person opens it, and none hides a line that
//! has a note or that somebody was taken to.
//!
//! The functions of a proof are found line by line, with the strings and the comments of its
//! language taken out, and not with a parser: this is compiled for the browser as well, where a
//! parser of each language weighs more than all the rest. The price is that a file whose strings
//! it misreads shows a function whole, or folds one line more than it should.

use std::ops::RangeInclusive;

use serde::{Deserialize, Serialize};

use crate::breakdown::counted;
use crate::document::split_lines;

/// A function of fewer lines than this takes the room its fold would.
const WORTH_FOLDING_A_FUNCTION: usize = 4;

/// Fewer unchanged lines than this take the room their fold would.
const WORTH_FOLDING_A_STRETCH: usize = 6;

/// The unchanged lines that stay in sight on each side of a change: what a patch gives.
const AROUND_A_CHANGE: usize = 3;

/// A stretch that rests folded. Its lines are counted from 1, as a note counts them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fold {
    pub first: usize,
    pub last: usize,
    /// What stands in their place: `fn world() -> World · 12 lines`, `9 unchanged lines`.
    pub says: String,
}

impl Fold {
    #[must_use]
    pub const fn lines(&self) -> RangeInclusive<usize> {
        self.first..=self.last
    }
}

/// What a change did to a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineKind {
    Context,
    Added,
    Removed,
    /// It names a place of a patch and is no code: `@@ -1,4 +1,6 @@`, `+++ b/src/retry.rs`.
    Hunk,
}

/// One line of the code a plan proposes, without the sign a patch puts before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PlannedLine<'a> {
    pub kind: LineKind,
    pub text: &'a str,
}

/// The lines of the code a plan proposes, read as a patch only when it is one: a line of Markdown
/// or of a list starts with a sign too.
#[must_use]
pub fn planned_lines(code: &str) -> Vec<PlannedLine<'_>> {
    let lines = split_lines(code);
    let has = |head: &str| lines.iter().any(|line| line.starts_with(head));
    let is_patch = lines.iter().any(|line| is_hunk(line)) || (has("--- ") && has("+++ "));
    let read = |line: &&'_ str| -> (LineKind, usize) {
        let names_a_file = line.starts_with("--- ") || line.starts_with("+++ ");
        match line.as_bytes().first() {
            _ if !is_patch => (LineKind::Context, 0),
            _ if names_a_file || is_hunk(line) => (LineKind::Hunk, 0),
            Some(b'+') => (LineKind::Added, 1),
            Some(b'-') => (LineKind::Removed, 1),
            Some(b' ') => (LineKind::Context, 1),
            _ => (LineKind::Context, 0),
        }
    };
    let lines = lines.iter().map(|line| {
        let (kind, sign) = read(line);
        let text = line.get(sign..).unwrap_or(line);
        PlannedLine { kind, text }
    });
    lines.collect()
}

/// `@@ -1,4 +1,6 @@`, with or without the count of each side.
fn is_hunk(line: &str) -> bool {
    let side = |text: &str| {
        text.split(',')
            .all(|count| !count.is_empty() && count.bytes().all(|digit| digit.is_ascii_digit()))
            && text.split(',').count() <= 2
    };
    let place = line
        .strip_prefix("@@ -")
        .and_then(|rest| rest.split_once(" @@"));
    let sides = place.and_then(|(place, _)| place.split_once(" +"));
    sides.is_some_and(|(before, after)| side(before) && side(after))
}

/// The long stretches a change left as they were. Code that changes nothing stays whole: there,
/// what is unchanged is all there is to read.
#[must_use]
pub fn of_change(lines: &[LineKind], in_sight: &[usize]) -> Vec<Fold> {
    let changed: Vec<usize> = (lines.iter().enumerate())
        .filter(|(_, kind)| **kind != LineKind::Context)
        .map(|(at, _)| at + 1)
        .collect();
    let before = std::iter::once(None).chain(changed.iter().map(Some));
    let after = changed
        .iter()
        .map(Some)
        .chain((!changed.is_empty()).then_some(None));
    let folds = before.zip(after).filter_map(|(before, after)| {
        let first = before.map_or(1, |at| at + 1 + AROUND_A_CHANGE);
        let last = after.map_or(lines.len(), |at| at.saturating_sub(1 + AROUND_A_CHANGE));
        let hidden = (last + 1).saturating_sub(first);
        let folds = hidden >= WORTH_FOLDING_A_STRETCH && hides_none(first..=last, in_sight);
        folds.then(|| Fold {
            first,
            last,
            says: counted(hidden, "unchanged line", "unchanged lines"),
        })
    });
    folds.collect()
}

/// The functions of a proof that are no test, so that what a person signs comes first. A file in
/// a language this does not read stays whole.
#[must_use]
pub fn of_proof(path: &str, source: &str, in_sight: &[usize]) -> Vec<Fold> {
    let Some(language) = Language::of(path) else {
        return Vec::new();
    };
    let lines = split_lines(source);
    let code = bare(&lines, language);
    let mut folds = Vec::new();
    let mut at = 0;
    while let Some(line) = lines.get(at) {
        let starts = code.get(at).is_some_and(|bare| !bare.starts_inside)
            && language.starts_a_function(line.trim_start());
        let end = starts
            .then(|| language.end_of_function(&lines, &code, at))
            .flatten();
        let Some(end) = end else {
            at += 1;
            continue;
        };
        if language.is_a_test(&lines, at) {
            // Everything in it is what the person reads.
            at = end + 1;
            continue;
        }
        let count = end + 1 - at;
        if count >= WORTH_FOLDING_A_FUNCTION && hides_none(at + 1..=end + 1, in_sight) {
            folds.push(Fold {
                first: at + 1,
                last: end + 1,
                says: format!(
                    "{} · {}",
                    language.signature(line),
                    counted(count, "line", "lines")
                ),
            });
            at = end + 1;
        } else {
            at += 1;
        }
    }
    folds
}

fn hides_none(lines: RangeInclusive<usize>, in_sight: &[usize]) -> bool {
    !in_sight.iter().any(|line| lines.contains(line))
}

/// A language whose functions this finds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Language {
    Rust,
    Go,
    Python,
    /// JavaScript and TypeScript.
    Script,
}

impl Language {
    fn of(path: &str) -> Option<Self> {
        let extension = path.rsplit('.').next()?.to_ascii_lowercase();
        match extension.as_str() {
            "rs" => Some(Self::Rust),
            "go" => Some(Self::Go),
            "py" => Some(Self::Python),
            "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => Some(Self::Script),
            _ => None,
        }
    }

    fn starts_a_function(self, line: &str) -> bool {
        match self {
            Self::Rust => {
                let mut rest = line;
                while let Some(after) = after_a_qualifier(rest) {
                    rest = after;
                }
                rest.starts_with("fn ")
            }
            Self::Go => line.starts_with("func "),
            Self::Python => after(line, &["async "]).starts_with("def "),
            Self::Script => {
                let line = after(line, &["export ", "default ", "async "]);
                line.starts_with("function ") || line.starts_with("function* ")
            }
        }
    }

    /// Whether the function that starts at `at` is a test, by its name or by what marks it. A
    /// test of JavaScript is a call and starts no function.
    fn is_a_test(self, lines: &[&str], at: usize) -> bool {
        let line = lines.get(at).copied().unwrap_or_default().trim_start();
        match self {
            Self::Rust => {
                let above = lines.get(..at).unwrap_or_default().iter().rev();
                above
                    .map(|line| line.trim_start())
                    .take_while(|line| line.starts_with("#[") || line.starts_with("//"))
                    .any(marks_a_test)
            }
            Self::Go => ["func Test", "func Benchmark", "func Fuzz"]
                .iter()
                .any(|start| line.starts_with(start)),
            Self::Python => after(line, &["async "]).starts_with("def test"),
            Self::Script => false,
        }
    }

    /// The line where the function that starts at `at` ends. `None` for one with no body.
    fn end_of_function(self, lines: &[&str], code: &[Bare], at: usize) -> Option<usize> {
        match self {
            Self::Python => end_of_an_indented_block(lines, code, at),
            Self::Rust | Self::Go | Self::Script => end_of_braces(code, at),
        }
    }

    /// Its first line, without what opens its body: `fn world() -> World`.
    fn signature(self, line: &str) -> &str {
        let opens = if self == Self::Python { ':' } else { '{' };
        let line = line.trim();
        line.strip_suffix(opens).unwrap_or(line).trim_end()
    }
}

/// `line` after each of `words` it starts with, in that order.
fn after<'a>(line: &'a str, words: &[&str]) -> &'a str {
    words
        .iter()
        .fold(line, |line, word| line.strip_prefix(word).unwrap_or(line))
}

/// What comes after a word that can stand before `fn`.
fn after_a_qualifier(line: &str) -> Option<&str> {
    let words = ["pub ", "const ", "async ", "unsafe ", "extern \"C\" "];
    let word = words.iter().find_map(|word| line.strip_prefix(word));
    // `pub(crate) fn`
    word.or_else(|| Some(line.strip_prefix("pub(")?.split_once(") ")?.1))
}

/// `#[test]`, `#[tokio::test(flavor = "multi_thread")]`, `#[rstest]`, `#[test_case(1)]`.
fn marks_a_test(line: &str) -> bool {
    let Some(mark) = line.strip_prefix("#[") else {
        return false;
    };
    let path = mark
        .split(|letter: char| !(letter.is_alphanumeric() || letter == '_' || letter == ':'))
        .next()
        .unwrap_or_default();
    let name = path.rsplit("::").next().unwrap_or(path);
    ["test", "rstest", "bench"].contains(&name)
        || name.starts_with("test_")
        || name.ends_with("_test")
}

/// The line where the braces of the body that opens after `from` close.
fn end_of_braces(code: &[Bare], from: usize) -> Option<usize> {
    let (mut depth, mut parens) = (0_usize, 0_usize);
    for (at, line) in code.iter().enumerate().skip(from) {
        for (letter, mark) in line.code.char_indices() {
            let opened = depth > 0;
            match mark {
                // The braces of an argument that is taken apart open no body.
                '(' if !opened => parens += 1,
                ')' if !opened => parens = parens.saturating_sub(1),
                ';' if !opened && parens == 0 => return None,
                '{' if opened || parens == 0 => depth += 1,
                '}' if opened => {
                    depth -= 1;
                    // `func any() interface{} {` closes the braces of a type before its body.
                    let opens_again =
                        (line.code.get(letter..)).is_some_and(|rest| rest.contains('{'));
                    if depth == 0 && !(at == from && opens_again) {
                        return Some(at);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

/// The last line of a body of Python, which ends where a line is indented as its `def` or less.
fn end_of_an_indented_block(lines: &[&str], code: &[Bare], from: usize) -> Option<usize> {
    let mut open = 0_usize;
    let mut header = None;
    for (at, line) in code.iter().enumerate().skip(from) {
        open = still_open(open, &line.code);
        if open == 0 {
            // One that says its body after the colon is a line long.
            header = line.code.trim_end().ends_with(':').then_some(at);
            break;
        }
    }
    let header = header?;
    let indent = |line: &str| line.len() - line.trim_start().len();
    let of_the_def = lines.get(from).map_or(0, |line| indent(line));
    let mut end = header;
    for (at, line) in code.iter().enumerate().skip(header + 1) {
        let goes_on = line.starts_inside || open > 0;
        open = still_open(open, &line.code);
        if goes_on {
            end = at;
            continue;
        }
        if line.code.trim().is_empty() {
            continue;
        }
        if lines.get(at).is_some_and(|line| indent(line) <= of_the_def) {
            break;
        }
        end = at;
    }
    Some(end)
}

/// How many brackets are open after `code`, with `open` of them before it.
fn still_open(open: usize, code: &str) -> usize {
    code.chars().fold(open, |open, mark| match mark {
        '(' | '[' | '{' => open + 1,
        ')' | ']' | '}' => open.saturating_sub(1),
        _ => open,
    })
}

/// A line without what its strings and its comments say, so that a mark in it is one of the code.
struct Bare {
    code: String,
    /// It starts inside a string or a comment of an earlier line.
    starts_inside: bool,
}

/// What a line can be in the middle of besides code.
#[derive(Clone, Copy)]
enum Inside {
    Text {
        quote: u8,
        /// How many of `quote` close it: three, for a text of several lines of Python.
        quotes: usize,
        /// The `#` after the quote that closes a raw string of Rust.
        hashes: usize,
        /// A `\` keeps what follows it from closing the text.
        escapes: bool,
        /// It can go on in the next line.
        spans_lines: bool,
    },
    Comment {
        /// The comments open one inside another, which Rust alone allows.
        depth: usize,
    },
}

fn bare(lines: &[&str], language: Language) -> Vec<Bare> {
    let mut reader = Reader {
        language,
        inside: None,
        templates: Vec::new(),
    };
    lines.iter().map(|line| reader.read(line)).collect()
}

/// Reads the lines of a file in order, with what each one leaves open.
struct Reader {
    language: Language,
    inside: Option<Inside>,
    /// The code inside a template of JavaScript, `${…}`, by how many braces are open in it.
    templates: Vec<usize>,
}

/// The text a template of JavaScript is.
const TEMPLATE: Inside = Inside::Text {
    quote: b'`',
    quotes: 1,
    hashes: 0,
    escapes: true,
    spans_lines: true,
};

impl Reader {
    fn read(&mut self, line: &str) -> Bare {
        let starts_inside = self.inside.is_some();
        let mut code = String::with_capacity(line.len());
        let mut rest = line.as_bytes();
        while let Some(letter) = rest.first() {
            let read = match self.inside {
                Some(inside) => self.read_inside(inside, rest),
                None => {
                    if self.starts_a_line_comment(rest) {
                        break;
                    }
                    self.read_opening(line, rest).unwrap_or_else(|| {
                        self.read_code(*letter, &mut code);
                        1
                    })
                }
            };
            rest = rest.get(read..).unwrap_or_default();
        }
        // Outside of what spans lines, the end of one closes a text nobody closed: an apostrophe
        // in a pattern, say.
        if let Some(Inside::Text {
            spans_lines: false, ..
        }) = self.inside
        {
            self.inside = None;
        }
        Bare {
            code,
            starts_inside,
        }
    }

    /// How many letters of `rest` go by inside a text or a comment.
    fn read_inside(&mut self, inside: Inside, rest: &[u8]) -> usize {
        match inside {
            Inside::Text {
                quote,
                quotes,
                hashes,
                escapes,
                ..
            } => {
                if escapes && rest.first() == Some(&b'\\') {
                    return 2;
                }
                if quote == b'`' && self.language == Language::Script && rest.starts_with(b"${") {
                    self.templates.push(0);
                    self.inside = None;
                    return 2;
                }
                let closes = quotes + hashes;
                let is_closed = rest.len() >= closes
                    && rest.iter().take(quotes).all(|letter| *letter == quote)
                    && (rest.iter().skip(quotes).take(hashes)).all(|letter| *letter == b'#');
                if !is_closed {
                    return 1;
                }
                self.inside = None;
                closes
            }
            Inside::Comment { depth } => {
                if self.language == Language::Rust && rest.starts_with(b"/*") {
                    self.inside = Some(Inside::Comment { depth: depth + 1 });
                    return 2;
                }
                if rest.starts_with(b"*/") {
                    self.inside = (depth > 1).then(|| Inside::Comment { depth: depth - 1 });
                    return 2;
                }
                1
            }
        }
    }

    fn starts_a_line_comment(&self, rest: &[u8]) -> bool {
        let mark: &[u8] = if self.language == Language::Python {
            b"#"
        } else {
            b"//"
        };
        rest.starts_with(mark)
    }

    /// Goes into the text or the comment that opens at the start of `rest`, a tail of `line`, and
    /// says how many letters open it.
    fn read_opening(&mut self, line: &str, rest: &[u8]) -> Option<usize> {
        let first = *rest.first()?;
        let text = |quotes: usize, spans_lines: bool| Inside::Text {
            quote: first,
            quotes,
            hashes: 0,
            escapes: true,
            spans_lines,
        };
        let (inside, letters) = match (self.language, first) {
            (Language::Python, b'"' | b'\'') => {
                let opens_a_long_one =
                    rest.len() > 2 && rest.iter().take(3).all(|letter| *letter == first);
                if opens_a_long_one {
                    (text(3, true), 3)
                } else {
                    (text(1, false), 1)
                }
            }
            (Language::Python, _) => return None,
            (_, b'/') if rest.starts_with(b"/*") => (Inside::Comment { depth: 1 }, 2),
            (Language::Rust, b'"') => (text(1, true), 1),
            (Language::Rust, b'r') => {
                let before = line.len().checked_sub(rest.len() + 1);
                let before = before.and_then(|at| line.as_bytes().get(at));
                let is_a_name = |letter: &u8| {
                    letter.is_ascii_alphanumeric() && *letter != b'b' || *letter == b'_'
                };
                if before.is_some_and(is_a_name) {
                    return None;
                }
                let hashes = rest.iter().skip(1).take_while(|letter| **letter == b'#');
                let hashes = hashes.count();
                if rest.get(1 + hashes) != Some(&b'"') {
                    return None;
                }
                let raw = Inside::Text {
                    quote: b'"',
                    quotes: 1,
                    hashes,
                    escapes: false,
                    spans_lines: true,
                };
                (raw, 2 + hashes)
            }
            // A character, and not the name of a lifetime.
            (Language::Rust, b'\'') => return letters_of_a_character(rest),
            (Language::Go | Language::Script, b'"' | b'\'') => (text(1, false), 1),
            (Language::Go, b'`') => {
                let raw = Inside::Text {
                    quote: b'`',
                    quotes: 1,
                    hashes: 0,
                    escapes: false,
                    spans_lines: true,
                };
                (raw, 1)
            }
            (Language::Script, b'`') => (TEMPLATE, 1),
            _ => return None,
        };
        self.inside = Some(inside);
        Some(letters)
    }

    /// One letter of code. The brace that closes the code inside a template goes back to its text.
    fn read_code(&mut self, letter: u8, code: &mut String) {
        if let Some(open) = self.templates.last_mut() {
            match letter {
                b'{' => *open += 1,
                b'}' if *open == 0 => {
                    self.templates.pop();
                    self.inside = Some(TEMPLATE);
                }
                b'}' => *open -= 1,
                _ => {}
            }
            return;
        }
        // Only its marks are read, and every one of them is a letter of ASCII.
        code.push(if letter.is_ascii() {
            char::from(letter)
        } else {
            '_'
        });
    }
}

/// How many letters `'{'` or `'\''` takes. `None` for the name of a lifetime.
fn letters_of_a_character(rest: &[u8]) -> Option<usize> {
    if rest.get(1) != Some(&b'\\') {
        return (rest.get(2) == Some(&b'\'')).then_some(3);
    }
    let closes = rest.iter().skip(3).position(|letter| *letter == b'\'');
    Some(3 + closes? + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn told(path: &str, source: &str, in_sight: &[usize]) -> Vec<(usize, usize, String)> {
        let folds = of_proof(path, source, in_sight).into_iter();
        folds
            .map(|fold| (fold.first, fold.last, fold.says))
            .collect()
    }

    fn fold(first: usize, last: usize, says: &str) -> (usize, usize, String) {
        (first, last, says.to_string())
    }

    #[test]
    fn a_helper_of_rust_folds_past_the_braces_of_its_strings_and_comments() {
        let source = "\
pub(crate) fn world(
    input: &'static str,
) -> String {
    let a = \"}\";
    let b = r#\"} \" not the end\"#;
    let c = ['}', '\\'', '\\u{7d}'];
    // } a line
    /* } nested /* { */ */
    format!(\"{input}{a}{b}{c:?}\")
}

#[tokio::test(flavor = \"multi_thread\")]
async fn it_holds() {
    fn inside() {
        let one = 1;
        let two = 2;
    }
    assert!(!world(\"ok\").is_empty());
}
";
        let whole = [fold(1, 10, "pub(crate) fn world( · 10 lines")];
        assert_eq!(told("tests/proof.rs", source, &[]), whole);
        assert_eq!(told("tests/proof.rs", source, &[4]), []);
        assert_eq!(told("tests/proof.rs", source, &[14]), whole);
        assert_eq!(told("tests/proof.txt", source, &[]), []);
    }

    #[test]
    fn a_function_after_a_short_test_is_no_test() {
        let source = "\
#[test]
fn holds() {}
fn world() -> World {
    let one = 1;
    World { one }
}
";
        assert_eq!(
            told("a.rs", source, &[]),
            [fold(3, 6, "fn world() -> World · 4 lines")]
        );
    }

    #[test]
    fn a_short_helper_and_one_with_no_body_stay_whole() {
        let source = "\
trait Asks {
    fn asks(&self) -> bool;
    fn says(&self) -> u8 {
        1
    }
}
";
        assert_eq!(told("a.rs", source, &[]), []);
    }

    #[test]
    fn go_and_scripts_fold_past_their_own_strings() {
        let go = "\
func fixture(name string) interface{} {
    raw := `}
}`
    quoted := '}'
    return raw + string(quoted) + name // }
}

func TestFixture(t *testing.T) {
    one := 1
    two := 2
    _ = fixture(one + two)
}
";
        let says = "func fixture(name string) interface{} · 6 lines";
        assert_eq!(told("proof_test.go", go, &[]), [fold(1, 6, says)]);

        let script = "\
export async function submit({ label }: Props): Promise<string> {
    const words = `} ${[label].map((one) => { return `{${one}`; })} {`;
    const quote = /[\"{]/;
    /* } */
    return words;
}

test('works', async () => {
    const one = 1;
    await submit({ label: 'ok' });
});
";
        // The quote of the pattern hides the brace after it, and the line ends both.
        let says = "export async function submit({ label }: Props): Promise<string> · 6 lines";
        assert_eq!(told("proof.test.ts", script, &[]), [fold(1, 6, says)]);
    }

    #[test]
    fn a_body_of_python_ends_where_its_indentation_does() {
        let source = "\
def payload(
    name: str = \"a:\",
) -> dict[str, str]:
    doc = \"\"\"line one
column zero inside a text
\"\"\"
    return dict(
doc=doc,
    )

# A line about what comes next.
def short(): return 1

async def test_payload():
    one = 1
    two = 2
    assert payload(\"x\")

class Case:
    def world(self) -> str:
        first = 1

        # One comment.
        return str(first)

    def test_world(self):
        one = 1
        two = 2
        assert self.world()
";
        assert_eq!(
            told("tests/test_proof.py", source, &[]),
            [
                fold(1, 9, "def payload( · 9 lines"),
                fold(20, 24, "def world(self) -> str · 5 lines"),
            ]
        );
    }

    #[test]
    fn a_change_folds_what_it_left_alone_and_keeps_three_lines_around_it() {
        let lines = |text: &str| -> Vec<LineKind> {
            let kinds = text.chars().map(|sign| match sign {
                '+' => LineKind::Added,
                '-' => LineKind::Removed,
                '@' => LineKind::Hunk,
                _ => LineKind::Context,
            });
            kinds.collect()
        };
        let folds = |text: &str, in_sight: &[usize]| -> Vec<(usize, usize, String)> {
            let folds = of_change(&lines(text), in_sight).into_iter();
            folds
                .map(|fold| (fold.first, fold.last, fold.says))
                .collect()
        };
        // Nine before, eleven between, eight after.
        let change = ".........-+...........+........";
        assert_eq!(folds(change, &[]), [fold(1, 6, "6 unchanged lines")]);
        let long = "..........-+............+.........";
        assert_eq!(
            folds(long, &[]),
            [
                fold(1, 7, "7 unchanged lines"),
                fold(16, 21, "6 unchanged lines"),
                fold(29, 34, "6 unchanged lines"),
            ]
        );
        assert_eq!(folds(long, &[2, 34]), [fold(16, 21, "6 unchanged lines")]);
        assert_eq!(folds("....................", &[]), []);
        assert_eq!(folds("", &[]), []);
    }

    #[test]
    fn a_plan_is_read_as_a_patch_only_when_it_is_one() {
        let read = |code: &'static str| -> Vec<(LineKind, &'static str)> {
            let lines = planned_lines(code).into_iter();
            lines.map(|line| (line.kind, line.text)).collect()
        };
        assert_eq!(
            read("@@ -1,2 +1,2 @@ fn a()\n same\n-old\n+new\nbare\n"),
            [
                (LineKind::Hunk, "@@ -1,2 +1,2 @@ fn a()"),
                (LineKind::Context, "same"),
                (LineKind::Removed, "old"),
                (LineKind::Added, "new"),
                (LineKind::Context, "bare"),
            ]
        );
        assert_eq!(
            read("--- a/x\n+++ b/x\n+new"),
            [
                (LineKind::Hunk, "--- a/x"),
                (LineKind::Hunk, "+++ b/x"),
                (LineKind::Added, "new"),
            ]
        );
        let list = "- one\n+ two\n@@ -a +b @@";
        assert_eq!(
            read(list),
            [
                (LineKind::Context, "- one"),
                (LineKind::Context, "+ two"),
                (LineKind::Context, "@@ -a +b @@"),
            ]
        );
    }
}
