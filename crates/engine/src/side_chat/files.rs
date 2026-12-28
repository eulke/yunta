//! The files a question can open, read by Yunta for a CLI that may run nothing.
//!
//! Codex has no tool that reads one file. It runs a command, and a command reads whatever the box
//! shows, the CLI's own login among it. So a question to Codex runs none, and these tools are all
//! it has: they open what the policy lets another CLI open, the files beside the page and the
//! run's own tree.
//!
//! The daemon reads here outside any box, while an agent of the run may be changing that tree. A
//! path is followed to where it leads first, and the file there is opened without following a
//! link, so one that an agent leaves in its tree never takes the daemon out of it.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use regex::Regex;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;
use yunta_domain::breakdown::counted;
use yunta_domain::document::split_lines;
use yunta_providers::port::ReadingTool;
use yunta_workspace::git::HermeticGit;

use super::brief::DeskFile;
use crate::tools::schemas::schema_object;
use crate::tools::SessionGate;
use crate::workflows::{open_confined_regular_file, MAX_CONFINED_TEXT_FILE_BYTES};

/// 400 lines at a time: most files of code are read in one or two goes.
const READ_LINES: usize = 400;
/// 40 KiB at a time, for a file of long lines: about ten thousand tokens.
const READ_BYTES: usize = 40 * 1024;
/// 2,000 characters of a line: past them it was written by a program for another.
const LINE_WORDS: usize = 2_000;

/// 100 lines that match: more of them say the text is too common to look for.
const FOUND_LINES: usize = 100;
/// 240 characters of a line that matches: enough to tell whether its file is the one to read.
const FOUND_WORDS: usize = 240;
/// 3 s: a large repository read from one end to the other. The whole answer has less than two
/// minutes.
const SEARCHES_FOR: Duration = Duration::from_secs(3);

/// 300 names: a longer list says what each directory holds instead.
const LISTED: usize = 300;

