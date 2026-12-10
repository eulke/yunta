//! Parsing `AGENTS.md` and `.agents/` entries, rules, tags, and crate tables.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use regex::Regex;

use super::repo::Repo;

pub(super) const MAP: &str = "AGENTS.md";
pub(super) const INDEX: &str = ".agents/README.md";
pub(super) const AGENT_DOCS: [&str; 5] = [
    INDEX,
    ".agents/architecture.md",
    ".agents/choices.md",
    ".agents/open.md",
    ".agents/traps.md",
];

pub(super) const RULE_SETS: [(&str, &[&str]); 2] = [
    (MAP, &["Rules"]),
    (
        ".agents/architecture.md",
        &["Product rules", "Cross-cutting"],
    ),
];

pub(super) struct Docs {
    texts: BTreeMap<&'static str, String>,
}

impl Docs {
    pub(super) fn read(repo: &Repo) -> Result<Docs, String> {
        let mut texts = BTreeMap::new();
        for path in std::iter::once(MAP).chain(AGENT_DOCS) {
            if let Some(text) = repo.read_if_there(path) {
                texts.insert(path, text);
            }
        }
        Ok(Docs { texts })
    }

    pub(super) fn text(&self, path: &str) -> Option<&str> {
        self.texts.get(path).map(String::as_str)
    }

    pub(super) fn each(&self) -> impl Iterator<Item = (&'static str, &str)> {
        self.texts.iter().map(|(path, text)| (*path, text.as_str()))
    }
}

pub(super) struct Entry {
    pub(super) line: usize,
    pub(super) title: String,
    pub(super) fields: BTreeMap<String, String>,
}

impl Entry {
    pub(super) fn paths(&self) -> Vec<String> {
        self.fields
            .get("Paths")
            .map(|paths| spans(paths))
            .unwrap_or_default()
    }
}

pub(super) fn entries(text: &str) -> Vec<Entry> {
    let Ok(field) = field_pattern() else {
        return Vec::new();
    };
    let mut out: Vec<Entry> = Vec::new();
    let mut current: Option<String> = None;
    for (at, line) in text.lines().enumerate() {
        if let Some(title) = line.strip_prefix("### ") {
            out.push(Entry {
                line: at + 1,
                title: title.trim().to_string(),
                fields: BTreeMap::new(),
            });
            current = None;
            continue;
        }
        if line.starts_with("## ") || line.starts_with("# ") {
            current = None;
            continue;
        }
        let Some(entry) = out.last_mut() else {
            continue;
        };
        if let Some(found) = field.captures(line) {
            let name = found.get(1).map_or("", |m| m.as_str()).to_string();
            let value = found.get(2).map_or("", |m| m.as_str()).to_string();
            entry.fields.insert(name.clone(), value);
            current = Some(name);
        } else if line.trim().is_empty() {
            current = Some("body".to_string());
        } else {
            if current.as_deref() == Some("Paths") && !line.trim_start().starts_with('`') {
                current = Some("body".to_string());
            }
            let name = current.clone().unwrap_or_else(|| "body".to_string());
            let value = entry.fields.entry(name).or_default();
            if !value.is_empty() {
                value.push(' ');
            }
            value.push_str(line.trim());
        }
    }
    out
}

