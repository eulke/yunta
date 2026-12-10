//! Rules enforced by `cargo xtask docs --check`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use regex::Regex;

use super::agents::{self, Docs, Tag, AGENT_DOCS, INDEX, MAP, RULE_SETS};
use super::repo::Repo;

/// Byte ceilings for `AGENTS.md` and each file under `.agents/` so they stay
/// concise living documents rather than logs.
const BUDGETS: [(&str, usize); 6] = [
    (MAP, 6144),
    (INDEX, 2048),
    (".agents/architecture.md", 6144),
    (".agents/choices.md", 6144),
    (".agents/open.md", 10240),
    (".agents/traps.md", 4096),
];

/// Maximum traps kept in `.agents/traps.md` before the oldest must earn a check.
const MOST_TRAPS: usize = 8;

/// Required living manual files at the repository root and under `docs/`.
const LIVING_MANUAL: [&str; 6] = [
    "README.md",
    "docs/index.md",
    "docs/concepts.md",
    "docs/roadmap.md",
    "SECURITY.md",
    "CONTRIBUTING.md",
];

const POINTED_ROOTS: [&str; 7] = [
    "crates/", "xtask/", "packs/", "docs/", ".github/", "scripts/", ".agents/",
];

pub(super) struct Reach {
    pub(super) line: usize,
    pub(super) test: String,
    pub(super) paths: Vec<String>,
}

pub(super) fn all(repo: &Repo, docs: &Docs) -> Result<Vec<String>, String> {
    let mut problems = tree(repo)?;
    problems.extend(living_manual(repo));
    problems.extend(budgets(docs));
    problems.extend(shapes(docs));
    problems.extend(pointers(repo, docs)?);
    problems.extend(rule_tags(repo, docs)?);
    problems.extend(index_alone(docs));
    problems.extend(crate_table(repo, docs)?);
    problems.extend(crate_maps(repo)?);
    problems.extend(reach_notes(repo)?);
    problems.extend(separation(repo)?);
    problems.extend(no_design_records(repo));
    Ok(problems)
}

fn living_manual(repo: &Repo) -> Vec<String> {
    LIVING_MANUAL
        .iter()
        .filter(|path| !repo.tracks(path))
        .map(|path| format!("{path}: required living manual document is missing"))
        .collect()
}

fn tree(repo: &Repo) -> Result<Vec<String>, String> {
    let mut problems = Vec::new();
    let indexed = repo.modes_under(".agents")?;
    let present: BTreeSet<&str> = repo
        .tracked()
        .iter()
        .map(String::as_str)
        .filter(|path| path.starts_with(".agents/") && !is_skills_root(path))
        .collect();
    for path in &present {
        if !AGENT_DOCS.contains(path) {
            problems.push(format!(
                "{path}: is not one of the five agent docs; fold it into its subject doc or move it out of `.agents/`"
            ));
        }
    }
    for (mode, path) in &indexed {
        if AGENT_DOCS.contains(&path.as_str()) && mode != "100644" {
            problems.push(format!(
                "{path}: is mode {mode}; an agent doc must be a regular file"
            ));
        }
    }
    for doc in AGENT_DOCS {
        if !present.contains(doc) {
            problems.push(format!(
                "{doc}: is missing; `.agents/` holds these five files"
            ));
        }
    }
    Ok(problems)
}

fn is_skills_root(path: &str) -> bool {
    let path = path.trim_end_matches('/');
    path == ".agents/skills" || path.starts_with(".agents/skills/")
}

fn budgets(docs: &Docs) -> Vec<String> {
    let mut problems: Vec<String> = BUDGETS
        .iter()
        .filter_map(|(path, most)| {
            let size = docs.text(path)?.len();
            (size > *most).then(|| {
                format!("{path}: {size} bytes, past its {most} byte budget; trim what code or tests already state")
            })
        })
        .collect();
    if let Some(traps) = docs.text(".agents/traps.md") {
        let count = agents::entries(traps).len();
        if count > MOST_TRAPS {
            problems.push(format!(
                ".agents/traps.md: {count} traps, past {MOST_TRAPS}; promote one to a check or remove stale entries"
            ));
        }
    }
    problems
}