/// 8 KiB: how far git looks into a file for the byte that says it is not text.
const TELLS_TEXT: u64 = 8 * 1024;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadFile {
    /// The name of a file beside the page, or the path of a file of the code from its root.
    path: String,
    /// The line to start at, counted from 1. Without it, the file is read from its start.
    #[serde(default)]
    start_line: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct FindText {
    /// The text to look for, or a regular expression.
    text: String,
    /// The file or the directory to look in. Without it, everything is searched.
    #[serde(default)]
    under: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListFiles {
    /// The directory to list, from the root of the code. Without it, all of the code.
    #[serde(default)]
    under: Option<String>,
}

/// The file a call to read one names, as the model wrote it.
pub(super) fn file_named_by(arguments: &str) -> Option<String> {
    let asked: ReadFile = serde_json::from_str(arguments).ok()?;
    Path::new(&asked.path).is_relative().then_some(asked.path)
}

pub(super) struct Files {
    desk: PathBuf,
    /// The names of the files beside the page.
    beside: Vec<String>,
    /// The run's own tree, while it exists.
    code: Option<PathBuf>,
    git: HermeticGit,
    gate: SessionGate,
}

impl Files {
    pub(super) fn of(
        desk: PathBuf,
        beside: &[DeskFile],
        code: Option<PathBuf>,
        git: HermeticGit,
        gate: SessionGate,
    ) -> Self {
        Self {
            desk,
            beside: beside.iter().map(|file| file.name.clone()).collect(),
            code,
            git,
            gate,
        }
    }

    pub(super) fn tools(self) -> Vec<ReadingTool> {
        let files = Arc::new(self);
        let mut tools = vec![
            tool(
                &files,
                "read_file",
                "Reads a text file: one beside the page, or one of the run's code.",
                Self::read,
            ),
            tool(
                &files,
                "find_text",
                "Finds the lines that hold a text, in the files beside the page and in the run's code.",
                Self::find,
            ),
        ];
        if files.code.is_some() {
            tools.push(tool(
                &files,
                "list_files",
                "Lists the files of the run's code, without the ones git ignores.",
                Self::list,
            ));
        }
        tools
    }

    fn read(&self, asked: &ReadFile) -> Result<String, String> {
        let file = self.file(&asked.path)?;
        let text = file.text()?;
        let lines = split_lines(&text);
        let start = asked.start_line.unwrap_or(1).max(1);
        if lines.is_empty() {
            return Ok(format!("`{}` is empty.", file.name));
        }
        let mut read = String::new();
        let mut next = start;
        for line in lines.iter().skip(start - 1).take(READ_LINES) {
            let line = format!("{next}: {}\n", cut(line, LINE_WORDS));
            if read.len() + line.len() > READ_BYTES {
                break;
            }
            read.push_str(&line);
            next += 1;
        }
        if next == start {
            let all = counted(lines.len(), "line", "lines");
            return Err(format!("`{}` has {all}.", file.name));
        }
        if next <= lines.len() {
            read.push_str(&format!(
                "It has {}. Go on with `start_line` {next}.",
                counted(lines.len(), "line", "lines")
            ));
        }
        Ok(read)
    }

    fn find(&self, asked: &FindText) -> Result<String, String> {
        let wanted = matching(&asked.text)?;
        let until = Instant::now() + SEARCHES_FOR;
        let mut found = Vec::new();
        for file in self.files_in(asked.under.as_deref())? {
            if Instant::now() > until {
                found.push(format!(
                    "The search stopped after {} seconds, before it had read every file. Say where to look with `under`.",
                    SEARCHES_FOR.as_secs()
                ));
                return Ok(found.join("\n"));
            }
            // What is gone by now, or is not text, holds nothing to find.
            let Ok(text) = file.text() else { continue };
            for (at, line) in split_lines(&text).iter().enumerate() {
                if !wanted.is_match(line) {
                    continue;
                }
                if found.len() == FOUND_LINES {
                    found.push(
                        "There are more. Look for something rarer, or say where with `under`."
                            .to_string(),
                    );
                    return Ok(found.join("\n"));
                }
                let line = cut(line.trim(), FOUND_WORDS);
                found.push(format!("{}:{}: {line}", file.name, at + 1));
            }
        }
        if found.is_empty() {
            return Ok(format!("Nothing holds `{}`.", asked.text));
        }
        Ok(found.join("\n"))
    }

    fn list(&self, asked: &ListFiles) -> Result<String, String> {
        let code = self.code()?;
        let under = within(code, asked.under.as_deref().unwrap_or_default())?;
        let mut names = self.code_in(&under)?;
        // Git still names a tracked file that somebody deleted.
        names.retain(|name| code.join(name).symlink_metadata().is_ok());
        if names.is_empty() {
            return Err(format!("There are no files in `{under}`."));
        }
        if names.len() <= LISTED {
            return Ok(names.join("\n"));
        }
        let mut entries: BTreeMap<&str, usize> = BTreeMap::new();
        let inside = if under.is_empty() { 0 } else { under.len() + 1 };
        for name in &names {
            let directory = name[inside..].find('/').map(|end| inside + end + 1);
            *entries
                .entry(&name[..directory.unwrap_or(name.len())])
                .or_default() += 1;
        }
        let left_out = entries.len().saturating_sub(LISTED);
        let mut told: Vec<String> = entries
            .into_iter()
            .take(LISTED)
            .map(|(entry, count)| match entry.strip_suffix('/') {
                Some(_) => format!("{entry} ({})", counted(count, "file", "files")),
                None => entry.to_string(),
            })
            .collect();
        if left_out > 0 {
            let more = counted(left_out, "more is", "more are");
            told.push(format!("{more} not in this list."));
        }
        Ok(told.join("\n"))
    }

    fn code(&self) -> Result<&Path, String> {
        self.code.as_deref().ok_or_else(|| {
            "The code of this run is no longer here. Only the files beside the page are."
                .to_string()
        })
    }

    /// The file `path` leads to: one beside the page, or one of the code.
    fn file(&self, path: &str) -> Result<File<'_>, String> {
        let path = path.trim();
        let root = if self.beside.iter().any(|name| name == path) {
            &self.desk
        } else {
            self.code()?
        };
        let name = within(root, path)?;
        if root.join(&name).is_dir() {
            return Err(format!(
                "`{path}` is a directory. `list_files` says what is in it."
            ));
        }
        Ok(File { root, name })
    }

    /// The files a search goes through, the ones beside the page first.
    fn files_in(&self, under: Option<&str>) -> Result<Vec<File<'_>>, String> {
        let under = under.unwrap_or_default().trim();
        let beside = self
            .beside
            .iter()
            .filter(|name| under.is_empty() || *name == under)
            .map(|name| File {
                root: &self.desk,
                name: name.clone(),
            });
        let mut files: Vec<File<'_>> = beside.collect();
        let only_beside = !under.is_empty() && !files.is_empty();
        if let (false, Some(root)) = (only_beside, self.code.as_deref()) {
            let names = self.code_in(&within(root, under)?)?;
            files.extend(names.into_iter().map(|name| File { root, name }));
        }
        if files.is_empty() {
            return Err(no_file(under));
        }
        Ok(files)
    }

    /// The paths of the code at `under`, or in it, as git lists them.
    fn code_in(&self, under: &str) -> Result<Vec<String>, String> {
        let mut names = self
            .git
            .files(self.code()?)
            .map_err(|_| "The files of the code could not be listed.".to_string())?;
        names.retain(|name| {
            under.is_empty()
                || name
                    .strip_prefix(under)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        });
        Ok(names)
    }
}

