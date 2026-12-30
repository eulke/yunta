//! What a screen writes by hand although one place says it for all of them: how a state looks and
//! reads, which is the `Mark` that its `marks!` table gives it, and the noun after a number, which
//! is `counted`. Two places that say the same thing end up saying it differently.
//!
//! A choice by state that belongs where it is has its reason on the line above it, such as
//! `// by hand: what a person can do next`. So has the one table with which a screen paints a mark,
//! and a noun of ours that is a verb where it is: `{step} checks every file`.
//!
//! The Rust side reads the source as syntax, so a state is found by whatever name a `use` gives it.
//! What a name comes to through a constant, a type alias or a function is not followed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use proc_macro2::{Delimiter, Literal, TokenStream, TokenTree};
use regex::Regex;
use syn::parse::{Parse, ParseStream};
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{
    BinOp, Block, Expr, ExprIf, ExprMatch, ImplItemFn, ItemEnum, ItemFn, ItemImpl, ItemMacro,
    ItemMod, ItemUse, Lit, Pat, Path as SynPath, Stmt, Token, Type, UseTree,
};

use super::corpus::{walk_files, Corpus};
use super::read_corpus;
use super::shape::is_cfg_test;

/// The sources that a person reads the words of. Elsewhere a state has names that no screen shows,
/// such as the ones of a column or of another program.
const READ_BY_A_PERSON: &[&str] = &[
    "crates/bridge-",
    "crates/cli/",
    "crates/desktop/",
    "crates/domain/src/outline",
    "crates/engine/src/side_chat",
    "crates/engine/src/thread",
    "crates/mcp/",
    "crates/render/",
    "crates/tui/",
];

/// Sample data to look at a screen with.
const SAMPLES: &str = "crates/desktop/src/preview";

/// The types that paint. One that names a mark for a state is a second table of its set.
const PAINTS: &[&str] = &["Icon", "IconKind", "LineTone", "Mark", "Tone"];

/// The sets whose values say what is asked. The web has only their words, which it also uses for the
/// kinds of a step.
const ASKED: &[&str] = &["Asks", "DecisionKind"];

/// Goes on the line above a choice that belongs where it is.
const REASON: &str = "by hand:";

/// The words that a state reads in, at most: `waiting for an approver`. More of them say something
/// else about it.
const LONGEST_WORD_OF_A_STATE: usize = 4;

/// Where each of the two is, as `path:line`.
#[derive(Default)]
pub(super) struct ByHand {
    pub(super) states: Vec<String>,
    pub(super) plurals: Vec<String>,
}

impl ByHand {
    pub(super) fn of(root: &Path, corpus: &Corpus) -> Result<Self, String> {
        let sets = Sets::of(corpus)?;
        let mut all = Self::default();
        for (path, text) in &corpus.prod {
            let shown = shown(root, path);
            let place = |line: usize| format!("{shown}:{line}");
            all.plurals
                .extend(plurals_in_rust(text)?.into_iter().map(place));
            let is_read = READ_BY_A_PERSON.iter().any(|part| shown.starts_with(part));
            if is_read && !shown.starts_with(SAMPLES) {
                all.states
                    .extend(states_in_rust(&sets, text)?.into_iter().map(place));
            }
        }
        let shapes = web_shapes(&sets)?;
        for path in web_sources(root) {
            let (shown, text) = (shown(root, &path), read_corpus(&path)?);
            let place = |line: usize| format!("{shown}:{line}");
            all.plurals
                .extend(plurals_in_the_web(&text).into_iter().map(place));
            all.states
                .extend(states_in_the_web(&shapes, &text).into_iter().map(place));
        }
        Ok(all)
    }
}

fn shown(root: &Path, path: &Path) -> String {
    let inside = path.strip_prefix(root).unwrap_or(path);
    inside.to_string_lossy().replace('\\', "/")
}

/// Whether the line above `line`, counted from 1, says why the choice belongs there.
fn has_a_reason(lines: &[&str], line: usize) -> bool {
    let above = line.checked_sub(2).and_then(|above| lines.get(above));
    above.is_some_and(|above| above.contains(REASON))
}

/// Every set of states, with its values: the ones that a `marks!` table gives a mark to, and the
/// marks.
struct Sets(BTreeMap<String, BTreeSet<String>>);

impl<'ast> Visit<'ast> for Sets {
    fn visit_item_macro(&mut self, node: &'ast ItemMacro) {
        if names_last(&node.mac.path, "marks") {
            self.0.extend(sets_in(node.mac.tokens.clone()));
        }
    }

