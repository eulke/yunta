//! The words of a `/yunta` command, read the same by every connector.
//!
//! They follow the quotes and backslashes of a shell. `#` does not start a comment as it does
//! there: it is how people name a ticket, and the rest of what they wrote would be lost in silence.
//! That is why `shlex` does not read them. It still writes them, because it quotes a `#` and what it
//! writes reads back here as the same words.

/// The words of `line`, or `None` when a quote is not closed.
#[must_use]
pub fn split(line: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut rest = line.chars().peekable();
    loop {
        while rest.next_if(|c| is_space(*c)).is_some() {}
        if rest.peek().is_none() {
            return Some(words);
        }
        let mut word = String::new();
        while let Some(c) = rest.next_if(|c| !is_space(*c)) {
            match c {
                '\'' => loop {
                    match rest.next()? {
                        '\'' => break,
                        quoted => word.push(quoted),
                    }
                },
                '"' => loop {
                    match rest.next()? {
                        '"' => break,
                        '\\' => match rest.next()? {
                            '\n' => {}
                            escaped @ ('$' | '`' | '"' | '\\') => word.push(escaped),
                            other => word.extend(['\\', other]),
                        },
                        quoted => word.push(quoted),
                    }
                },
                '\\' => match rest.next() {
                    Some('\n') => {}
                    escaped => word.push(escaped.unwrap_or('\\')),
                },
                plain => word.push(plain),
            }
        }
        words.push(word);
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
