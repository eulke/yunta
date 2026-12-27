//! The words of a `/yunta` command, read the same by every connector.
//!
//! They follow the quotes and backslashes of a shell. `#` does not start a comment as it does
//! there: it is how people name a ticket, and the rest of what they wrote would be lost in silence.
//! That is why `shlex` does not read them. It still writes them, because it quotes a `#` and what it
//! writes reads back here as the same words.
//!
//! `/yunta run` takes a request in a person's own words, and its flags stand anywhere among them.
//! [`arguments`] says which is which before any parser sees the line, so a request means the same
//! on every connector. A parser that decides by itself takes a flag after the first word for a word,
//! or refuses a request that names some other flag.

/// The flags `/yunta run` takes wherever they stand.
const RUN_FLAGS: [&str; 2] = ["--project", "--workspace"];

/// The flags `/yunta run` takes only before the request begins. Inside one they are words, as in
/// `add --prompt to the help`.
const LEADING_RUN_FLAGS: [&str; 2] = ["--prompt", "--run"];

/// A word and how much of its start was written plainly, with no quote or backslash.
struct Word {
    text: String,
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

/// The words of `line`, or `None` when a quote is not closed.
#[must_use]
pub fn split(line: &str) -> Option<Vec<String>> {
    Some(texts(read(line)?))
}

/// The words of `line` in the order a parser takes them, or `None` when a quote is not closed.
///
/// Those of `/yunta run` come as its flags, each with its value, then `--`, the workflow and the
/// request. `more_run_flags` are the ones that only the connector that calls takes, wherever they
/// stand. A flag without its value is left without one, for the parser to refuse it.
#[must_use]
pub fn arguments(line: &str, more_run_flags: &[&str]) -> Option<Vec<String>> {
    let mut words = read(line)?;
    let mut verb = 0;
    while let Some(flag) = words.get(verb).filter(|word| word.is_flag("--run")) {
        verb += if flag.text.contains('=') { 1 } else { 2 };
    }
    if words.get(verb).is_none_or(|word| word.text != "run") {
        return Some(texts(words));
    }
    let mut rest = words.split_off(verb + 1).into_iter();
    let mut arguments = texts(words);
    let mut without_value = Vec::new();
    // The workflow, and then the request.
    let mut said: Vec<String> = Vec::new();
    while let Some(word) = rest.next() {
        let request_began = said.len() > 1;
        if word.plain >= 2 && word.text == "--" {
            // Before the request it only ends the flags. Inside one it is also a dash somebody wrote.
            said.extend(request_began.then_some(word.text));
            said.extend(rest.map(|word| word.text));
            break;
        }
        let is_one = |name: &&str| word.is_flag(name);
        let is_flag = RUN_FLAGS.iter().any(is_one)
            || more_run_flags.iter().any(is_one)
            || (!request_began && LEADING_RUN_FLAGS.iter().any(is_one));
        if !is_flag {
            said.push(word.text);
        } else if word.text.contains('=') {
            arguments.push(word.text);
        } else if let Some(value) = rest
            .as_slice()
            .first()
            .filter(|next| !next.looks_like_a_flag())
        {
            arguments.push(format!("{}={}", word.text, value.text));
            rest.next();
        } else {
            without_value.push(word.text);
        }
    }
    arguments.append(&mut without_value);
    arguments.push("--".into());
    arguments.append(&mut said);
    Some(arguments)
}

fn texts(words: Vec<Word>) -> Vec<String> {
    words.into_iter().map(|word| word.text).collect()
}

fn read(line: &str) -> Option<Vec<Word>> {
    let mut words = Vec::new();
    let mut rest = line.chars().peekable();
    loop {
        while rest.next_if(|c| is_space(*c)).is_some() {}
        if rest.peek().is_none() {
            return Some(words);
        }
        let mut text = String::new();
        let mut plain = None;
        while let Some(c) = rest.next_if(|c| !is_space(*c)) {
            if matches!(c, '\'' | '"' | '\\') {
                plain.get_or_insert(text.len());
            }
            match c {
                '\'' => loop {
                    match rest.next()? {
                        '\'' => break,
                        quoted => text.push(quoted),
                    }
                },
                '"' => loop {
                    match rest.next()? {
                        '"' => break,
                        '\\' => match rest.next()? {
                            '\n' => {}
                            escaped @ ('$' | '`' | '"' | '\\') => text.push(escaped),
                            other => text.extend(['\\', other]),
                        },
                        quoted => text.push(quoted),
                    }
                },
                '\\' => match rest.next() {
                    Some('\n') => {}
                    escaped => text.push(escaped.unwrap_or('\\')),
                },
                other => text.push(other),
            }
        }
        let plain = plain.unwrap_or(text.len());
        words.push(Word { text, plain });
    }
}

const fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n')
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// What a question repeats is written by `shlex`, so both agree on every word it can hold.
    /// Reached by: `crates/client/src/ticket_command.rs`
    #[test]
    fn what_shlex_writes_reads_back_as_the_same_words() {
        let words = [
            "plain",
            "",
            "#42",
            "a#b",
            "it's",
            "two words",
            "say \"hi\"",
            "$HOME",
            "`ls`",
            "\\",
            "\\n",
            "a\nb",
            "a\tb",
            "!",
            "*",
            "~",
            "é ñ",
            "'\"'",
            "--run",
            "-",
            "--",
            "\u{a0}",
        ];
        for word in words {
            let line = shlex::try_join([word, "and", word]).unwrap();
            assert_eq!(split(&line).unwrap(), [word, "and", word], "{line}");
        }
        assert_eq!(split("  \t ").unwrap(), [""; 0]);
        assert_eq!(split("C:\\").unwrap(), ["C:\\"]);
        for line in ["it's", "say \"no", "a 'b", "\"\\"] {
            assert_eq!(split(line), None, "{line}");
        }
    }
}
