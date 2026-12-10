//! Per-path digest printed by `cargo xtask docs --about [<paths>]`.

use super::agents::{self, Docs, Entry, Rule, RULE_SETS};
use super::checks::{reach, rust_files, Reach};
use super::repo::{compile_glob, Repo};

const AGENT_CONFIG_GLOBS: &[&str] = &[".claude/**", ".codex/**", ".agents/skills/**", ".mcp.json"];

pub(super) fn digest(repo: &Repo, docs: &Docs, paths: &[String]) -> Result<String, String> {
    let known = Known::read(repo, docs)?;
    Ok(shown(paths)
        .map(|path| block(repo, path, &known.about(path)))
        .collect())
}

fn shown(paths: &[String]) -> impl Iterator<Item = &str> {
    let config: Vec<_> = AGENT_CONFIG_GLOBS
        .iter()
        .filter_map(|g| compile_glob(g).ok())
        .collect();
    paths
        .iter()
        .map(String::as_str)
        .filter(move |path| !config.iter().any(|m| m.is_match(path)))
}

fn block(repo: &Repo, path: &str, records: &[String]) -> String {
    let mut out = format!("{path}\n");
    if let Some(chain) = module_chain(&|file: &str| repo.holds(file), path) {
        out += &format!("  modules  {}\n", chain.join(" > "));
    }
    if records.is_empty() {
        out += "  rules    none recorded for this path\n";
    }
    for record in records {
        out += &format!("  {record}\n");
    }
    out
}

struct Known {
    rules: Vec<(&'static str, Rule)>,
    traps: Vec<Entry>,
    open: Vec<Entry>,
    reach: Vec<(String, Reach)>,
}

impl Known {
    fn read(repo: &Repo, docs: &Docs) -> Result<Known, String> {
        let mut rules: Vec<(&'static str, Rule)> = Vec::new();
        for (file, sections) in RULE_SETS {
            if let Some(text) = docs.text(file) {
                rules.extend(
                    agents::rules(text, sections)
                        .into_iter()
                        .map(|rule| (file, rule)),
                );
            }
        }
        let entries_of = |file: &str| docs.text(file).map(agents::entries).unwrap_or_default();
        let mut reached = Vec::new();
        for file in rust_files(repo) {
            let text = repo.read(file)?;
            reached.extend(
                reach(&text)
                    .into_iter()
                    .map(|note| (file.to_string(), note)),
            );
        }
        Ok(Known {
            rules,
            traps: entries_of(".agents/traps.md"),
            open: entries_of(".agents/open.md"),
            reach: reached,
        })
    }

    fn about(&self, path: &str) -> Vec<String> {
        let mut records = Vec::new();
        for (file, rule) in &self.rules {
            if selects(&rule.paths, path) {
                records.push(format!(
                    "rule     {}  {file}:{}",
                    first_sentence(&rule.text),
                    rule.line
                ));
            }
        }
        for (label, file, entries) in [
            ("trap", ".agents/traps.md", &self.traps),
            ("open", ".agents/open.md", &self.open),
        ] {
            for entry in entries.iter().filter(|e| selects(&e.paths(), path)) {
                records.push(format!("{label:<8} {}  {file}:{}", entry.title, entry.line));
            }
        }
        for (file, note) in &self.reach {
            if selects(&note.paths, path) {
                records.push(format!(
                    "reached  {} holds a rule this path can break  {file}:{}",
                    note.test, note.line
                ));
            }
        }
        records
    }
}

fn selects(globs: &[String], path: &str) -> bool {
    globs
        .iter()
        .any(|g| compile_glob(g).is_ok_and(|m| m.is_match(path)))
}

fn module_chain(holds: &dyn Fn(&str) -> bool, path: &str) -> Option<Vec<String>> {
    let (krate, below) = path.split_once("/src/")?;
    if !path.ends_with(".rs") {
        return None;
    }
    let src = format!("{krate}/src");
    let root = ["lib.rs", "main.rs"]
        .into_iter()
        .find(|r| holds(&format!("{src}/{r}")))?;
    let mut chain = vec![format!("{src}/{root}")];
    let mut dir = src;
    let parts: Vec<&str> = below.split('/').collect();
    let (file, dirs) = parts.split_last()?;
    for part in dirs {
        if holds(&format!("{dir}/{part}.rs")) {
            chain.push(format!("{part}.rs"));
        } else if holds(&format!("{dir}/{part}/mod.rs")) {
            chain.push(format!("{part}/mod.rs"));
        }
        dir = format!("{dir}/{part}");
    }
    let is_the_root = dirs.is_empty() && *file == root;
    let is_its_dir_module = *file == "mod.rs"
        && dirs
            .last()
            .is_some_and(|last| chain.last() == Some(&format!("{last}/mod.rs")));
    if !is_the_root && !is_its_dir_module {
        chain.push((*file).to_string());
    }
    Some(chain)
}

fn first_sentence(text: &str) -> String {
    let plain = text.split(" [").next().unwrap_or(text);
    match plain.find(". ") {
        Some(end) => plain.get(..=end).unwrap_or(plain).trim().to_string(),
        None => plain.trim().to_string(),
    }
}