pub(super) struct Rule {
    pub(super) line: usize,
    pub(super) text: String,
    pub(super) tags: Vec<Tag>,
    pub(super) paths: Vec<String>,
    pub(super) paths_said: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Tag {
    Test {
        krate: String,
        file: String,
        item: Option<String>,
    },
    Smell(String),
    Deps,
    Review,
    Malformed(String),
}

pub(super) fn rules(text: &str, sections: &[&str]) -> Vec<Rule> {
    let mut out: Vec<Rule> = Vec::new();
    let mut inside = false;
    let mut paths_open = false;
    for (at, line) in text.lines().enumerate() {
        if let Some(title) = line.strip_prefix("## ") {
            inside = sections.contains(&title.trim());
            continue;
        }
        if !inside {
            continue;
        }
        if let Some(bullet) = line.strip_prefix("- ") {
            out.push(Rule {
                line: at + 1,
                text: String::new(),
                tags: Vec::new(),
                paths: Vec::new(),
                paths_said: false,
            });
            paths_open = false;
            if let Some(rule) = out.last_mut() {
                paths_open = read_rule_line(rule, bullet, paths_open);
            }
        } else if let (Some(rule), true) = (out.last_mut(), line.starts_with("  ")) {
            paths_open = read_rule_line(rule, line.trim(), paths_open);
        } else {
            paths_open = false;
        }
    }
    for rule in &mut out {
        rule.tags = tags(&rule.text);
    }
    out
}

fn read_rule_line(rule: &mut Rule, line: &str, paths_open: bool) -> bool {
    if paths_open {
        rule.paths.extend(spans(line));
        return true;
    }
    let (said, paths) = match line.split_once("Paths:") {
        Some((said, paths)) => (said.trim_end(), Some(paths)),
        None => (line, None),
    };
    if !said.is_empty() {
        if !rule.text.is_empty() {
            rule.text.push(' ');
        }
        rule.text.push_str(said);
    }
    let Some(paths) = paths else {
        return false;
    };
    rule.paths_said = true;
    rule.paths.extend(spans(paths));
    true
}

pub(super) fn tags(text: &str) -> Vec<Tag> {
    let Ok(pat) = tag_pattern() else {
        return Vec::new();
    };
    pat.captures_iter(text)
        .map(|found| {
            let whole = found.get(0).map_or("", |m| m.as_str());
            if whole == "[deps]" {
                return Tag::Deps;
            }
            if whole == "[review]" {
                return Tag::Review;
            }
            let kind = found.get(1).map(|m| m.as_str());
            let named = found.get(2).map_or("", |m| m.as_str()).trim();
            match kind {
                Some("smell") => Tag::Smell(named.to_string()),
                Some("test") => {
                    let (file, item) = match named.split_once("::") {
                        Some((file, item)) => (file, Some(item.to_string())),
                        None => (named, None),
                    };
                    match file.split_once('/') {
                        Some((krate, file)) if !krate.is_empty() && !file.is_empty() => Tag::Test {
                            krate: krate.to_string(),
                            file: file.to_string(),
                            item,
                        },
                        _ => Tag::Malformed(format!("test {named}")),
                    }
                }
                _ => Tag::Review,
            }
        })
        .collect()
}

pub(super) fn table(text: &str, first: &str) -> Vec<(usize, Vec<String>)> {
    let header = format!("| {first} |");
    let mut rows = Vec::new();
    let mut lines = text.lines().enumerate();
    for (_, line) in lines.by_ref() {
        if line.starts_with(&header) {
            break;
        }
    }
    for (at, line) in lines.skip(1) {
        let Some(inner) = line.strip_prefix('|') else {
            break;
        };
        let cells = inner
            .trim_end_matches('|')
            .split('|')
            .map(|cell| cell.trim().to_string())
            .collect();
        rows.push((at + 1, cells));
    }
    rows
}

pub(super) fn spans(text: &str) -> Vec<String> {
    text.split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect()
}

pub(super) fn spans_by_line(text: &str) -> Vec<(usize, String)> {
    text.lines()
        .enumerate()
        .flat_map(|(at, line)| spans(line).into_iter().map(move |span| (at + 1, span)))
        .collect()
}

fn field_pattern() -> Result<&'static Regex, String> {
    static FIELD: OnceLock<Result<Regex, String>> = OnceLock::new();
    FIELD
        .get_or_init(|| {
            Regex::new(r"^([A-Z][A-Za-z]+): ?(.*)$").map_err(|e| format!("regex error: {e}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

fn tag_pattern() -> Result<&'static Regex, String> {
    static TAG: OnceLock<Result<Regex, String>> = OnceLock::new();
    TAG.get_or_init(|| {
        Regex::new(r"\[(test|smell) ([^\]]+)\]|\[review\]|\[deps\]")
            .map_err(|e| format!("regex error: {e}"))
    })
    .as_ref()
    .map_err(Clone::clone)
}
