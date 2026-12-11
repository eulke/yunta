//! Parsing `AGENTS.md` and `.agents/` entries, rules, tags, and crate tables
//! via `pulldown-cmark`.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag as MdTag, TagEnd};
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

fn line_at_offset(text: &str, byte_offset: usize) -> usize {
    text.get(..byte_offset).map_or(1, |prefix| {
        prefix.bytes().filter(|&b| b == b'\n').count() + 1
    })
}

pub(super) fn entries(text: &str) -> Vec<Entry> {
    let Ok(field) = field_pattern() else {
        return Vec::new();
    };

    // Collect heading boundaries via `pulldown-cmark` so headings inside fenced
    // code blocks are never mistaken for entry headers.
    let mut headings: Vec<(HeadingLevel, usize, usize, usize, String)> = Vec::new();
    let mut active_heading: Option<(HeadingLevel, usize, String)> = None;
    for (event, range) in Parser::new_ext(text, Options::ENABLE_TABLES).into_offset_iter() {
        match event {
            Event::Start(MdTag::Heading { level, .. }) => {
                active_heading = Some((level, range.start, String::new()));
            }
            Event::Text(t) | Event::Code(t) => {
                if let Some((_, _, ref mut title)) = active_heading {
                    title.push_str(&t);
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if let Some((_, _, ref mut title)) = active_heading {
                    title.push(' ');
                }
            }
            Event::End(TagEnd::Heading(_)) => {
                if let Some((level, start, title)) = active_heading.take() {
                    headings.push((level, start, range.end, line_at_offset(text, start), title));
                }
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    for (idx, (level, _start, body_start, line, title)) in headings.iter().enumerate() {
        if *level != HeadingLevel::H3 {
            continue;
        }
        let body_end = headings
            .get(idx + 1)
            .map_or(text.len(), |(_, next_start, _, _, _)| *next_start);
        let body = text.get(*body_start..body_end).unwrap_or("");
        let mut entry = Entry {
            line: *line,
            title: title.trim().to_string(),
            fields: BTreeMap::new(),
        };
        let mut current: Option<String> = None;
        for raw_line in body.lines() {
            if let Some(found) = field.captures(raw_line) {
                let name = found.get(1).map_or("", |m| m.as_str()).to_string();
                let value = found.get(2).map_or("", |m| m.as_str()).to_string();
                entry.fields.insert(name.clone(), value);
                current = Some(name);
            } else if raw_line.trim().is_empty() {
                current = Some("body".to_string());
            } else {
                if current.as_deref() == Some("Paths") && !raw_line.trim_start().starts_with('`') {
                    current = Some("body".to_string());
                }
                let name = current.clone().unwrap_or_else(|| "body".to_string());
                let value = entry.fields.entry(name).or_default();
                if !value.is_empty() {
                    value.push(' ');
                }
                value.push_str(raw_line.trim());
            }
        }
        out.push(entry);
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
    let mut in_section = false;
    let mut active_h2: Option<String> = None;
    let mut list_depth: usize = 0;

    for (event, range) in Parser::new_ext(text, Options::ENABLE_TABLES).into_offset_iter() {
        match event {
            Event::Start(MdTag::Heading {
                level: HeadingLevel::H2,
                ..
            }) => {
                active_h2 = Some(String::new());
            }
            Event::Text(t) | Event::Code(t) => {
                if let Some(ref mut title) = active_h2 {
                    title.push_str(&t);
                }
            }
            Event::End(TagEnd::Heading(HeadingLevel::H2)) => {
                if let Some(title) = active_h2.take() {
                    in_section = sections.contains(&title.trim());
                }
            }
            Event::Start(MdTag::List(_)) => {
                list_depth += 1;
            }
            Event::End(TagEnd::List(_)) => {
                list_depth = list_depth.saturating_sub(1);
            }
            Event::Start(MdTag::Item) if in_section && list_depth == 1 => {
                let raw_item = text.get(range.start..range.end).unwrap_or("");
                let mut rule = Rule {
                    line: line_at_offset(text, range.start),
                    text: String::new(),
                    tags: Vec::new(),
                    paths: Vec::new(),
                    paths_said: false,
                };
                let mut paths_open = false;
                for (idx, line) in raw_item.lines().enumerate() {
                    let cleaned = if idx == 0 {
                        line.trim_start()
                            .strip_prefix("- ")
                            .or_else(|| line.trim_start().strip_prefix("* "))
                            .unwrap_or(line.trim())
                    } else {
                        line.trim()
                    };
                    if cleaned.is_empty() {
                        paths_open = false;
                        continue;
                    }
                    paths_open = read_rule_line(&mut rule, cleaned, paths_open);
                }
                rule.tags = tags(&rule.text);
                out.push(rule);
            }
            _ => {}
        }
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
    let mut rows = Vec::new();
    let mut in_table = false;
    let mut in_head = false;
    let mut in_cell = false;
    let mut table_matches = false;
    let mut found_table = false;
    let mut row_line = 0usize;
    let mut current_row: Vec<String> = Vec::new();
    let mut current_cell = String::new();

    for (event, range) in Parser::new_ext(text, Options::ENABLE_TABLES).into_offset_iter() {
        if found_table {
            break;
        }
        match event {
            Event::Start(MdTag::Table(_)) => {
                in_table = true;
                table_matches = false;
            }
            Event::End(TagEnd::Table) => {
                if table_matches {
                    found_table = true;
                }
                in_table = false;
                table_matches = false;
            }
            Event::Start(MdTag::TableHead) if in_table => {
                in_head = true;
                current_row.clear();
            }
            Event::End(TagEnd::TableHead) if in_table => {
                in_head = false;
                table_matches = current_row.first().is_some_and(|cell| cell.trim() == first);
                current_row.clear();
            }
            Event::Start(MdTag::TableRow) if in_table && table_matches => {
                row_line = line_at_offset(text, range.start);
                current_row.clear();
            }
            Event::End(TagEnd::TableRow) if in_table && table_matches => {
                rows.push((row_line, std::mem::take(&mut current_row)));
            }
            Event::Start(MdTag::TableCell) if in_table && (in_head || table_matches) => {
                in_cell = true;
                current_cell.clear();
            }
            Event::End(TagEnd::TableCell) if in_cell => {
                in_cell = false;
                current_row.push(std::mem::take(&mut current_cell).trim().to_string());
            }
            Event::Text(t) if in_cell => {
                current_cell.push_str(&t);
            }
            Event::Code(c) if in_cell => {
                current_cell.push('`');
                current_cell.push_str(&c);
                current_cell.push('`');
            }
            Event::SoftBreak | Event::HardBreak if in_cell => {
                current_cell.push(' ');
            }
            _ => {}
        }
    }
    rows
}

pub(super) fn spans(text: &str) -> Vec<String> {
    Parser::new_ext(text, Options::ENABLE_TABLES)
        .filter_map(|event| match event {
            Event::Code(code) => Some(code.into_string()),
            _ => None,
        })
        .collect()
}

pub(super) fn spans_by_line(text: &str) -> Vec<(usize, String)> {
    Parser::new_ext(text, Options::ENABLE_TABLES)
        .into_offset_iter()
        .filter_map(|(event, range)| match event {
            Event::Code(code) => Some((line_at_offset(text, range.start), code.into_string())),
            _ => None,
        })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pulldown_cmark_ignores_fenced_headings_and_backticks() {
        let md = "\
### Real entry
Paths: `crates/cli/src/main.rs`

```markdown
### Fake heading inside fence
`crates/fake/not_a_span.rs`
```
";
        let parsed = entries(md);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].title, "Real entry");
        assert_eq!(parsed[0].paths(), vec!["crates/cli/src/main.rs"]);

        let code_spans: Vec<String> = spans_by_line(md).into_iter().map(|(_, s)| s).collect();
        assert_eq!(code_spans, vec!["crates/cli/src/main.rs"]);
    }
}