    fn visit_item_enum(&mut self, node: &'ast ItemEnum) {
        if node.ident == "Mark" {
            let marks = node.variants.iter().map(|mark| mark.ident.to_string());
            self.0.insert("Mark".to_owned(), marks.collect());
        }
    }
}

impl Sets {
    fn of(corpus: &Corpus) -> Result<Self, String> {
        let mut sets = Self(BTreeMap::new());
        for (_, text) in &corpus.prod {
            if text.contains("marks! {") {
                sets.visit_file(&parsed(text)?);
            }
        }
        match sets.0.len() {
            0 | 1 => Err("no `marks!` table found: `by_hand` looks in the wrong place".to_owned()),
            _ => Ok(sets),
        }
    }

    fn has(&self, set: &str, value: &str) -> bool {
        self.0.get(set).is_some_and(|values| values.contains(value))
    }

    /// The values as the wire writes them, which is how the web names them.
    fn on_the_wire(&self) -> BTreeSet<String> {
        let states = self
            .0
            .iter()
            .filter(|(set, _)| !ASKED.contains(&set.as_str()));
        states
            .flat_map(|(_, values)| values)
            .map(|value| snake(value))
            .collect()
    }
}

/// The sets of one `marks!` table, each with its values.
fn sets_in(table: TokenStream) -> Vec<(String, BTreeSet<String>)> {
    let mut sets = Vec::new();
    let (mut set, mut waits, mut after_its_name) = (None, None, false);
    for tree in table {
        match tree {
            TokenTree::Ident(ident) if after_its_name => waits = Some(ident.to_string()),
            TokenTree::Ident(ident) => set = Some(ident.to_string()),
            TokenTree::Punct(punct) if punct.as_char() == ',' => after_its_name = true,
            TokenTree::Group(rows) if rows.delimiter() == Delimiter::Brace => {
                let mut values = values_in(rows.stream());
                values.extend(waits.take());
                sets.extend(set.take().map(|set| (set, values)));
                after_its_name = false;
            }
            _ => {}
        }
    }
    sets
}

/// What stands before each `=>`.
fn values_in(rows: TokenStream) -> BTreeSet<String> {
    let trees: Vec<TokenTree> = rows.into_iter().collect();
    let values = trees.windows(2).filter_map(|pair| match pair {
        [TokenTree::Ident(value), TokenTree::Punct(arrow)] if arrow.as_char() == '=' => {
            Some(value.to_string())
        }
        _ => None,
    });
    values.collect()
}

/// `NeedsYou` as `needs_you`.
fn snake(value: &str) -> String {
    let mut wire = String::new();
    for letter in value.chars() {
        if letter.is_uppercase() && !wire.is_empty() {
            wire.push('_');
        }
        wire.extend(letter.to_lowercase());
    }
    wire
}

fn parsed(source: &str) -> Result<syn::File, String> {
    syn::parse_file(source).map_err(|error| format!("cannot parse a source as Rust: {error}"))
}

fn names_last(path: &SynPath, name: &str) -> bool {
    path.segments.last().is_some_and(|last| last.ident == name)
}

/// The lines of `source` where a `match` or an `if` over a state picks a word, a tone or a sign.
fn states_in_rust(sets: &Sets, source: &str) -> Result<Vec<usize>, String> {
    let lines: Vec<&str> = source.lines().collect();
    let file = parsed(source)?;
    let mut names = Names {
        sets,
        values: BTreeSet::new(),
        renamed: BTreeMap::new(),
    };
    // Twice, because an item can use a name that another one below it gives.
    names.visit_file(&file);
    names.visit_file(&file);
    let mut choices = Choices {
        sets,
        names,
        wire: sets.on_the_wire(),
        implemented: None,
        found: Vec::new(),
    };
    choices.visit_file(&file);
    let found = choices.found.into_iter();
    Ok(found.filter(|line| !has_a_reason(&lines, *line)).collect())
}

/// The names that the `use` items of a file give to states, wherever in it they are.
struct Names<'a> {
    sets: &'a Sets,
    /// Of values by themselves: `Works`, from `RunStatus::Running as Works`.
    values: BTreeSet<String>,
    /// Of sets that have another one: `Visit`, from `VisitState as Visit`.
    renamed: BTreeMap<String, String>,
}

