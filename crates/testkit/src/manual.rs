//! What the manual shows, for a test that does what its pages say: the fenced blocks of a page, and
//! the `yunta` commands a person copies from them.
//!
//! The words of a [`ShownCommand`] are the ones a shell gives the program. What the reader puts
//! there, such as `<run-id>` or `$YUNTA_TOKEN`, has a value of its kind.

use std::path::{Path, PathBuf};
use std::{fs, io};

use yunta_domain::id::RunId;

/// One page of the manual.
#[derive(Debug, Clone)]
pub struct Page {
    /// Where it is, from the root of the repository.
    pub path: PathBuf,
    text: String,
}

/// A fenced block of a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    /// What its fence says of it, such as `sh`.
    pub kind: String,
    /// The line of the page its text begins in.
    pub line: usize,
    pub text: String,
}

/// A `yunta` command of a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownCommand {
    /// Where a person finds it, as `docs/index.md:12`.
    pub place: String,
    pub words: Vec<String>,
}

/// `README.md` and every page in `docs`.
pub fn pages() -> io::Result<Vec<Page>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut found = vec![PathBuf::from("README.md")];
    let mut folders = vec![PathBuf::from("docs")];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(root.join(&folder))? {
            let entry = entry?;
            let path = folder.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                folders.push(path);
            } else if path.extension().is_some_and(|extension| extension == "md") {
                found.push(path);
            }
        }
    }
    found.sort();
    let read = |path: PathBuf| {
        let text = fs::read_to_string(root.join(&path))?;
        Ok(Page { path, text })
    };
    found.into_iter().map(read).collect()
}

/// Every `yunta bridge <name>` of the manual, with only the words after the name: the options the
/// program of that bridge gets.
pub fn bridge_commands(name: &str) -> io::Result<Vec<ShownCommand>> {
    let shown = pages()?.into_iter().flat_map(|page| page.commands());
    let of_the_bridge = shown.filter_map(|command| {
        let named =
            |pair: &[String]| matches!(pair, [verb, said] if verb == "bridge" && said == name);
        let at = command.words.windows(2).position(named)?;
        let words = command.words.into_iter().skip(at + 2).collect();
        Some(ShownCommand { words, ..command })
    });
    Ok(of_the_bridge.collect())
}

impl Page {
    /// Its fenced blocks, in order.
    #[must_use]
    pub fn blocks(&self) -> Vec<Block> {
        let mut blocks = Vec::new();
        let mut open: Option<Block> = None;
        for (above, line) in self.text.lines().enumerate() {
            let fence = line.trim().strip_prefix("```");
            match (fence, &mut open) {
                (Some(_), Some(_)) => blocks.extend(open.take()),
                (Some(kind), None) => {
                    open = Some(Block {
                        kind: kind.trim().to_owned(),
                        // The fence is the line after the ones above, and the text the one after it.
                        line: above + 2,
                        text: String::new(),
                    });
                }
                (None, Some(block)) => {
                    block.text.push_str(line);
                    block.text.push('\n');
                }
                (None, None) => {}
            }
        }
        blocks
    }

    /// The rows of its tables, as the cells of each. A cell that writes a bar as `\|` is read as two.
    #[must_use]
    pub fn rows(&self) -> Vec<Vec<String>> {
        let cells = |line: &str| {
            let row = line.trim().strip_prefix('|')?.strip_suffix('|')?;
            Some(row.split('|').map(|cell| cell.trim().to_owned()).collect())
        };
        self.text.lines().filter_map(cells).collect()
    }

    /// The `yunta` commands of its shell blocks.
    #[must_use]
    pub fn commands(&self) -> Vec<ShownCommand> {
        let blocks = self.blocks().into_iter();
        let shell = blocks.filter(|block| matches!(block.kind.as_str(), "sh" | "bash" | "console"));
        let commands = shell.flat_map(|block| {
            let lines = commands_of(&block.text).into_iter();
            let place = |above| format!("{}:{}", self.path.display(), block.line + above);
            let shown = |(above, words)| ShownCommand {
                place: place(above),
                words,
            };
            lines.map(shown).collect::<Vec<_>>()
        });
        commands.collect()
    }
}

