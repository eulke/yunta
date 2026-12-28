//! The words of a plan as text that reads as it was written, wherever it is printed.
//!
//! A plan holds code between backticks and nothing else of Markdown. It can quote anything, and a
//! page of it goes to a forge or a chat as Markdown that nobody escapes. So a word one of them
//! would take for a heading, a link, a tag or somebody's name goes in code, which reads as it is
//! everywhere and prints plain in a terminal.

use surco_core::{RichText, TextRun};

use crate::columns::Styled;

/// `text` in the style of `like`, on one line, with what it has between backticks in code.
/// `opens` when nothing goes before it on its line.
pub(super) fn said_like(like: &TextRun, text: &str, opens: bool) -> Vec<TextRun> {
    let mut runs = Vec::new();
    let mut rest = text;
    let mut opens = opens;
    while let Some((before, after)) = rest.split_once('`') {
        let Some((code, later)) = after.split_once('`').filter(|(code, _)| !code.is_empty()) else {
            break;
        };
        plainly(like, before, opens, &mut runs);
        runs.push(like.saying(code.to_owned()).code());
        opens = false;
        rest = later;
    }
    plainly(like, rest, opens, &mut runs);
    runs
}

pub(super) fn said(text: &str) -> RichText {
    RichText {
        runs: said_like(&TextRun::plain(""), text, true),
    }
}

/// `text` word for word: a backtick in it is a backtick.
pub(super) fn quoted(text: &str) -> RichText {
    let mut runs = Vec::new();
    plainly(&TextRun::plain(""), text, true, &mut runs);
    RichText { runs }
}

/// `text` for what takes no styles, with code between backticks.
pub(super) fn said_flat(text: &str) -> String {
    let runs = said_like(&TextRun::plain(""), text, true).into_iter();
    let flat = runs.map(|run| match run.code {
        true => format!("`{}`", run.text),
        false => run.text,
    });
    flat.collect()
}

/// Adds the words of `text`, each one that something could read as more than a word in code.
/// `opens` when nothing goes before it.
fn plainly(like: &TextRun, text: &str, opens: bool, runs: &mut Vec<TextRun>) {
    let mut plain = String::new();
    let mut opens = opens;
    let flush = |plain: &mut String, runs: &mut Vec<TextRun>| {
        spaced(like, std::mem::take(plain), runs);
    };
    for piece in text.split_inclusive(char::is_whitespace) {
        let word = piece.trim_end();
        if word.is_empty() {
            // The spaces of a text that opens a line would indent it.
            if !opens && !plain.ends_with(' ') {
                plain.push(' ');
            }
            continue;
        }
        if reads_as_more(word) || (opens && opens_a_block(word)) {
            flush(&mut plain, runs);
            runs.push(like.saying(word.to_owned()).code());
        } else {
            plain.push_str(word);
        }
        if word.len() < piece.len() {
            plain.push(' ');
        }
        opens = false;
    }
    flush(&mut plain, runs);
}

/// Adds `text` with the spaces around it outside of its style: `** word**` is not strong in
/// Markdown.
fn spaced(like: &TextRun, text: String, runs: &mut Vec<TextRun>) {
    let inner = text.trim();
    let styled = like.strong || like.emphasis || like.strikethrough;
    if !styled || inner.len() == text.len() {
        if !text.is_empty() {
            runs.push(like.saying(text));
        }
        return;
    }
    let space = |has: bool| has.then(|| TextRun::plain(" "));
    let word = (!inner.is_empty()).then(|| like.saying(inner.to_owned()));
    runs.extend(space(text.starts_with(' ')));
    let after = word.is_some() && text.ends_with(' ');
    runs.extend(word);
    runs.extend(space(after));
}

/// Whether `word` alone, at the start of a line, begins something that is not a paragraph.
fn opens_a_block(word: &str) -> bool {
    let number = word.trim_end_matches(['.', ')']);
    let ordered = number.len() < word.len() && number.bytes().all(|b| b.is_ascii_digit());
    let ruled = |sign: char| word.chars().all(|c| c == sign);
    ordered
        || word.starts_with('>')
        || word.starts_with('|')
        || ['#', '-', '+', '*', '='].into_iter().any(ruled)
        || matches!(word, "[" | "[]" | "[x]" | "[X]")
}

/// Whether Markdown, a forge or a chat makes something else of `word` anywhere in a text.
fn reads_as_more(word: &str) -> bool {
    let followed = |sign: char, by: fn(char) -> bool| {
        let after = word.match_indices(sign).filter_map(|(at, _)| {
            let after = word.get(at + sign.len_utf8()..)?;
            after.chars().next()
        });
        after.into_iter().any(by)
    };
    let holds = |some: &[&str]| some.iter().any(|it| word.contains(it));
    let bare = word.trim_matches(|c: char| c.is_ascii_punctuation() && c != '_');
    let closes = |sign: char| {
        let at = word.rfind(sign);
        at.is_some_and(|at| {
            let after = word.get(at + sign.len_utf8()..).unwrap_or_default();
            at > 0 && !after.starts_with(|c: char| c.is_ascii_digit())
        })
    };
    holds(&["`", "\\", "://", "www.", "](", "][", "]:", "[^", "~~"])
        || (word.contains('*') && word != "*")
        || (bare.starts_with('_') || bare.ends_with('_'))
        || followed('@', char::is_alphanumeric)
        || followed('#', |c| c.is_ascii_digit())
        || followed('<', |c| {
            c.is_ascii_alphabetic() || matches!(c, '/' | '!' | '?' | '#' | '@')
        })
        || (word.contains(';') && followed('&', |c| c.is_ascii_alphanumeric() || c == '#'))
        || closes('~')
        || closes('$')
        || is_emoji(word)
        || is_commit(bare)
}

/// `:tada:`, which a forge and a chat draw.
fn is_emoji(word: &str) -> bool {
    let Some((_, names)) = word.split_once(':') else {
        return false;
    };
    let Some((names, _)) = names.rsplit_once(':') else {
        return false;
    };
    names.split(':').any(|name| {
        let named = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-');
        !name.is_empty() && name.chars().all(named) && !name.bytes().all(|b| b.is_ascii_digit())
    })
}

/// The id of a commit, which a forge links by itself.
fn is_commit(word: &str) -> bool {
    /// The fewest and the most digits of a commit a forge links.
    const DIGITS: std::ops::RangeInclusive<usize> = 7..=40;
    DIGITS.contains(&word.len())
        && word.bytes().all(|b| b.is_ascii_hexdigit())
        && word.bytes().any(|b| b.is_ascii_digit())
        && word.bytes().any(|b| b.is_ascii_alphabetic())
}
