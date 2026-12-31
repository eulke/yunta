//! The words of a `/yunta` command, read the same by every bridge.
//!
//! They follow the quotes and backslashes of a shell. `#` does not start a comment as it does
//! there: it is how people name an item, and the rest of what they wrote would be lost in silence.
//!
//! A person writes the flags of a command anywhere among their own words, and here is where one is
//! told from the other, before any parser sees the line. A parser that decides by itself takes a
//! flag after the first word for a word. The command is still a good one then, so an approval goes
//! to a run or a decision the person did not mean, and work starts in a project they did not name.

use std::iter::Peekable;
use std::ops::Range;
use std::vec::IntoIter;

/// The flag that names the run a command goes to.
const RUN_FLAG: &str = "--run";

/// The one flag that takes no value.
const INTERRUPT_FLAG: &str = "--interrupt";

/// What a command takes beside the person's own words. In quotes, or after a `--`, everything is a
/// word.
struct Grammar {
    /// The flags that count wherever they stand.
    anywhere: &'static [&'static str],
    /// The flags that count only before the person's words. Inside them they are words, as in
    /// `run fix Add --prompt to the help`.
    leading: &'static [&'static str],
    /// How many words come before the person's own, such as the option of `decide`.
    fixed: usize,
}

impl Grammar {
    /// `None` for a command of one bridge alone, whose parser reads it as it is.
    fn of(verb: &str) -> Option<Self> {
        let (anywhere, leading, fixed): (&[_], &[_], _) = match verb {
            "run" => (&["--project", "--workspace"], &["--prompt", RUN_FLAG], 1),
            "say" => (&[RUN_FLAG, "--session"], &[INTERRUPT_FLAG], 0),
            "decide" => (&[RUN_FLAG, "--decision", "--model"], &[], 1),
            "note" => (&[RUN_FLAG, "--decision"], &[], 1),
            "resume" => (&[RUN_FLAG, "--agent-profile", "--model"], &[], 0),
            "grant" => (&[RUN_FLAG, "--cap", "--node"], &[], 1),
            "status" | "stop" | "close" => (&[RUN_FLAG], &[], 0),
            _ => return None,
        };
        Some(Self {
            anywhere,
            leading,
            fixed,
        })
    }
}

/// A word, where it stands in the line, and how much of its start was written plainly, with no quote
/// or backslash.
struct Word {
    text: String,
    place: Range<usize>,
    plain: usize,
}

impl Word {
    /// Whether this is the flag `name`, by itself or with `=` and its value. In quotes it is a word.
    fn is_flag(&self, name: &str) -> bool {
        self.plain >= name.len()
            && (self.text.strip_prefix(name))
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
    }

    /// Whether this looks like a flag of any name, so it cannot be the value of the one before it.
    fn looks_like_a_flag(&self) -> bool {
        self.plain >= 2 && self.text.starts_with("--")
    }
}

/// A flag with its value, `--name=value`, and where both stand in the line.
struct Flag {
    text: String,
    place: Range<usize>,
}

impl Flag {
    /// Makes a flag of `word` and of the value that follows it in `rest`. Without one it stays by
    /// itself for the parser to refuse it, except the one that names a run: naming none is answered
    /// with the runs there are, like a name that fits none.
    fn take(word: Word, rest: &mut Peekable<IntoIter<Word>>) -> Self {
        let Word { text, place, .. } = word;
        if text.contains('=') || text == INTERRUPT_FLAG {
            return Self { text, place };
        }
        match rest.next_if(|next| !next.looks_like_a_flag()) {
            Some(value) => Self {
                text: format!("{text}={}", value.text),
                place: place.start..value.place.end,
            },
            None if text == RUN_FLAG => Self {
                text: format!("{text}="),
                place,
            },
            None => Self { text, place },
        }
    }

    fn names_a_run(&self) -> bool {
        self.text.starts_with("--run=")
    }
}

/// A line with its flags told from its words.
struct Command {
    /// `None` for an empty line.
    verb: Option<String>,
    flags: Vec<Flag>,
    words: Vec<String>,
    /// Whether [`Grammar`] knows the command. The words of another one still hold its flags.
    is_known: bool,
}

/// What `line` says in the order a parser takes it: the flag that names a run, the command, its other
/// flags, and its words after a `--`. `None` when a quote is not closed.
///
/// `more_run_flags` are flags of `run` that only the bridge that calls takes.
#[must_use]
pub fn arguments(line: &str, more_run_flags: &[&str]) -> Option<Vec<String>> {
    let Command {
        verb,
        flags,
        words,
        is_known,
    } = sort(line, more_run_flags)?;
    let (run, flags): (Vec<_>, Vec<_>) = flags.into_iter().partition(Flag::names_a_run);
    let mut arguments: Vec<_> = run.into_iter().map(|flag| flag.text).collect();
    arguments.extend(verb);
    arguments.extend(flags.into_iter().map(|flag| flag.text));
    if is_known && !words.is_empty() {
        arguments.push("--".into());
    }
    arguments.extend(words);
    Some(arguments)
}

/// `word` as [`arguments`] reads it back whole, in quotes when it needs them.
#[must_use]
pub fn quoted(word: &str) -> String {
    let is_plain = |c: char| c.is_alphanumeric() || "-_./@:".contains(c);
    if !word.is_empty() && !word.starts_with("--") && word.chars().all(is_plain) {
        return word.to_owned();
    }
    format!("'{}'", word.replace('\'', r"'\''"))
}