/// The `yunta` commands of a shell block, each after how many lines are above it. A command goes on
/// in the next line after a `\`.
fn commands_of(shell: &str) -> Vec<(usize, Vec<String>)> {
    let mut commands = Vec::new();
    let mut lines = shell.lines().map(str::trim).enumerate();
    while let Some((above, line)) = lines.next() {
        let mut command = line.strip_prefix("$ ").unwrap_or(line).to_owned();
        while let Some(begun) = command.strip_suffix('\\') {
            let rest = lines.next().map_or("", |(_, rest)| rest);
            command = format!("{begun} {rest}");
        }
        let words = words_of(&command);
        if words.first().is_some_and(|program| program == "yunta") {
            commands.push((above, words));
        }
    }
    commands
}

/// The words of a command: neither the variables set before it, nor a comment or the program its
/// output goes to.
fn words_of(command: &str) -> Vec<String> {
    let written = shlex::split(command).unwrap_or_default();
    let is_variable = |word: &String| {
        let named = word.split_once('=').map(|(name, _)| name);
        named.is_some_and(|name| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    };
    let ends = |word: &String| word == "|" || word.starts_with('#');
    let words = written.into_iter().skip_while(is_variable);
    words
        .take_while(|word| !ends(word))
        .map(|word| filled_in(&word))
        .collect()
}

/// `word` with a value for what the reader puts there.
fn filled_in(word: &str) -> String {
    if let Some((flag, value)) = word.split_once('=') {
        if flag.starts_with('-') {
            return format!("{flag}={}", filled_in(value));
        }
    }
    if word.starts_with('$') {
        return "from-the-environment".to_owned();
    }
    let Some(named) = word
        .strip_prefix('<')
        .and_then(|word| word.strip_suffix('>'))
    else {
        return word.to_owned();
    };
    let named = named.to_ascii_lowercase();
    let says = |words: &[&str]| words.iter().any(|word| named.contains(word));
    if says(&[
        "ms", "num", "seq", "cursor", "level", "amount", "limit", "line", "port",
    ]) {
        "1".to_owned()
    } else if says(&["url"]) {
        "https://example.invalid/hook".to_owned()
    } else if says(&["addr", "host"]) {
        "127.0.0.1:8443".to_owned()
    } else if says(&["sha"]) {
        "0123456789abcdef".to_owned()
    } else if named.ends_with("run-id") {
        RunId::from_parts(1_700_000_000_000, 1).to_string()
    } else if says(&["path", "file", "dir"]) {
        "demo.yaml".to_owned()
    } else {
        "sample-id".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(text: &str) -> Page {
        Page {
            path: "docs/a.md".into(),
            text: text.to_owned(),
        }
    }

    #[test]
    fn a_command_has_the_words_a_shell_gives_the_program() {
        let page = page(
            "Run it:\n\n```sh\n# first\nA=1 yunta \\\n  run \"two words\" \\\n  --run <run-id> | less\nls\nyunta open --token \"$T\" # last\n```\n\n```yaml\nyunta: 1\n```\n",
        );
        let run = RunId::from_parts(1_700_000_000_000, 1).to_string();
        let shown: Vec<_> = page
            .commands()
            .into_iter()
            .map(|shown| (shown.place, shown.words))
            .collect();
        assert_eq!(
            shown,
            [
                (
                    "docs/a.md:5".to_owned(),
                    ["yunta", "run", "two words", "--run", &run]
                        .map(str::to_owned)
                        .to_vec()
                ),
                (
                    "docs/a.md:9".to_owned(),
                    ["yunta", "open", "--token", "from-the-environment"]
                        .map(str::to_owned)
                        .to_vec()
                ),
            ]
        );
    }

    #[test]
    fn a_table_is_read_by_its_cells() {
        let page = page("a | b\n\n| Whom | What |\n| --- | --- |\n| Itself | `a`, `b` |\n");
        let row = |cells: [&str; 2]| cells.map(str::to_owned).to_vec();
        assert_eq!(
            page.rows(),
            [
                row(["Whom", "What"]),
                row(["---", "---"]),
                row(["Itself", "`a`, `b`"])
            ]
        );
    }

    #[test]
    fn a_block_says_its_kind_and_where_it_begins() {
        let page = page("```json bridge\n{}\n```\ntext\n```\na\nb\n```\n");
        let block = |kind: &str, line, text: &str| Block {
            kind: kind.to_owned(),
            line,
            text: text.to_owned(),
        };
        assert_eq!(
            page.blocks(),
            [block("json bridge", 2, "{}\n"), block("", 6, "a\nb\n")]
        );
    }
}