/// A file as `name` leads to it from `root`.
struct File<'a> {
    root: &'a Path,
    name: String,
}

impl File<'_> {
    fn text(&self) -> Result<String, String> {
        let unread = || format!("`{}` could not be read.", self.name);
        let mut file =
            open_confined_regular_file(self.root, &self.name).map_err(|_| no_file(&self.name))?;
        let mut bytes = Vec::new();
        file.by_ref()
            .take(TELLS_TEXT)
            .read_to_end(&mut bytes)
            .map_err(|_| unread())?;
        if bytes.contains(&0) {
            return Err(format!("`{}` is not text.", self.name));
        }
        file.take(MAX_CONFINED_TEXT_FILE_BYTES)
            .read_to_end(&mut bytes)
            .map_err(|_| unread())?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

fn tool<Asked: JsonSchema + DeserializeOwned + 'static>(
    files: &Arc<Files>,
    name: &'static str,
    description: &'static str,
    answers: fn(&Files, &Asked) -> Result<String, String>,
) -> ReadingTool {
    let files = Arc::clone(files);
    ReadingTool {
        name,
        description,
        input: Value::Object(schema_object::<Asked>()),
        read: Arc::new(move |arguments| {
            if files.gate.is_closed() {
                return Err(SessionGate::CLOSED.to_string());
            }
            let asked = Asked::deserialize(arguments).map_err(|why| why.to_string())?;
            answers(&files, &asked)
        }),
    }
}

/// Where `path` leads from `root`, with its links followed. Empty for `root` itself.
fn within(root: &Path, path: &str) -> Result<String, String> {
    let path = path.trim();
    // What a model writes for the root of the code.
    let asked = if path == "/" { "" } else { path };
    let (Ok(root), Ok(leads_to)) = (
        std::fs::canonicalize(root),
        std::fs::canonicalize(root.join(asked)),
    ) else {
        return Err(no_file(path));
    };
    let inside = leads_to.strip_prefix(&root).ok().and_then(Path::to_str);
    inside.map(str::to_string).ok_or_else(|| no_file(path))
}

fn no_file(path: &str) -> String {
    format!("There is no `{path}` beside the page or in the code of this run.")
}

/// What finds `text` as it is, and as the regular expression it may be.
fn matching(text: &str) -> Result<Regex, String> {
    if text.trim().is_empty() {
        return Err("Say what to look for in `text`.".to_string());
    }
    let as_it_is = regex::escape(text);
    Regex::new(&format!("(?:{text})|(?:{as_it_is})"))
        .or_else(|_| Regex::new(&as_it_is))
        .map_err(|_| "It is too long to look for.".to_string())
}

