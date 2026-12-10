//! Counts numeric `const` declarations in production code that lack a `///`
//! prose line explaining why they have that value.

const INT_TYPES: &[&str] = &[
    "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize",
];

/// Minimum alphabetic words on a `///` line to count as stating a reason.
const MIN_REASON_WORDS: usize = 3;

/// Minimum length of a word counted as prose in a constant's reason line.
const MIN_PROSE_WORD_LEN: usize = 2;

/// Counts integer constants in `source` whose value is fixed literally here and
/// that lack a `///` prose reason directly above them.
pub(super) fn numeric_consts_without_reason(source: &str) -> usize {
    let lines: Vec<&str> = source.lines().collect();
    lines
        .iter()
        .enumerate()
        .filter(|(_, line)| declares_numeric_const(line))
        .filter(|(at, _)| {
            let above = lines.get(..*at).unwrap_or(&[]);
            !states_a_reason(above)
        })
        .count()
}

fn states_a_reason(above: &[&str]) -> bool {
    above
        .iter()
        .rev()
        .take_while(|line| line.trim_start().starts_with(['/', '#']))
        .filter(|line| line.trim_start().starts_with("///"))
        .any(|line| {
            line.trim_start()
                .trim_start_matches('/')
                .split_whitespace()
                .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric()))
                .filter(|word| {
                    word.len() >= MIN_PROSE_WORD_LEN && word.chars().all(char::is_alphabetic)
                })
                .count()
                >= MIN_REASON_WORDS
        })
}

fn declares_numeric_const(line: &str) -> bool {
    let mut code = line.trim();
    if let Some(rest) = code.strip_prefix("pub") {
        code = rest
            .split_once(' ')
            .map_or("", |(_, tail)| tail)
            .trim_start();
    }
    let Some(declaration) = code.strip_prefix("const ") else {
        return false;
    };
    let Some((_name, typed)) = declaration.split_once(':') else {
        return false;
    };
    let Some((type_name, value)) = typed.split_once('=') else {
        return false;
    };
    if !INT_TYPES.contains(&type_name.trim()) {
        return false;
    }
    value
        .trim()
        .strip_suffix(';')
        .is_some_and(|v| is_integer_literal(v.trim()))
}

fn is_integer_literal(value: &str) -> bool {
    let terms: Vec<&str> = value
        .split(['+', '-', '*', '/', '(', ')'])
        .map(str::trim)
        .filter(|term| !term.is_empty())
        .collect();
    !terms.is_empty() && terms.iter().all(|term| is_one_literal(term))
}

fn is_one_literal(term: &str) -> bool {
    let digits = INT_TYPES
        .iter()
        .find_map(|suffix| term.strip_suffix(suffix))
        .unwrap_or(term);
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planted_numeric_const_without_reason_fails_until_documented() {
        assert_eq!(
            numeric_consts_without_reason("const LIMIT: usize = 10;\n"),
            1
        );
        assert_eq!(
            numeric_consts_without_reason(
                "/// Maximum idle timeout in seconds.\nconst LIMIT: usize = 10;\n"
            ),
            0
        );
    }
}