fn shapes(docs: &Docs) -> Vec<String> {
    let shapes: [(&str, &[&str]); 2] = [
        (".agents/traps.md", &["Paths", "Wrong", "Right"]),
        (".agents/open.md", &["Paths"]),
    ];
    let mut problems = Vec::new();
    for (path, fields) in shapes {
        let Some(text) = docs.text(path) else {
            continue;
        };
        for entry in agents::entries(text) {
            for field in fields
                .iter()
                .filter(|field| !entry.fields.contains_key(**field))
            {
                problems.push(format!(
                    "{path}:{}: `{}` has no `{field}:` line; every entry here carries one",
                    entry.line, entry.title
                ));
            }
            if entry.fields.contains_key("Paths") && entry.paths().is_empty() {
                problems.push(format!(
                    "{path}:{}: `{}` has a `Paths:` line naming no path; write each as `<path>`",
                    entry.line, entry.title
                ));
            }
        }
    }
    problems
}

fn pointers(repo: &Repo, docs: &Docs) -> Result<Vec<String>, String> {
    let mut problems = Vec::new();
    for (path, text) in docs.each() {
        let selecting = selecting_spans(path, text);
        for (line, span) in agents::spans_by_line(text) {
            if span.contains(char::is_whitespace) {
                continue;
            }
            if selecting.contains(&span) {
                problems.extend(
                    selects_nothing(repo, &span).map(|why| format!("{path}:{line}: {why}")),
                );
                continue;
            }
            let pointed = POINTED_ROOTS.iter().any(|root| span.starts_with(root));
            if !pointed || is_skills_root(&span) {
                continue;
            }
            let found = match is_glob(&span) {
                true => repo.selected(&span).is_ok_and(|found| !found.is_empty()),
                false => repo.holds(&span),
            };
            if !found {
                problems.push(format!(
                    "{path}:{line}: `{span}` is in no tracked path; update or remove it"
                ));
            }
        }
    }
    Ok(problems)
}

fn selecting_spans(path: &str, text: &str) -> BTreeSet<String> {
    let mut selecting = BTreeSet::new();
    if path == ".agents/traps.md" || path == ".agents/open.md" {
        selecting.extend(agents::entries(text).iter().flat_map(agents::Entry::paths));
    }
    for (doc, sections) in RULE_SETS {
        if doc == path {
            selecting.extend(
                agents::rules(text, sections)
                    .into_iter()
                    .flat_map(|rule| rule.paths),
            );
        }
    }
    selecting
}

fn selects_nothing(repo: &Repo, span: &str) -> Option<String> {
    if is_glob(span) {
        return match repo.selected(span) {
            Err(why) => Some(why),
            Ok(found) => found
                .is_empty()
                .then(|| format!("`{span}` selects no tracked file")),
        };
    }
    match (repo.tracks(span), repo.holds(span)) {
        (true, _) => None,
        (false, true) => Some(format!(
            "`{span}` names a directory; write `{}/**` to select its files",
            span.trim_end_matches('/')
        )),
        (false, false) => Some(format!("`{span}` is in no tracked path")),
    }
}

fn is_glob(span: &str) -> bool {
    span.contains('*') || span.contains('?') || span.contains('[')
}

fn rule_tags(repo: &Repo, docs: &Docs) -> Result<Vec<String>, String> {
    let counters: BTreeSet<String> = repo
        .read("xtask/smells.baseline")?
        .lines()
        .filter_map(|line| line.split_whitespace().next().map(str::to_string))
        .collect();
    let mut problems = Vec::new();
    for (path, sections) in RULE_SETS {
        let Some(text) = docs.text(path) else {
            continue;
        };
        for rule in agents::rules(text, sections) {
            let at = format!("{path}:{}", rule.line);
            if rule.tags.is_empty() {
                problems.push(format!(
                    "{at}: rule has no tag; add `[test <crate>/<file>]`, `[smell <counter>]`, `[deps]`, or `[review]`"
                ));
            }
            if rule.paths_said && rule.paths.is_empty() {
                problems.push(format!("{at}: `Paths:` names no path"));
            }
            for tag in &rule.tags {
                problems.extend(
                    unresolved(repo, &counters, tag, rule.paths_said)
                        .map(|why| format!("{at}: {why}")),
                );
            }
        }
    }
    Ok(problems)
}