impl Names<'_> {
    /// `around` is what goes right before `tree` in its path.
    fn read(&mut self, around: &str, tree: &UseTree) {
        match tree {
            UseTree::Path(path) => self.read(&path.ident.to_string(), &path.tree),
            UseTree::Group(group) => {
                for tree in &group.items {
                    self.read(around, tree);
                }
            }
            UseTree::Glob(_) => {
                let all = self.sets.0.get(self.set(around)).into_iter().flatten();
                self.values.extend(all.cloned());
            }
            UseTree::Name(name) => self.name(around, &name.ident.to_string(), None),
            UseTree::Rename(name) => {
                let other = name.rename.to_string();
                self.name(around, &name.ident.to_string(), Some(other));
            }
        }
    }

    fn name(&mut self, around: &str, name: &str, other: Option<String>) {
        if self.sets.has(self.set(around), name) {
            self.values.insert(other.unwrap_or_else(|| name.to_owned()));
            return;
        }
        // `self` in a group is what the group is of.
        let set = self.set(if name == "self" { around } else { name });
        let set = set.to_owned();
        if let Some(other) = other.filter(|_| self.sets.0.contains_key(&set)) {
            self.renamed.insert(other, set);
        }
    }

    /// What the set that the file calls `name` is called where it is declared.
    fn set<'n>(&'n self, name: &'n str) -> &'n str {
        self.renamed.get(name).map_or(name, String::as_str)
    }
}

impl<'ast> Visit<'ast> for Names<'_> {
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if !is_cfg_test(&node.attrs) {
            visit::visit_item_mod(self, node);
        }
    }

    fn visit_item_use(&mut self, node: &'ast ItemUse) {
        self.read("", &node.tree);
    }
}

/// What `matches!` asks, without the value it asks it of.
struct Matched {
    pattern: Pat,
    guard: Option<Expr>,
}

impl Parse for Matched {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let _: Expr = input.parse()?;
        let _: Token![,] = input.parse()?;
        let pattern = Pat::parse_multi_with_leading_vert(input)?;
        let guard: Option<Token![if]> = input.parse()?;
        let guard = guard.map(|_| input.parse()).transpose()?;
        let _: Option<Token![,]> = input.parse()?;
        Ok(Self { pattern, guard })
    }
}

struct Choices<'a> {
    sets: &'a Sets,
    names: Names<'a>,
    wire: BTreeSet<String>,
    /// The type of the `impl` around, which `Self` names there.
    implemented: Option<String>,
    found: Vec<usize>,
}

impl Choices<'_> {
    fn is_a_state(&self, path: &SynPath) -> bool {
        let mut names = path
            .segments
            .iter()
            .rev()
            .map(|part| part.ident.to_string());
        let Some(value) = names.next() else {
            return false;
        };
        let Some(set) = names.next() else {
            return self.names.values.contains(&value);
        };
        let set = match (set.as_str(), &self.implemented) {
            ("Self", Some(set)) => set,
            _ => self.names.set(&set),
        };
        self.sets.has(set, &value)
    }

    fn pattern_is_a_state(&self, pattern: &Pat) -> bool {
        let is_one = |part: &Pat| self.pattern_is_a_state(part);
        match pattern {
            Pat::Or(or) => or.cases.iter().any(is_one),
            Pat::Paren(inner) => is_one(&inner.pat),
            Pat::Reference(inner) => is_one(&inner.pat),
            Pat::Tuple(parts) => parts.elems.iter().any(is_one),
            // A value by itself reads as a name for whatever comes.
            Pat::Ident(name) => {
                self.names.values.contains(&name.ident.to_string())
                    || name.subpat.as_ref().is_some_and(|(_, inner)| is_one(inner))
            }
            Pat::Path(path) => self.is_a_state(&path.path),
            Pat::Struct(value) => self.is_a_state(&value.path),
            Pat::TupleStruct(value) => {
                self.is_a_state(&value.path) || value.elems.iter().any(is_one)
            }
            Pat::Lit(literal) => {
                matches!(&literal.lit, Lit::Str(word) if self.wire.contains(&word.value()))
            }
            _ => false,
        }
    }

    fn asks_for_a_state(&self, condition: &Expr) -> bool {
        match condition {
            Expr::Let(binding) => self.pattern_is_a_state(&binding.pat),
            Expr::Paren(inner) => self.asks_for_a_state(&inner.expr),
            Expr::Unary(inner) => self.asks_for_a_state(&inner.expr),
            Expr::Binary(both) => match both.op {
                BinOp::And(_) | BinOp::Or(_) => {
                    self.asks_for_a_state(&both.left) || self.asks_for_a_state(&both.right)
                }
                BinOp::Eq(_) | BinOp::Ne(_) => {
                    self.value_is_a_state(&both.left) || self.value_is_a_state(&both.right)
                }
                _ => false,
            },
            Expr::Macro(asked) if names_last(&asked.mac.path, "matches") => {
                let asked: syn::Result<Matched> = asked.mac.parse_body();
                asked.is_ok_and(|asked| {
                    let guard = asked.guard.as_ref();
                    self.pattern_is_a_state(&asked.pattern)
                        || guard.is_some_and(|guard| self.asks_for_a_state(guard))
                })
            }
            _ => false,
        }
    }

    fn value_is_a_state(&self, value: &Expr) -> bool {
        match value {
            Expr::Path(path) => self.is_a_state(&path.path),
            Expr::Struct(value) => self.is_a_state(&value.path),
            Expr::Call(call) => call.args.iter().any(|part| self.value_is_a_state(part)),
            Expr::Reference(inner) => self.value_is_a_state(&inner.expr),
            _ => false,
        }
    }
}