/// `line` as it was written, without the flag that names a run.
#[must_use]
pub fn without_run(line: &str) -> String {
    let flags = sort(line, &[]).map(|command| command.flags);
    let mut rest = line.to_owned();
    for flag in flags.iter().flatten().rev() {
        if flag.names_a_run() {
            let after = rest.split_off(flag.place.end);
            rest.truncate(flag.place.start);
            rest.push_str(after.trim_start());
        }
    }
    rest.trim().to_owned()
}

fn sort(line: &str, more_run_flags: &[&str]) -> Option<Command> {
    let mut rest = read(line)?.into_iter().peekable();
    let mut flags = Vec::new();
    // Before the command itself only a run is named.
    while let Some(word) = rest.next_if(|word| word.is_flag(RUN_FLAG)) {
        flags.push(Flag::take(word, &mut rest));
    }
    let verb = rest.next().map(|word| word.text);
    let grammar = verb.as_deref().and_then(Grammar::of);
    let is_known = grammar.is_some();
    let more = (verb.as_deref() == Some("run")).then_some(more_run_flags);
    let mut words = Vec::new();
    if let Some(grammar) = grammar {
        while let Some(word) = rest.next() {
            let own_words_began = words.len() > grammar.fixed;
            if word.looks_like_a_flag() && word.text == "--" {
                // Before the person's words it only ends the flags. Among them it is also a dash.
                words.extend(own_words_began.then_some(word.text));
                break;
            }
            let mut of_the_command = (grammar.anywhere.iter())
                .chain(more.into_iter().flatten())
                .chain(grammar.leading.iter().filter(|_| !own_words_began));
            if of_the_command.any(|name| word.is_flag(name)) {
                flags.push(Flag::take(word, &mut rest));
            } else {
                words.push(word.text);
            }
        }
    }
    words.extend(rest.map(|word| word.text));
    Some(Command {
        verb,
        flags,
        words,
        is_known,
    })
}

fn read(line: &str) -> Option<Vec<Word>> {
    let mut words = Vec::new();
    let mut rest = line.char_indices().peekable();
    loop {
        while rest.next_if(|(_, c)| is_space(*c)).is_some() {}
        let Some((start, _)) = rest.peek().copied() else {
            return Some(words);
        };
        let mut text = String::new();
        let mut plain = None;
        while let Some((_, c)) = rest.next_if(|(_, c)| !is_space(*c)) {
            if matches!(c, '\'' | '"' | '\\') {
                plain.get_or_insert(text.len());
            }
            match c {
                '\'' => loop {
                    match rest.next()?.1 {
                        '\'' => break,
                        quoted => text.push(quoted),
                    }
                },
                '"' => loop {
                    match rest.next()?.1 {
                        '"' => break,
                        '\\' => match rest.next()?.1 {
                            '\n' => {}
                            escaped @ ('$' | '`' | '"' | '\\') => text.push(escaped),
                            other => text.extend(['\\', other]),
                        },
                        quoted => text.push(quoted),
                    }
                },
                '\\' => match rest.next() {
                    Some((_, '\n')) => {}
                    escaped => text.push(escaped.map_or('\\', |(_, c)| c)),
                },
                other => text.push(other),
            }
        }
        let end = rest.peek().map_or(line.len(), |(end, _)| *end);
        words.push(Word {
            plain: plain.unwrap_or(text.len()),
            text,
            place: start..end,
        });
    }
}

const fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n')
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn words_follow_the_quotes_and_backslashes_of_a_shell() {
        for (line, words) in [
            ("  \t ", &[][..]),
            ("a  b\tc\nd", &["a", "b", "c", "d"]),
            ("#42 a#b '#43'", &["#42", "a#b", "#43"]),
            (
                "'two words' it\\'s \"it's\"",
                &["two words", "it's", "it's"],
            ),
            ("'' \"\"", &["", ""]),
            ("a'b'\"c\"d", &["abcd"]),
            (
                r#""\$HOME \`ls\` \"hi\" \\ \n""#,
                &[r#"$HOME `ls` "hi" \ \n"#],
            ),
            (r"'\n' \n C:\", &[r"\n", "n", r"C:\"]),
            ("a\\\nb \"c\\\nd\"", &["ab", "cd"]),
            ("é ñ\u{a0}o", &["é", "ñ\u{a0}o"]),
        ] {
            let read = read(line).unwrap();
            let read: Vec<_> = read.iter().map(|word| word.text.as_str()).collect();
            assert_eq!(read, words, "{line}");
        }
        for line in ["it's", "say \"no", "a 'b", "\"\\"] {
            assert!(read(line).is_none(), "{line}");
        }
    }

    #[test]
    fn a_quoted_word_reads_back_whole() {
        assert_eq!(quoted("yunta/fix"), "yunta/fix");
        for word in ["", "My site", "it's", "--project", "#42", r"C:\", "a\"b"] {
            let line = format!("run {}", quoted(word));
            assert_eq!(
                arguments(&line, &[]).unwrap(),
                ["run", "--", word],
                "{line}"
            );
        }
    }
}