fn unresolved(
    repo: &Repo,
    counters: &BTreeSet<String>,
    tag: &Tag,
    has_paths: bool,
) -> Option<String> {
    match tag {
        Tag::Smell(name) => (!counters.contains(name))
            .then(|| format!("`[smell {name}]` names no counter in `xtask/smells.baseline`")),
        Tag::Deps => None,
        Tag::Review => (!has_paths).then(|| {
            "a `[review]` rule must carry a `Paths:` line so `--about` surfaces it".to_string()
        }),
        Tag::Malformed(written) => Some(format!(
            "`[{written}]` is malformed; write `[test <crate>/<file>]` or `[test <crate>/<file>::<test>]`"
        )),
        Tag::Test { krate, file, item } => {
            let files = test_file(repo, krate, file);
            if files.is_empty() {
                return Some(format!("`[test {krate}/{file}]` names no test file"));
            }
            let item = item.as_ref()?;
            let found = files.iter().any(|f| {
                repo.read_if_there(f)
                    .is_some_and(|text| defines_test(&text, item))
            });
            (!found).then(|| format!("`[test {krate}/{file}::{item}]` names no test in that file"))
        }
    }
}

fn test_file<'a>(repo: &'a Repo, krate: &str, file: &str) -> Vec<&'a str> {
    if file.contains('/') {
        return Vec::new();
    }
    let dir = match krate {
        "xtask" => "xtask".to_string(),
        _ => format!("crates/{krate}"),
    };
    let root_test = format!("{dir}/tests/{file}.rs");
    let nested_test = format!("{dir}/tests/{file}/");
    let src_mod = format!("{dir}/src/{file}.rs");
    if repo.tracks(&src_mod) {
        return vec![repo
            .tracked()
            .iter()
            .map(String::as_str)
            .find(|p| *p == src_mod)
            .unwrap_or("")];
    }
    if !repo.tracks(&root_test) && !repo.tracks(&format!("{nested_test}main.rs")) {
        return Vec::new();
    }
    repo.tracked()
        .iter()
        .map(String::as_str)
        .filter(|path| *path == root_test || path.starts_with(&nested_test))
        .collect()
}

fn defines_test(text: &str, item: &str) -> bool {
    let Ok(attr_re) = test_attribute() else {
        return false;
    };
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    lines.iter().enumerate().any(|(at, line)| {
        let declared = ["fn ", "async fn ", "pub fn ", "pub async fn "]
            .iter()
            .any(|opening| line.starts_with(&format!("{opening}{item}(")));
        declared
            && lines
                .iter()
                .take(at)
                .rev()
                .take_while(|l| l.starts_with("#[") || l.starts_with("//"))
                .any(|l| attr_re.is_match(l))
    })
}

fn test_attribute() -> Result<&'static Regex, String> {
    static TEST: OnceLock<Result<Regex, String>> = OnceLock::new();
    TEST.get_or_init(|| {
        Regex::new(r"^#\[(?:[a-z_]+::)*test(?:\(.*\))?\]$")
            .map_err(|e| format!("invalid test attr regex: {e}"))
    })
    .as_ref()
    .map_err(Clone::clone)
}

fn index_alone(docs: &Docs) -> Vec<String> {
    let Some(map) = docs.text(MAP) else {
        return Vec::new();
    };
    agents::spans_by_line(map)
        .into_iter()
        .filter(|(_, span)| span != INDEX && AGENT_DOCS.contains(&span.as_str()))
        .map(|(line, doc)| {
            format!("{MAP}:{line}: names `{doc}`; list individual agent docs only in `{INDEX}`")
        })
        .collect()
}

fn crate_table(repo: &Repo, docs: &Docs) -> Result<Vec<String>, String> {
    let Some(architecture) = docs.text(".agents/architecture.md") else {
        return Ok(Vec::new());
    };
    let members = members(repo)?;
    let mut problems = Vec::new();
    let mut rowed = BTreeSet::new();
    for (line, cells) in agents::table(architecture, "Crate") {
        let at = format!(".agents/architecture.md:{line}");
        let Some(name) = cells
            .first()
            .and_then(|cell| agents::spans(cell).into_iter().next())
        else {
            continue;
        };
        let Some(depends) = members.get(&name) else {
            problems.push(format!("{at}: `{name}` is not a workspace member"));
            continue;
        };
        rowed.insert(name.clone());
        let said: BTreeSet<String> = cells
            .get(2)
            .map(|cell| said_dependencies(cell))
            .unwrap_or_default();
        if &said != depends {
            problems.push(format!(
                "{at}: `{name}` depends on {}; update its row",
                listed(depends)
            ));
        }
    }
    for member in members.keys().filter(|m| !rowed.contains(*m)) {
        problems.push(format!(
            ".agents/architecture.md: crate table has no row for `{member}`"
        ));
    }
    Ok(problems)
}