impl<'ast> Visit<'ast> for Choices<'_> {
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if !is_cfg_test(&node.attrs) {
            visit::visit_item_mod(self, node);
        }
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        if !is_cfg_test(&node.attrs) {
            visit::visit_item_fn(self, node);
        }
    }

    fn visit_impl_item_fn(&mut self, node: &'ast ImplItemFn) {
        if !is_cfg_test(&node.attrs) {
            visit::visit_impl_item_fn(self, node);
        }
    }

    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        let implemented = match node.self_ty.as_ref() {
            Type::Path(named) => named
                .path
                .segments
                .last()
                .map(|last| last.ident.to_string()),
            _ => None,
        };
        let around = std::mem::replace(&mut self.implemented, implemented);
        visit::visit_item_impl(self, node);
        self.implemented = around;
    }

    fn visit_expr_match(&mut self, node: &'ast ExprMatch) {
        let mut arms = node.arms.iter();
        if arms.any(|arm| self.pattern_is_a_state(&arm.pat) && paints(&arm.body)) {
            self.found.push(node.span().start().line);
        }
        visit::visit_expr_match(self, node);
    }

    fn visit_expr_if(&mut self, node: &'ast ExprIf) {
        let otherwise = node.else_branch.as_ref().map(|(_, branch)| branch);
        let paints = block_paints(&node.then_branch) || otherwise.is_some_and(|it| paints(it));
        if paints && self.asks_for_a_state(&node.cond) {
            self.found.push(node.span().start().line);
        }
        visit::visit_expr_if(self, node);
    }
}

/// The one function that writes a number with its noun, so its two nouns are neither a plural by hand
/// nor the word of a state.
const COUNTED: &str = "counted";

/// Whether what `value` comes to has the word of a state or something that paints in it. A choice
/// inside it is looked at by itself.
fn paints(value: &Expr) -> bool {
    match value {
        Expr::Lit(literal) => {
            matches!(&literal.lit, Lit::Str(words) if reads_as_a_state(&words.value()))
        }
        Expr::Path(path) => is_paint(&path.path),
        Expr::Struct(made) => made.fields.iter().any(|field| paints(&field.expr)),
        Expr::Block(inner) => block_paints(&inner.block),
        Expr::Paren(inner) => paints(&inner.expr),
        Expr::Reference(inner) => paints(&inner.expr),
        Expr::Tuple(parts) => parts.elems.iter().any(paints),
        Expr::Array(parts) => parts.elems.iter().any(paints),
        Expr::Call(call) => match call.func.as_ref() {
            Expr::Path(path) if names_last(&path.path, COUNTED) => false,
            called => paints(called) || call.args.iter().any(paints),
        },
        Expr::MethodCall(call) => paints(&call.receiver) || call.args.iter().any(paints),
        Expr::Macro(written) => tokens_paint(&written.mac.tokens),
        _ => false,
    }
}

fn block_paints(block: &Block) -> bool {
    matches!(block.stmts.last(), Some(Stmt::Expr(value, None)) if paints(value))
}

fn is_paint(path: &SynPath) -> bool {
    let mut names = path.segments.iter().rev().skip(1);
    names
        .next()
        .is_some_and(|name| PAINTS.iter().any(|paint| name.ident == paint))
}