fn cut(line: &str, limit: usize) -> String {
    match line.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line.to_string(),
    }
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::os::unix::fs::symlink;

    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    /// A desk with one file, a repository beside it, and something the box would hide.
    struct Place {
        dir: TempDir,
        git: HermeticGit,
    }

    impl Place {
        fn with(files: &[(&str, &str)]) -> Self {
            let dir = TempDir::new().unwrap();
            let git =
                HermeticGit::new(dir.path().join("git"), &yunta_testkit::host::path_var()).unwrap();
            let place = Self { dir, git };
            place.write("desk/record.md", "The narwhal was asked for.\n");
            place.write("login/token", "a secret");
            place.write("code/.gitignore", "out/\n");
            for (name, text) in files {
                place.write(&format!("code/{name}"), text);
            }
            place.run(&["init", "-b", "main"]);
            place.run(&["add", "."]);
            place
        }

        fn at(&self, path: &str) -> PathBuf {
            self.dir.path().join(path)
        }

        fn write(&self, path: &str, text: &str) {
            let path = self.at(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn run(&self, args: &[&str]) {
            self.git.run(&self.at("code"), args).unwrap();
        }

        fn tools(&self, code: Option<PathBuf>) -> Vec<ReadingTool> {
            let beside = DeskFile {
                name: "record.md".to_string(),
                called: "the record".to_string(),
                content: String::new(),
            };
            let (git, gate) = (self.git.clone(), SessionGate::default());
            Files::of(self.at("desk"), &[beside], code, git, gate).tools()
        }

        fn call(&self, name: &str, arguments: Value) -> Result<String, String> {
            let tools = self.tools(Some(self.at("code")));
            let tool = tools.iter().find(|tool| tool.name == name).unwrap();
            (tool.read)(&arguments)
        }
    }

    #[test]
    fn a_question_reads_what_is_beside_its_page_and_the_code() {
        let long: String = (1..=1_000).map(|line| format!("line {line}\n")).collect();
        let place = Place::with(&[
            ("src/a.rs", "fn main() {\n    narwhal(\"[1]\");\n}\n"),
            ("src/b/c.rs", "// narwhal\n"),
            ("README.md", "The code.\n"),
            ("long.txt", &long),
            ("empty.txt", ""),
            ("logo.png", "PNG\0narwhal"),
            ("gone.rs", "// narwhal\n"),
        ]);
        std::fs::remove_file(place.at("code/gone.rs")).unwrap();
        place.write("code/new.rs", "// not in git yet\n");
        place.write("code/out/built.rs", "// narwhal\n");
        symlink("README.md", place.at("code/CLAUDE.md")).unwrap();
        let whole = place.at("code/README.md");
        let last_of = |text: &str| text.lines().next_back().unwrap().to_string();

        for (path, told) in [
            (json!("record.md"), "1: The narwhal was asked for.\n"),
            (json!("README.md"), "1: The code.\n"),
            (json!("./src/../README.md"), "1: The code.\n"),
            (json!(whole), "1: The code.\n"),
            // A link inside the code leads to one more file of the code.
            (json!("CLAUDE.md"), "1: The code.\n"),
            (json!("empty.txt"), "`empty.txt` is empty."),
        ] {
            let read = place.call("read_file", json!({ "path": path }));
            assert_eq!(read.as_deref(), Ok(told), "{path}");
        }
        let read = place.call("read_file", json!({ "path": "long.txt" }));
        assert_eq!(
            last_of(&read.unwrap()),
            "It has 1,000 lines. Go on with `start_line` 401."
        );
        let end = json!({ "path": "long.txt", "start_line": 999 });
        assert_eq!(
            place.call("read_file", end).as_deref(),
            Ok("999: line 999\n1000: line 1000\n")
        );
        for (arguments, why) in [
            (
                json!({ "path": "long.txt", "start_line": 1_001 }),
                "`long.txt` has 1,000 lines.",
            ),
            (json!({ "path": "logo.png" }), "`logo.png` is not text."),
            (
                json!({ "path": "src" }),
                "`src` is a directory. `list_files` says what is in it.",
            ),
        ] {
            let read = place.call("read_file", arguments);
            assert_eq!(read.unwrap_err(), why);
        }

        let everywhere = "record.md:1: The narwhal was asked for.\n\
             src/a.rs:2: narwhal(\"[1]\");\n\
             src/b/c.rs:1: // narwhal";
        for (arguments, told) in [
            (json!({ "text": "narwhal" }), everywhere),
            (json!({ "text": "narw(hal|al)" }), everywhere),
            (
                json!({ "text": "narwhal", "under": "src/b" }),
                "src/b/c.rs:1: // narwhal",
            ),
            (
                json!({ "text": "narwhal", "under": "record.md" }),
                "record.md:1: The narwhal was asked for.",
            ),
            // Not a regular expression, and one that would not match itself.
            (json!({ "text": "main(" }), "src/a.rs:1: fn main() {"),
            (
                json!({ "text": "(\"[1]\")" }),
                "src/a.rs:2: narwhal(\"[1]\");",
            ),
            (json!({ "text": "wombat" }), "Nothing holds `wombat`."),
        ] {
            let found = place.call("find_text", arguments.clone());
            assert_eq!(found.as_deref(), Ok(told), "{arguments}");
        }
        let found = place.call("find_text", json!({ "text": "line", "under": "long.txt" }));
        let found = found.unwrap();
        assert_eq!(found.lines().count(), 101);
        assert_eq!(
            last_of(&found),
            "There are more. Look for something rarer, or say where with `under`."
        );

        let all = ".gitignore\nCLAUDE.md\nREADME.md\nempty.txt\nlogo.png\nlong.txt\nnew.rs\nsrc/a.rs\nsrc/b/c.rs";
        for (arguments, told) in [
            (json!({}), all),
            (json!({ "under": "." }), all),
            (json!({ "under": "/" }), all),
            (json!({ "under": "src" }), "src/a.rs\nsrc/b/c.rs"),
        ] {
            let listed = place.call("list_files", arguments.clone());
            assert_eq!(listed.as_deref(), Ok(told), "{arguments}");
        }
    }

    /// An agent of the run can leave a link anywhere in its tree, and the daemon that reads can
    /// open what no box of the run shows.
    #[test]
    fn nothing_else_of_the_machine_can_be_opened() {
        let place = Place::with(&[("src/a.rs", "// a secret of nobody\n")]);
        symlink("../login/token", place.at("code/link")).unwrap();
        symlink(place.at("login"), place.at("code/way")).unwrap();
        place.run(&["add", "."]);
        for path in [
            place.at("login/token").display().to_string(),
            "../login/token".to_string(),
            "src/../../login/token".to_string(),
            "link".to_string(),
            "way/token".to_string(),
            "way".to_string(),
            "/etc/hosts".to_string(),
            "~/.ssh/config".to_string(),
            "nothing.rs".to_string(),
        ] {
            let why = format!("There is no `{path}` beside the page or in the code of this run.");
            for (name, arguments) in [
                ("read_file", json!({ "path": path })),
                ("find_text", json!({ "text": "a", "under": path })),
                ("list_files", json!({ "under": path })),
            ] {
                let told = place.call(name, arguments);
                assert_eq!(told.unwrap_err(), why, "{name} {path}");
            }
        }
        let found = place.call("find_text", json!({ "text": "secret" }));
        assert_eq!(found.as_deref(), Ok("src/a.rs:1: // a secret of nobody"));
    }

    #[test]
    fn a_long_list_says_what_each_directory_holds() {
        let names: Vec<String> = (0..400)
            .map(|n| format!("src/part{}/{n}.rs", n % 2))
            .collect();
        let mut files: Vec<(&str, &str)> = names.iter().map(|name| (name.as_str(), "")).collect();
        files.push(("src/lib.rs", ""));
        let place = Place::with(&files);
        assert_eq!(
            place.call("list_files", json!({})).as_deref(),
            Ok(".gitignore\nsrc/ (401 files)")
        );
        assert_eq!(
            place
                .call("list_files", json!({ "under": "src" }))
                .as_deref(),
            Ok("src/lib.rs\nsrc/part0/ (200 files)\nsrc/part1/ (200 files)")
        );
    }

    #[test]
    fn a_run_without_its_code_is_read_from_what_is_beside_the_page() {
        let place = Place::with(&[("src/a.rs", "")]);
        let tools = place.tools(None);
        let names: Vec<&str> = tools.iter().map(|tool| tool.name).collect();
        assert_eq!(names, ["read_file", "find_text"]);
        let [read, find] = [&tools[0].read, &tools[1].read];
        assert!(read(&json!({ "path": "record.md" })).is_ok());
        assert!(find(&json!({ "text": "narwhal" })).is_ok());
        let gone = "The code of this run is no longer here. Only the files beside the page are.";
        assert_eq!(read(&json!({ "path": "src/a.rs" })).unwrap_err(), gone);
    }

    #[test]
    fn a_call_that_is_not_understood_says_why() {
        let place = Place::with(&[]);
        for (name, arguments, why) in [
            ("read_file", json!({}), "missing field `path`"),
            (
                "read_file",
                json!({ "path": "a", "lines": 3 }),
                "unknown field `lines`",
            ),
            ("find_text", json!({ "text": " " }), "Say what to look for"),
        ] {
            let told = place.call(name, arguments).unwrap_err();
            assert!(told.contains(why), "{told}");
        }
    }
}