fn members(repo: &Repo) -> Result<BTreeMap<String, BTreeSet<String>>, String> {
    let manifests: Vec<(String, String)> = repo
        .tracked()
        .iter()
        .filter(|path| {
            path.as_str() == "xtask/Cargo.toml"
                || (path.starts_with("crates/")
                    && path.ends_with("/Cargo.toml")
                    && path.matches('/').count() == 2)
        })
        .map(|path| Ok((package_name(&repo.read(path)?), repo.read(path)?)))
        .collect::<Result<_, String>>()?;
    let names: BTreeSet<String> = manifests.iter().map(|(n, _)| n.clone()).collect();
    Ok(manifests
        .iter()
        .map(|(name, text)| {
            let depends = dependency_keys(text)
                .into_iter()
                .filter(|key| names.contains(key))
                .collect();
            (name.clone(), depends)
        })
        .collect())
}

fn package_name(manifest: &str) -> String {
    manifest
        .lines()
        .find_map(|line| line.strip_prefix("name = "))
        .map(|name| name.trim().trim_matches('"').to_string())
        .unwrap_or_default()
}

fn dependency_keys(manifest: &str) -> Vec<String> {
    manifest
        .lines()
        .skip_while(|line| line.trim() != "[dependencies]")
        .skip(1)
        .take_while(|line| !line.trim_start().starts_with('['))
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(key, _)| key.trim().trim_end_matches(".workspace").to_string())
        .collect()
}

fn said_dependencies(cell: &str) -> BTreeSet<String> {
    if cell.contains("nothing") {
        return BTreeSet::new();
    }
    cell.split(',')
        .map(|name| name.trim().trim_matches('`'))
        .filter(|name| !name.is_empty())
        .map(|name| match name {
            "yunta" | "xtask" => name.to_string(),
            short => format!("yunta-{short}"),
        })
        .collect()
}

fn listed(names: &BTreeSet<String>) -> String {
    match names.is_empty() {
        true => "nothing in the workspace".to_string(),
        false => names
            .iter()
            .map(|n| format!("`{n}`"))
            .collect::<Vec<_>>()
            .join(", "),
    }
}

fn crate_maps(repo: &Repo) -> Result<Vec<String>, String> {
    let mut problems = Vec::new();
    for root in crate_roots(repo) {
        let text = repo.read(root)?;
        let map = module_doc(&text);
        for module in declared_modules(&text) {
            if !map.contains(&format!("`{module}`")) {
                problems.push(format!(
                    "{root}: crate map does not name `{module}`; describe it in `//!`"
                ));
            }
        }
    }
    Ok(problems)
}

fn crate_roots(repo: &Repo) -> Vec<&str> {
    let tracked = repo.tracked();
    tracked
        .iter()
        .map(String::as_str)
        .filter(|path| {
            let lib = path.ends_with("/src/lib.rs");
            let main = path.ends_with("/src/main.rs")
                && !tracked
                    .iter()
                    .any(|other| *other == path.replace("main.rs", "lib.rs"));
            let depth = if path.starts_with("xtask/") { 2 } else { 3 };
            (path.starts_with("crates/") || path.starts_with("xtask/"))
                && path.matches('/').count() == depth
                && (lib || main)
        })
        .collect()
}