fn tokens_paint(tokens: &TokenStream) -> bool {
    let mut is_counted = false;
    tokens.clone().into_iter().any(|tree| {
        let before = std::mem::replace(
            &mut is_counted,
            matches!(&tree, TokenTree::Ident(name) if name == COUNTED),
        );
        match tree {
            TokenTree::Literal(words) => {
                text_of(&words).is_some_and(|words| reads_as_a_state(&words))
            }
            TokenTree::Group(inner) => !before && tokens_paint(&inner.stream()),
            TokenTree::Ident(name) => PAINTS.iter().any(|paint| name == paint),
            TokenTree::Punct(_) => false,
        }
    })
}

/// The text of a string as its author wrote it. Absent for a number or a character.
fn text_of(literal: &Literal) -> Option<String> {
    let written = literal.to_string();
    let (start, end) = (written.find('"')?, written.rfind('"')?);
    written.get(start + 1..end).map(str::to_owned)
}

/// Whether `words`, without what a value fills in, read as a state does: a few of them that end no
/// sentence, or a sign.
fn reads_as_a_state(words: &str) -> bool {
    static VALUE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\$?\{[^{}]*\}").ok());
    let said = match VALUE.as_ref() {
        Some(value) => value.replace_all(words, " "),
        None => words.into(),
    };
    let said = said.trim();
    if said.ends_with(['.', '?', '…']) {
        return false;
    }
    let count = said
        .split(|letter: char| !letter.is_alphanumeric() && letter != '\'')
        .filter(|word| word.chars().any(char::is_alphabetic))
        .count();
    (1..=LONGEST_WORD_OF_A_STATE).contains(&count) || said.contains(['✕', '✓', '●', '■', '‖', '◆'])
}

/// A row of a table or of a `switch`, which stand under a line that opens them, or a comparison.
enum WebShape {
    Row(Regex),
    Comparison(Regex),
}

fn web_shapes(sets: &Sets) -> Result<Vec<WebShape>, String> {
    let state = sets.on_the_wire().into_iter().collect::<Vec<_>>().join("|");
    let seen = r#"(?:"[^"]*"|`[^`]*`|<[A-Z]\w+|[A-Z][a-z]\w*[,\])])"#;
    let regex = |shape: String| {
        Regex::new(&shape).map_err(|error| format!("invalid shape of a choice: {error}"))
    };
    Ok(vec![
        WebShape::Row(regex(format!(
            r#"(?m)^[ \t]*"?(?:{state})"?:\s*\{{?\s*\[?\s*(?:\w+:\s*)?({seen})"#
        ))?),
        WebShape::Row(regex(format!(
            r#"(?m)^[ \t]*case "(?:{state})":\s*(?:case "\w+":\s*)*return ({seen})"#
        ))?),
        WebShape::Comparison(regex(format!(
            r#"[!=]== "(?:{state})"[^?;:\n]{{0,80}}\?\s*({seen})"#
        ))?),
        WebShape::Comparison(regex(format!(
            r#"[!=]== "(?:{state})"[^?;\n]{{0,80}}(?:&& |\) return )({seen})"#
        ))?),
    ])
}

/// The lines of `source` that pick a word, a tone or a sign by a state: the one that opens a table or
/// a `switch`, or the one of a comparison.
fn states_in_the_web(shapes: &[WebShape], source: &str) -> Vec<usize> {
    let lines: Vec<&str> = source.lines().collect();
    let mut found = BTreeSet::new();
    for shape in shapes {
        let (WebShape::Row(regex) | WebShape::Comparison(regex)) = shape;
        for choice in regex.captures_iter(source) {
            let (Some(all), Some(seen)) = (choice.get(0), choice.get(1)) else {
                continue;
            };
            let words = seen.as_str().trim_matches(['"', '`']);
            if seen.as_str().starts_with(['"', '`']) && !reads_as_a_state(words) {
                continue;
            }
            let before = source.get(..all.start()).unwrap_or_default();
            let at = before.matches('\n').count();
            found.extend(match shape {
                WebShape::Row(_) => opens(&lines, at).map(|opening| opening + 1),
                WebShape::Comparison(_) => Some(at + 1),
            });
        }
    }
    let found = found.into_iter();
    found.filter(|line| !has_a_reason(&lines, *line)).collect()
}

/// The line that opens what the one at `row` is in: the nearest above it that is less deep. Absent
/// for the parameters of a function, which name a type and pick nothing.
fn opens(lines: &[&str], row: usize) -> Option<usize> {
    let depth = |line: &str| line.len() - line.trim_start().len();
    let of_the_row = depth(lines.get(row)?);
    let above = lines.iter().take(row).enumerate().rev();
    let mut above = above.filter(|(_, line)| !line.trim().is_empty());
    let (at, opening) = above.find(|(_, line)| depth(line) < of_the_row)?;
    (!opening.ends_with('(')).then_some(at)
}

/// Every source of the web that ships and that no generator writes.
fn web_sources(root: &Path) -> Vec<PathBuf> {
    walk_files(&root.join("web/src"), |path| {
        let shown = path.to_string_lossy().replace('\\', "/");
        let is_source = shown.ends_with(".ts") || shown.ends_with(".tsx");
        let is_other = [".test.", ".spec.", "/testing/", "/generated.ts"];
        is_source && !is_other.iter().any(|part| shown.contains(part))
    })
}

/// What a person counts here. A unit is none of it: `tokens`, `days`.
const NOUNS: &str = "agents|automations|cases|changes|checks|choices|commits|criteria|decisions|deliveries|docs|entries|events|faults|fields|files|findings|gaps|grants|groups|guards|indexes|initiatives|issues|items|lines|matches|members|messages|models|nodes|notes|ops|options|people|places|projects|prompts|proposals|providers|questions|reports|repositories|requests|results|risks|rounds|routes|rows|agent_profiles|runs|samples|sessions|signals|skills|stages|steps|tasks|teams|tools|visits|workflows|workspaces";

/// A value and a plural after it, with at most one word between them. A value named by a constant is
/// the same every time, so its author sees which noun goes with it. After `the` comes a name:
/// `the build workflows`.
static PLURAL: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(the )?\{{([^{{}}]*)\}} (?:([a-z]+) )?({NOUNS})\b"
    ))
    .ok()
});

/// What goes between a value and a noun that it does not count: `{ id } of runs`.
const NOT_COUNTED: &[&str] = &["as", "for", "from", "if", "in", "of"];

/// Nouns of ours that are verbs too: `{step} runs {model}`, `{file} matches {other}`.
const VERBS: &[&str] = &["matches", "runs"];

/// What comes after `runs` where it is a verb: `{name} runs on {provider}`.
const AFTER_A_VERB: &[&str] = &[
    "again", "as", "by", "it", "no", "on", "the", "through", "with",
];

/// Where each plural noun of `text` that follows a value begins.
fn plurals(text: &str) -> Vec<usize> {
    let Some(plural) = PLURAL.as_ref() else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for place in plural.captures_iter(text) {
        let Some(noun) = place.get(4) else {
            continue;
        };
        let part = |at: usize| place.get(at).map_or("", |part| part.as_str());
        let after = text.get(noun.end()..).unwrap_or_default();
        let next = after.trim_start();
        let next_word = next.split(|letter: char| !letter.is_alphanumeric()).next();
        let is_a_constant =
            part(2).contains(char::is_uppercase) && part(2) == part(2).to_uppercase();
        let is_a_name = !part(1).is_empty() || NOT_COUNTED.contains(&part(3));
        // `rows={rows}` and `items-center` in the web, `{limit} requests/min`.
        let is_no_noun = after.starts_with(['=', '-', '/']);
        let is_a_verb = VERBS.contains(&noun.as_str())
            && (next.starts_with(['{', '$'])
                || next_word.is_some_and(|it| AFTER_A_VERB.contains(&it)));
        // Two nouns in a row are a verb and what it is done to: `{step} changes files`.
        let is_a_noun = |word: &str| NOUNS.split('|').any(|noun| noun == word);
        let is_a_verb = is_a_verb || is_a_noun(part(3)) || next_word.is_some_and(is_a_noun);
        if !(is_a_constant || is_a_name || is_no_noun || is_a_verb) {
            found.push(noun.start());
        }
    }
    found
}

/// The lines of `source` with a plural written after a value inside a string.
fn plurals_in_rust(source: &str) -> Result<Vec<usize>, String> {
    fn look(tokens: TokenStream, found: &mut Vec<usize>) {
        let mut skips_next_group = false;
        for tree in tokens {
            match &tree {
                TokenTree::Literal(literal) => {
                    let text = literal.to_string();
                    let first = literal.span().start().line;
                    let lines = plurals(&text)
                        .into_iter()
                        .map(|at| first + text.get(..at).unwrap_or_default().matches('\n').count());
                    found.extend(lines);
                }
                TokenTree::Group(inner) if !skips_next_group => look(inner.stream(), found),
                _ => {}
            }
            // A comment that documents an item reaches here as an attribute.
            skips_next_group = match &tree {
                TokenTree::Punct(punct) if punct.as_char() == '!' => skips_next_group,
                TokenTree::Punct(punct) => punct.as_char() == '#',
                TokenTree::Ident(name) => name == COUNTED,
                _ => false,
            };
        }
    }
    let tokens: TokenStream = source
        .parse()
        .map_err(|error| format!("cannot read a source as Rust: {error}"))?;
    let mut found = Vec::new();
    look(tokens, &mut found);
    let lines: Vec<&str> = source.lines().collect();
    found.retain(|line| !has_a_reason(&lines, *line));
    Ok(found)
}