fn module_doc(text: &str) -> String {
    text.lines()
        .map(str::trim_start)
        .take_while(|l| {
            l.is_empty() || l.starts_with("//!") || l.starts_with("#![") || l.starts_with("//")
        })
        .filter(|l| l.starts_with("//!"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn declared_modules(text: &str) -> Vec<String> {
    let mut modules = Vec::new();
    let mut after_test_cfg = false;
    for line in text.lines() {
        let declared = line
            .strip_prefix("pub mod ")
            .or_else(|| line.strip_prefix("pub(crate) mod "))
            .or_else(|| line.strip_prefix("mod "))
            .and_then(|rest| rest.strip_suffix(';'));
        if let (Some(name), false) = (declared, after_test_cfg) {
            modules.push(name.trim().to_string());
        }
        after_test_cfg = line.trim() == "#[cfg(test)]";
    }
    modules
}

pub(super) fn rust_files(repo: &Repo) -> Vec<&str> {
    repo.tracked()
        .iter()
        .map(String::as_str)
        .filter(|p| (p.starts_with("crates/") || p.starts_with("xtask/")) && p.ends_with(".rs"))
        .collect()
}

pub(super) fn reach(text: &str) -> Vec<Reach> {
    let mut out = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    for (at, line) in lines.iter().enumerate() {
        let Some(doc) = line.trim_start().strip_prefix("///") else {
            continue;
        };
        if let Some(rest) = doc.trim_start().strip_prefix("Reached by:") {
            let paths = agents::spans(rest);
            let test_name = lines
                .iter()
                .skip(at + 1)
                .take(10)
                .find_map(|l| {
                    let t = l.trim();
                    ["fn ", "async fn ", "pub fn ", "pub async fn "]
                        .iter()
                        .find_map(|p| t.strip_prefix(p))
                        .and_then(|r| r.split('(').next())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "test".to_string());
            out.push(Reach {
                line: at + 1,
                test: test_name,
                paths,
            });
        }
    }
    out
}

fn reach_notes(repo: &Repo) -> Result<Vec<String>, String> {
    let mut problems = Vec::new();
    for file in rust_files(repo) {
        let text = repo.read(file)?;
        for note in reach(&text) {
            if note.paths.is_empty() {
                problems.push(format!(
                    "{file}:{}: `Reached by:` names no paths",
                    note.line
                ));
            }
            for span in note.paths {
                if let Some(why) = selects_nothing(repo, &span) {
                    problems.push(format!("{file}:{}: {why}", note.line));
                }
            }
        }
    }
    Ok(problems)
}

fn separation(repo: &Repo) -> Result<Vec<String>, String> {
    let mut problems = Vec::new();
    for path in repo.tracked() {
        if path == "README.md" || (path.starts_with("docs/") && path.ends_with(".md")) {
            let text = repo.read(path)?;
            for (idx, line) in text.lines().enumerate() {
                if crate::smells::names_an_agent_doc(line) {
                    problems.push(format!(
                        "{path}:{}: user documentation must not reference internal agent docs",
                        idx + 1
                    ));
                }
            }
        }
    }
    Ok(problems)
}

fn no_design_records(repo: &Repo) -> Vec<String> {
    repo.tracked()
        .iter()
        .filter(|path| path.starts_with("docs/design/"))
        .map(|path| format!("{path}: design records do not belong under `docs/design/`"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn make_repo(name: &str, files: &[(&str, &str)]) -> Repo {
        let root = std::env::temp_dir().join(format!(
            "yunta-docs-chk-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        for (rel, body) in files {
            let full = root.join(rel);
            if let Some(p) = full.parent() {
                std::fs::create_dir_all(p).unwrap();
            }
            std::fs::write(&full, body).unwrap();
        }
        let run_git = |args: &[&str]| {
            let st = Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .status()
                .unwrap();
            assert!(st.success());
        };
        run_git(&["init", "-q"]);
        run_git(&["add", "."]);
        run_git(&[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@e",
            "commit",
            "-q",
            "-m",
            "init",
        ]);
        Repo::at(root).unwrap()
    }

    #[test]
    fn planted_missing_agent_doc_and_design_record_fail_check() {
        let repo = make_repo(
            "planted",
            &[
                (
                    "AGENTS.md",
                    "# Map\nSee `.agents/traps.md`.\n## Rules\n- Untagged rule.\n",
                ),
                (".agents/README.md", "# Index\n"),
                (
                    ".agents/architecture.md",
                    "# Arch\n| Crate | Owns | Depends on |\n|---|---|---|\n",
                ),
                (".agents/choices.md", "# Choices\n"),
                (".agents/open.md", "# Open\n"),
                ("docs/design/old.md", "# Old\n"),
                ("xtask/smells.baseline", "doc_reference 0\n"),
            ],
        );
        let docs = Docs::read(&repo).unwrap();
        let problems = all(&repo, &docs).unwrap();
        assert!(problems
            .iter()
            .any(|p| p.contains(".agents/traps.md: is missing")));
        assert!(problems.iter().any(|p| p.contains("docs/design/old.md")));
        assert!(problems.iter().any(|p| p.contains("rule has no tag")));
        assert!(problems
            .iter()
            .any(|p| p.contains("list individual agent docs only")));
    }
}