/// The lines of `source` with a plural written after a value, in a string or between two tags.
fn plurals_in_the_web(source: &str) -> Vec<usize> {
    let lines: Vec<&str> = source.lines().collect();
    let by_hand = lines.iter().enumerate().filter(|(_, line)| {
        let is_comment = line.trim_start().starts_with(['/', '*']);
        !is_comment && !plurals(line).is_empty()
    });
    let by_hand = by_hand.map(|(at, _)| at + 1);
    by_hand
        .filter(|line| !has_a_reason(&lines, *line))
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::super::corpus::scratch_tree;
    use super::*;

    const TABLE: &str = "marks! {
    crate::event::RunStatus {
        Running => Running,
        Finished => Done as \"finished\",
    }
    crate::thread::VisitState, asks in Waiting {
        Failed => Failed,
    }
    crate::event::DecisionKind {
        Gate => NeedsYou,
    }
}
pub enum Mark { Failed, NeedsYou }
";

    fn found(files: &[(&str, &str)]) -> ByHand {
        let mut all = vec![("crates/domain/src/mark.rs", TABLE)];
        all.extend(files);
        let tree = scratch_tree("by-hand", &all);
        ByHand::of(tree.path(), &Corpus::of(tree.path()).unwrap()).unwrap()
    }

    fn in_a_screen(source: &str) -> Vec<String> {
        found(&[("crates/tui/src/view.rs", source)]).states
    }

    #[test]
    fn a_screen_that_words_or_paints_a_state_by_itself_is_found() {
        let source = "\
fn word(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Running => \"in progress\",
        _ => \"\",
    }
}
fn tone(state: &VisitState) -> Tone {
    if matches!(state, VisitState::Waiting { .. }) { Tone::Warning } else { Tone::Muted }
}
impl RunStatus {
    fn icon(self) -> IconKind {
        match self {
            Self::Running | Self::Finished => IconKind::Play,
        }
    }
}
fn of_the_wire(status: &str) -> String {
    match status {
        \"finished\" => format!(\"{status} ✓\"),
        other => other.to_owned(),
    }
}
fn again(mark: Mark) -> Tone {
    match mark {
        Mark::Failed => Tone::Danger,
        Mark::NeedsYou => Tone::Warning,
    }
}
";
        let lines = [2, 8, 12, 18, 24].map(|line| format!("crates/tui/src/view.rs:{line}"));
        assert_eq!(in_a_screen(source), lines);
    }

    #[test]
    fn a_state_is_the_same_by_the_name_a_use_gives_it() {
        let source = "\
use yunta_domain::event::RunStatus::{self, Finished, Running as Works};
use yunta_domain::mark::Mark::*;
use yunta_domain::thread::VisitState as Visit;
fn word(status: RunStatus) -> &'static str {
    match status {
        Works => \"in progress\",
        Finished => \"over\",
    }
}
fn tone(mark: Mark) -> Tone {
    if matches!(mark, Failed | NeedsYou if is_shown(mark)) { Tone::Warning } else { Tone::Muted }
}
fn went(state: Visit) -> &'static str {
    if state == Visit::Failed { \"went wrong\" } else { \"\" }
}
fn first(name: Name) -> &'static str {
    match name {
        Name::Finished => \"Done\",
        other => \"Else\",
    }
}
";
        let lines = [5, 11, 14].map(|line| format!("crates/tui/src/view.rs:{line}"));
        assert_eq!(in_a_screen(source), lines);
    }

    /// The order of the items says nothing: a name can be of one that comes after it.
    #[test]
    fn a_name_given_to_the_name_of_a_state_is_of_that_state() {
        let source = "\
use Visit::{self as Went, Failed as Broke};
use yunta_domain::thread::VisitState as Visit;
fn word(state: Visit) -> &'static str {
    if matches!(state, Broke) { \"went wrong\" } else { \"\" }
}
fn tone(state: Went) -> Tone {
    if state == Went::Failed { Tone::Danger } else { Tone::Muted }
}
";
        let lines = [4, 7].map(|line| format!("crates/tui/src/view.rs:{line}"));
        assert_eq!(in_a_screen(source), lines);
    }

    #[test]
    fn a_sentence_a_reason_and_another_crate_are_no_state_painted_by_hand() {
        let asked = "fn what(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Running => \"Its agent is starting.\",
        RunStatus::Finished => \"Ask for another run of the same workflow\",
    }
}
fn next(status: RunStatus) -> &'static str {
    // by hand: what a person can do next
    match status {
        RunStatus::Running => \"Stop\",
        RunStatus::Finished => \"Close\",
    }
}
fn told(status: RunStatus) -> String {
    match status {
        RunStatus::Running => format!(\"{} so far.\", counted(3, \"check\", \"checks\")),
        RunStatus::Finished => status.word().to_owned(),
    }
}
";
        assert_eq!(in_a_screen(asked), Vec::<String>::new());
        let column = "fn column(status: RunStatus) -> &'static str {
    match status { RunStatus::Running => \"running\", RunStatus::Finished => \"finished\" }
}
";
        let elsewhere = found(&[("crates/store/src/rows.rs", column)]);
        assert_eq!(elsewhere.states, Vec::<String>::new());
    }

    #[test]
    fn the_web_answers_for_its_tables_its_switches_and_its_comparisons() {
        let source = "\
const WORDS: Record<RunStatus, string> = {
  running: \"Running\",
  finished: \"Finished\",
};
// by hand: the drawing of each mark
const DRAWINGS = {
  failed: Cross,
  needs_you: Question,
};
export function tone(status: string) {
  switch (status) {
    case \"finished\":
      return \"success\";
  }
}
const icon = run.status === \"running\" ? <Play /> : null;
const kinds = {
  gate: \"Decision\",
};
function read(
  waiting: Asking,
) {}
if (state === \"failed\") return \"Nobody could compare it with the record.\";
";
        let web = found(&[("web/src/components/Row.tsx", source)]);
        let lines = [1, 11, 16].map(|line| format!("web/src/components/Row.tsx:{line}"));
        assert_eq!(web.states, lines);
        let tested = found(&[("web/src/components/Row.test.tsx", source)]);
        assert_eq!(tested.states, Vec::<String>::new());
    }

    #[test]
    fn a_plural_after_a_value_is_found_in_strings_and_between_tags() {
        let rust = "\
/// Says `{n} runs`.
fn says(n: usize) -> String {
    let one = format!(\"{n} runs\");
    let two = format!(
        \"{} more
{} files\", n, n);
    counted(n, &format!(\"{of} run\"), &format!(\"{of} runs\"))
}
";
        let web = "\
const count = `${n} queued items`;
<p>{runs.length} runs · {days} days</p>
<Rows rows={rows} of={it} />
for (const { id } of runs) {}
";
        let all = found(&[
            ("crates/store/src/says.rs", rust),
            ("web/src/lib/says.tsx", web),
        ]);
        assert_eq!(
            all.plurals,
            [
                "crates/store/src/says.rs:3",
                "crates/store/src/says.rs:6",
                "web/src/lib/says.tsx:1",
                "web/src/lib/says.tsx:2",
            ]
        );
    }

    #[test]
    fn a_plural_with_its_reason_stays() {
        let rust = "\
fn says(step: &str) -> String {
    // by hand: what the step does
    format!(\"{step} checks every file\")
}
";
        let web = "\
// by hand: what the step does
const says = `${step} checks every file`;
";
        let all = found(&[
            ("crates/store/src/says.rs", rust),
            ("web/src/lib/says.tsx", web),
        ]);
        assert_eq!(all.plurals, Vec::<String>::new());
    }

    #[test]
    fn what_no_value_counts_is_no_plural_by_hand() {
        for said in [
            "{name} runs on {provider}",
            "{step} runs {model}",
            "{file} matches {other}",
            "{step} changes files.",
            "{step} then changes files.",
            "at most {MAX_LIVE} live runs",
            "runs the {} workflows",
            "{limit} requests/min",
            "{tokens} weighted tokens",
            "migration {name} checksum",
        ] {
            assert_eq!(plurals(said), Vec::<usize>::new(), "{said}");
        }
        assert_eq!(plurals("{count} runs."), [8]);
    }

    /// Without its tables the counter would find nothing and pass.
    #[test]
    fn sources_without_a_table_of_marks_are_an_error() {
        let tree = scratch_tree("no-marks", &[("crates/tui/src/view.rs", "fn main() {}\n")]);
        let corpus = Corpus::of(tree.path()).unwrap();
        assert!(ByHand::of(tree.path(), &corpus).is_err());
    }
}
