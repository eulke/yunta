//! Architectural boundary smells enforced via `syn` AST visitors:
//! process-spawning ownership, HTTP client ownership, the daemon's one home and `PATH` lookup,
//! UI domain isolation, Surco type shadowing, sleep in tests, a test on the real home, discarded
//! results, and fold wildcards. One reads the text, because it looks at every kind of file: the
//! tools that only their bridges know.

use std::path::Path;

use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{
    Arm, Expr, ExprCall, ExprMacro, ExprStruct, ItemEnum, ItemFn, ItemImpl, ItemMod, ItemStruct,
    ItemTrait, ItemUse, Lit, LitStr, Pat, Path as SynPath, Stmt, UseTree,
};

use super::corpus::{crate_src_dirs, entries, is_test_source, rs_files, walk_files};
use super::read_corpus;
use super::shape::is_cfg_test;

fn is_discarded_local(local: &syn::Local) -> bool {
    let Some(ref init) = local.init else {
        return false;
    };
    match &local.pat {
        Pat::Wild(_) => true,
        // `let _: AckResult = call(...).await?;` propagates errors with `?` and only binds `_`
        // for type inference, whereas `let _: Result<_, _> = foo();` discards the result.
        Pat::Type(pt) if matches!(pt.pat.as_ref(), Pat::Wild(_)) => {
            !matches!(init.expr.as_ref(), Expr::Try(_))
        }
        _ => false,
    }
}

/// Counts discarded `Result`s (`let _ =`, `let _: T =`, or standalone `.ok();`) without a
/// `// best-effort:` line directly above, evaluated via `syn` AST traversal.
pub(super) fn discarded_results(text: &str) -> usize {
    let lines: Vec<&str> = text.lines().collect();

    struct DiscardVisitor<'a> {
        lines: &'a [&'a str],
        line_offset: usize,
        count: usize,
    }

    impl<'a> DiscardVisitor<'a> {
        fn justified(&self, span_line: usize) -> bool {
            let line_idx = span_line.saturating_sub(1 + self.line_offset);
            line_idx > 0
                && self
                    .lines
                    .get(line_idx - 1)
                    .is_some_and(|prev| prev.trim_start().starts_with("// best-effort:"))
        }
    }

    impl<'ast> Visit<'ast> for DiscardVisitor<'_> {
        fn visit_item_mod(&mut self, node: &'ast ItemMod) {
            if is_cfg_test(&node.attrs) {
                return;
            }
            visit::visit_item_mod(self, node);
        }

        fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
            if is_cfg_test(&node.attrs) {
                return;
            }
            visit::visit_item_impl(self, node);
        }

        fn visit_item_fn(&mut self, node: &'ast ItemFn) {
            if is_cfg_test(&node.attrs) {
                return;
            }
            visit::visit_item_fn(self, node);
        }

        fn visit_stmt(&mut self, node: &'ast Stmt) {
            match node {
                Stmt::Local(local)
                    if is_discarded_local(local) && !self.justified(local.span().start().line) =>
                {
                    self.count += 1;
                }
                Stmt::Expr(Expr::MethodCall(mc), Some(_semi))
                    if mc.method == "ok" && !self.justified(mc.span().start().line) =>
                {
                    self.count += 1;
                }
                _ => {}
            }
            visit::visit_stmt(self, node);
        }
    }

    if let Ok(file) = syn::parse_file(text) {
        let mut visitor = DiscardVisitor {
            lines: &lines,
            line_offset: 0,
            count: 0,
        };
        visitor.visit_file(&file);
        return visitor.count;
    }

    // Fallback for bare statement snippets in unit tests.
    let wrapped = format!("fn __snippet__() {{\n{text}\n}}\n");
    if let Ok(file) = syn::parse_file(&wrapped) {
        let mut visitor = DiscardVisitor {
            lines: &lines,
            line_offset: 1,
            count: 0,
        };
        visitor.visit_file(&file);
        return visitor.count;
    }
    0
}

/// These tool names belong only to their bridges.
const TOOLS_OF_BRIDGES: &[&str] = &["jira", "slack"];

/// What a tool calls the work it brings, and Yunta a work item. A screen says it of something else,
/// so only the crates behind the screens are read for it.
const TICKET: &str = "ticket";

/// The crates behind the screens.
const CORE_CRATES: &[&str] = &[
    "domain",
    "engine",
    "forge",
    "protocol",
    "server",
    "store",
    "workspace",
];

/// Counts the lines outside the bridges that say what only a bridge knows: the name of its tool,
/// and in the core also a ticket. What is there for one tool, anybody else's bridge cannot use.
pub(super) fn bridge_tool_outside_bridge(root: &Path) -> Result<usize, String> {
    let says = |line: &str, words: &[&str]| {
        let line = line.to_lowercase();
        words.iter().any(|word| {
            // The path of a bridge's crate only says where a rule is used.
            let its_crate = format!("crates/bridge-{word}");
            line.replace(&its_crate, "").contains(word)
        })
    };
    let is_text = |path: &Path| {
        path.extension().is_some_and(|ext| {
            matches!(
                ext.to_str(),
                Some("rs" | "toml" | "json" | "yaml" | "yml" | "ts" | "tsx" | "css" | "svg")
            )
        })
    };
    let mut total = 0;
    let mut read = |dir: &Path, words: &[&str], production_only: bool| -> Result<(), String> {
        for path in walk_files(dir, is_text) {
            if !production_only || !is_test_source(&path) {
                let text = read_corpus(&path)?;
                total += text.lines().filter(|line| says(line, words)).count();
            }
        }
        Ok(())
    };
    // The CLI verifies releases on GitHub. Core code only knows the forge contract.
    let mut core_tools = TOOLS_OF_BRIDGES.to_vec();
    core_tools.push("github");
    for crate_dir in entries(&root.join("crates")) {
        let name = crate_dir.file_name().unwrap_or_default().to_string_lossy();
        if CORE_CRATES.contains(&name.as_ref()) {
            read(&crate_dir, &core_tools, false)?;
        } else if !name.starts_with("bridge-") {
            read(&crate_dir, TOOLS_OF_BRIDGES, false)?;
        }
    }
    for shared in ["web/src", "schemas"] {
        read(&root.join(shared), TOOLS_OF_BRIDGES, false)?;
    }
    for name in CORE_CRATES {
        read(&root.join("crates").join(name).join("src"), &[TICKET], true)?;
    }
    Ok(total)
}

/// Enforces subprocess spawning ownership across production crates via `syn`:
/// - `git` is launched only by `crates/workspace`.
/// - `sandbox-exec` and `bwrap` are launched only by `crates/sandbox`.
/// - `docker`, `podman` and `kubectl` are launched by no crate: `crates/environments` calls the
///   API of the container engine, and `crates/engine` the one of the cluster.
/// - Agent CLIs (`claude`, `codex`, `agy`) are launched only by `crates/providers`.
/// - `portable_pty::CommandBuilder::new` is permitted only inside `crates/desktop/src/terminal/`.
/// - Generic `Command::new` outside `workspace`, `sandbox`, `providers`, `server`, `cli`,
///   `client` (daemon auto-start and local `$EDITOR` handoff), `exec`, `crates/tui/src/editor.rs`
///   (foreground `$EDITOR` spawn), `testkit`, and `xtask` is rejected.
pub(super) fn command_new_outside_owner(root: &Path) -> Result<usize, String> {
    let mut total = 0usize;
    for dir in crate_src_dirs(root) {
        let crate_name = dir
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if crate_name == "testkit" {
            continue;
        }
        for path in rs_files(&dir) {
            if is_test_source(&path) {
                continue;
            }
            let rel_path = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let text = read_corpus(&path)?;
            let file = syn::parse_file(&text)
                .map_err(|err| format!("cannot parse `{}` as Rust: {err}", path.display()))?;
            let mut visitor = CommandNewVisitor {
                crate_name,
                rel_path: &rel_path,
                violations: 0,
            };
            visitor.visit_file(&file);
            total += visitor.violations;
        }
    }
    Ok(total)
}

struct CommandNewVisitor<'a> {
    crate_name: &'a str,
    rel_path: &'a str,
    violations: usize,
}

impl<'ast> Visit<'ast> for CommandNewVisitor<'_> {
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_mod(self, node);
    }

    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_impl(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_fn(self, node);
    }

    fn visit_expr_call(&mut self, node: &'ast ExprCall) {
        if let Some(kind) = command_spawn_kind(node) {
            let bin_lit = node.args.first().and_then(|arg| match arg {
                Expr::Lit(lit) => match &lit.lit {
                    Lit::Str(s) => Some(s.value()),
                    _ => None,
                },
                _ => None,
            });
            if violates_command_owner(self.crate_name, self.rel_path, kind, bin_lit.as_deref()) {
                self.violations += 1;
            }
        }
        visit::visit_expr_call(self, node);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CommandSpawnKind {
    ProcessCommand,
    PtyCommandBuilder,
}

fn command_spawn_kind(call: &ExprCall) -> Option<CommandSpawnKind> {
    let Expr::Path(ref p) = *call.func else {
        return None;
    };
    let segs: Vec<String> = p
        .path
        .segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect();
    match segs.as_slice() {
        [.., a, b] if a == "Command" && b == "new" => Some(CommandSpawnKind::ProcessCommand),
        [.., a, b] if a == "CommandBuilder" && matches!(b.as_str(), "new" | "new_default_prog") => {
            Some(CommandSpawnKind::PtyCommandBuilder)
        }
        _ => None,
    }
}

fn violates_command_owner(
    crate_name: &str,
    rel_path: &str,
    kind: CommandSpawnKind,
    bin_lit: Option<&str>,
) -> bool {
    if kind == CommandSpawnKind::PtyCommandBuilder {
        return !rel_path.starts_with("crates/desktop/src/terminal/");
    }
    if let Some(bin) = bin_lit {
        if bin == "git" {
            return crate_name != "workspace";
        }
        if matches!(
            bin,
            "sandbox-exec" | "/usr/bin/sandbox-exec" | "bwrap" | "/usr/bin/bwrap"
        ) {
            return crate_name != "sandbox";
        }
        if matches!(bin, "docker" | "podman" | "kubectl") {
            return true;
        }
        if matches!(bin, "claude" | "codex" | "agy") {
            return crate_name != "providers";
        }
    }
    if rel_path == "crates/tui/src/editor.rs" {
        return false;
    }
    !matches!(
        crate_name,
        "workspace" | "sandbox" | "providers" | "server" | "client" | "cli" | "exec"
    )
}

/// Enforces that every HTTP client starts from one of the two trust-store constructors, so each
/// trusts the system's roots plus the roots its process was given:
/// - the daemon's clients start from `yunta_engine::trust::http_client_builder` in
///   `crates/engine/src/trust.rs`, and a crate that cannot depend on the engine receives the builder;
/// - client-side processes start from `yunta_client::http::http_client_builder` in
///   `crates/client/src/http.rs`.
///
/// It counts `reqwest` client construction (`Client::builder()`, `Client::new()`,
/// `ClientBuilder::new()` in a file that names `reqwest`, and `reqwest::get`) and `hyper` client
/// connections (`hyper::client::conn::*::Builder`) anywhere else. The egress proxy
/// (`crates/sandbox/src/proxy.rs`) is exempt: it relays a confined process's plain HTTP and
/// tunnels HTTPS as bytes, originates no request, and terminates no TLS, so the confined
/// process verifies its upstream with the bundle staged into it. Tests and `testkit` are exempt.
pub(super) fn http_client_outside_owner(root: &Path) -> Result<usize, String> {
    let mut total = 0usize;
    for dir in crate_src_dirs(root) {
        let crate_name = dir
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if crate_name == "testkit" {
            continue;
        }
        for path in rs_files(&dir) {
            if is_test_source(&path) {
                continue;
            }
            let rel_path = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if HTTP_CLIENT_OWNERS.contains(&rel_path.as_str()) {
                continue;
            }
            let text = read_corpus(&path)?;
            let file = syn::parse_file(&text)
                .map_err(|err| format!("cannot parse `{}` as Rust: {err}", path.display()))?;
            let mut visitor = HttpClientVisitor {
                names_reqwest: text.contains("reqwest"),
                violations: 0,
            };
            visitor.visit_file(&file);
            total += visitor.violations;
        }
    }
    Ok(total)
}

/// The files allowed to construct an HTTP client: the two trust-store constructors and the
/// egress proxy, whose reason [`http_client_outside_owner`] states.
const HTTP_CLIENT_OWNERS: &[&str] = &[
    "crates/engine/src/trust.rs",
    "crates/client/src/http.rs",
    "crates/sandbox/src/proxy.rs",
];

struct HttpClientVisitor {
    names_reqwest: bool,
    violations: usize,
}

impl<'ast> Visit<'ast> for HttpClientVisitor {
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_mod(self, node);
    }

    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_impl(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_fn(self, node);
    }

    fn visit_expr_call(&mut self, node: &'ast ExprCall) {
        if let Expr::Path(ref p) = *node.func {
            let segs: Vec<String> = p
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            if constructs_http_client(&segs, node.args.is_empty(), self.names_reqwest) {
                self.violations += 1;
            }
        }
        visit::visit_expr_call(self, node);
    }
}

/// Whether a call to the path `segs` builds an HTTP client. A bare `Client::builder()` counts only
/// with no arguments in a file that names `reqwest`, so a `kube` client or a pooled `hyper` client
/// built with an executor does not.
fn constructs_http_client(segs: &[String], no_args: bool, names_reqwest: bool) -> bool {
    let names: Vec<&str> = segs.iter().map(String::as_str).collect();
    match names.as_slice() {
        ["reqwest", "get"] => true,
        [.., "client", "conn", _, "Builder", "new"] => names.first() == Some(&"hyper"),
        [.., "Client", "builder" | "new"] | [.., "ClientBuilder", "new"] => {
            no_args && (names_reqwest || names.first() == Some(&"reqwest"))
        }
        _ => false,
    }
}

/// Enforces that the daemon reads the home directory and `PATH` of its account once, in
/// `yunta_sandbox::host_paths::HostPaths::from_process` called by a binary entry point, and
/// passes the value down. A second lookup can disagree with the first, and a test cannot hand
/// a temporary home to code that looks the real one up.
///
/// It counts, in the non-test source of the daemon-side crates outside the file that defines
/// `HostPaths`: a call to a function named `host_home_dir`, any use of the `directories` crate,
/// `env::home_dir`, and `env::var` or `env::var_os` of `HOME`, `PATH` or `USERPROFILE`. Reading
/// any other variable stays allowed: a run passes the person's variables through on purpose.
pub(super) fn home_lookup_outside_owner(root: &Path) -> Result<usize, String> {
    let mut total = 0usize;
    for krate in DAEMON_SIDE_CRATES {
        let src = root.join("crates").join(krate).join("src");
        for path in rs_files(&src) {
            if is_test_source(&path) {
                continue;
            }
            let rel_path = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if rel_path == HOST_PATHS_OWNER {
                continue;
            }
            let text = read_corpus(&path)?;
            let file = syn::parse_file(&text)
                .map_err(|err| format!("cannot parse `{}` as Rust: {err}", path.display()))?;
            let mut visitor = HomeLookupVisitor { violations: 0 };
            visitor.visit_file(&file);
            total += visitor.violations;
        }
    }
    Ok(total)
}

/// The crates that run inside the daemon or a worker and so receive `HostPaths` instead of
/// looking the account up; client-side crates keep their own lookup.
const DAEMON_SIDE_CRATES: &[&str] = &[
    "engine",
    "providers",
    "sandbox",
    "exec",
    "workspace",
    "server",
    "forge",
    "connector-github",
    "store",
    "worker",
];

/// The one file allowed to look the account's home and `PATH` up.
const HOST_PATHS_OWNER: &str = "crates/sandbox/src/host_paths.rs";

struct HomeLookupVisitor {
    violations: usize,
}

impl<'ast> Visit<'ast> for HomeLookupVisitor {
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_mod(self, node);
    }

    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_impl(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_fn(self, node);
    }

    fn visit_item_use(&mut self, node: &'ast ItemUse) {
        let root = match &node.tree {
            UseTree::Path(p) => Some(&p.ident),
            UseTree::Name(n) => Some(&n.ident),
            UseTree::Rename(r) => Some(&r.ident),
            UseTree::Glob(_) | UseTree::Group(_) => None,
        };
        if root.is_some_and(|ident| ident == "directories") {
            self.violations += 1;
        }
    }

    fn visit_expr_call(&mut self, node: &'ast ExprCall) {
        if let Expr::Path(ref p) = *node.func {
            let segs: Vec<String> = p
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            let first_arg = node.args.first().and_then(|arg| match arg {
                Expr::Lit(lit) => match &lit.lit {
                    Lit::Str(s) => Some(s.value()),
                    _ => None,
                },
                _ => None,
            });
            if looks_up_home(&segs, first_arg.as_deref()) {
                self.violations += 1;
            }
        }
        visit::visit_expr_call(self, node);
    }
}

/// Whether a call to the path `segs` with the string literal `first_arg` looks up the account's
/// home or `PATH`.
fn looks_up_home(segs: &[String], first_arg: Option<&str>) -> bool {
    let names: Vec<&str> = segs.iter().map(String::as_str).collect();
    match names.as_slice() {
        [.., "host_home_dir"] | [.., "env", "home_dir"] => true,
        ["directories", ..] => true,
        [.., "env", "var" | "var_os"] => {
            matches!(first_arg, Some("HOME" | "PATH" | "USERPROFILE"))
        }
        _ => false,
    }
}

/// Refuses `crates/tui` and `crates/desktop` naming internal engine/domain run-state
/// symbols (`fold`, `next`, `RunState`, `RunEvent`) instead of reading protocol views.
pub(super) fn ui_names_run_state(root: &Path) -> Result<usize, String> {
    let mut total = 0usize;
    for krate in ["tui", "desktop"] {
        let src = root.join("crates").join(krate).join("src");
        if !src.is_dir() {
            continue;
        }
        for path in rs_files(&src) {
            if is_test_source(&path) {
                continue;
            }
            let text = read_corpus(&path)?;
            let file = syn::parse_file(&text)
                .map_err(|err| format!("cannot parse `{}` as Rust: {err}", path.display()))?;
            let mut visitor = UiRunStateVisitor { violations: 0 };
            visitor.visit_file(&file);
            total += visitor.violations;
        }
    }
    Ok(total)
}

struct UiRunStateVisitor {
    violations: usize,
}

impl UiRunStateVisitor {
    fn check_use_tree(&mut self, prefix_domain: bool, tree: &UseTree) {
        match tree {
            UseTree::Path(p) => {
                let seg = p.ident.to_string();
                let next_domain = prefix_domain || seg == "yunta_domain";
                if prefix_domain && matches!(seg.as_str(), "fold" | "next" | "events") {
                    self.violations += 1;
                    return;
                }
                self.check_use_tree(next_domain, &p.tree);
            }
            UseTree::Name(n) => {
                let name = n.ident.to_string();
                if matches!(name.as_str(), "RunState" | "RunEvent")
                    || (prefix_domain && matches!(name.as_str(), "fold" | "next" | "events"))
                {
                    self.violations += 1;
                }
            }
            UseTree::Rename(r) => {
                let name = r.ident.to_string();
                if matches!(name.as_str(), "RunState" | "RunEvent")
                    || (prefix_domain && matches!(name.as_str(), "fold" | "next" | "events"))
                {
                    self.violations += 1;
                }
            }
            UseTree::Group(g) => {
                for item in &g.items {
                    self.check_use_tree(prefix_domain, item);
                }
            }
            UseTree::Glob(_) => {}
        }
    }
}

impl<'ast> Visit<'ast> for UiRunStateVisitor {
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_mod(self, node);
    }

    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_impl(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_fn(self, node);
    }

    fn visit_item_use(&mut self, node: &'ast ItemUse) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        self.check_use_tree(false, &node.tree);
    }

    fn visit_path(&mut self, node: &'ast SynPath) {
        let segs: Vec<String> = node.segments.iter().map(|s| s.ident.to_string()).collect();
        let bad_ident = segs
            .iter()
            .any(|s| matches!(s.as_str(), "RunState" | "RunEvent"));
        let bad_domain_mod = segs.windows(2).any(|w| {
            matches!(w, [first, second] if first == "yunta_domain"
                && matches!(second.as_str(), "fold" | "next" | "events"))
        });
        if bad_ident || bad_domain_mod {
            self.violations += 1;
        }
        visit::visit_path(self, node);
    }
}

/// Refuses defining types named `Doc`, `Screen`, `Piece`, `Element`, `Line`,
/// `Span`, or `Cells` inside `crates/render`, keeping Surco as the single owner
/// of document rendering primitives.
pub(super) fn surco_shadow_type(root: &Path) -> Result<usize, String> {
    let mut total = 0usize;
    for krate in ["render"] {
        let src = root.join("crates").join(krate).join("src");
        if !src.is_dir() {
            continue;
        }
        for path in rs_files(&src) {
            if is_test_source(&path) {
                continue;
            }
            let text = read_corpus(&path)?;
            let file = syn::parse_file(&text)
                .map_err(|err| format!("cannot parse `{}` as Rust: {err}", path.display()))?;
            let mut visitor = SurcoShadowVisitor { violations: 0 };
            visitor.visit_file(&file);
            total += visitor.violations;
        }
    }
    Ok(total)
}

const SURCO_RESERVED_NAMES: &[&str] =
    &["Doc", "Screen", "Piece", "Element", "Line", "Span", "Cells"];

struct SurcoShadowVisitor {
    violations: usize,
}

impl<'ast> Visit<'ast> for SurcoShadowVisitor {
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_mod(self, node);
    }

    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_impl(self, node);
    }

    fn visit_item_struct(&mut self, node: &'ast ItemStruct) {
        if !is_cfg_test(&node.attrs)
            && SURCO_RESERVED_NAMES.contains(&node.ident.to_string().as_str())
        {
            self.violations += 1;
        }
        visit::visit_item_struct(self, node);
    }

    fn visit_item_enum(&mut self, node: &'ast ItemEnum) {
        if !is_cfg_test(&node.attrs)
            && SURCO_RESERVED_NAMES.contains(&node.ident.to_string().as_str())
        {
            self.violations += 1;
        }
        visit::visit_item_enum(self, node);
    }

    fn visit_item_trait(&mut self, node: &'ast ItemTrait) {
        if !is_cfg_test(&node.attrs)
            && SURCO_RESERVED_NAMES.contains(&node.ident.to_string().as_str())
        {
            self.violations += 1;
        }
        visit::visit_item_trait(self, node);
    }
}

/// Counts the `yunta` programs a test starts without a `HOME` of its own. When the test's daemon
/// goes away before the program does, the program starts another, which opens and migrates the
/// store of whoever runs the suite.
pub(super) fn real_home_in_tests(root: &Path) -> Result<usize, String> {
    let mut total = 0usize;
    for crate_dir in entries(&root.join("crates")) {
        for path in rs_files(&crate_dir.join("tests")) {
            let text = read_corpus(&path)?;
            total += ["new(env!(\"CARGO_BIN_EXE_yunta\"))", "new(yunta_bin())"]
                .iter()
                .flat_map(|program| text.split(program).skip(1))
                .filter(|after| !starts_with_a_home(after))
                .count();
        }
    }
    Ok(total)
}

/// Whether what follows the name of a program sets `HOME` before it starts it.
fn starts_with_a_home(after: &str) -> bool {
    let start = [".output()", ".status()", ".spawn()", "spawn_command("]
        .iter()
        .filter_map(|start| after.find(start))
        .min();
    after
        .get(..start.unwrap_or(after.len()))
        .is_some_and(|until| until.contains("\"HOME\""))
}

/// Refuses `thread::sleep` and `tokio::time::sleep` in test suites so tests use
/// an injected clock rather than wall-clock sleeps.
pub(super) fn sleep_in_tests(root: &Path) -> Result<usize, String> {
    let mut total = 0usize;
    for crate_dir in entries(&root.join("crates")) {
        let tests_dir = crate_dir.join("tests");
        for path in rs_files(&tests_dir) {
            let text = read_corpus(&path)?;
            let file = syn::parse_file(&text)
                .map_err(|err| format!("cannot parse `{}` as Rust: {err}", path.display()))?;
            let mut visitor = SleepCallVisitor::default();
            visitor.visit_file(&file);
            total += visitor.violations;
        }
    }
    Ok(total)
}

#[derive(Default)]
struct SleepCallVisitor {
    imported_sleep_names: std::collections::BTreeSet<String>,
    violations: usize,
}

impl SleepCallVisitor {
    fn collect_sleep_imports(&mut self, prev_is_sleep_mod: bool, tree: &UseTree) {
        match tree {
            UseTree::Path(p) => {
                let seg = p.ident.to_string();
                let next = matches!(seg.as_str(), "thread" | "time");
                self.collect_sleep_imports(next, &p.tree);
            }
            UseTree::Name(n) if prev_is_sleep_mod && n.ident == "sleep" => {
                self.imported_sleep_names.insert("sleep".to_string());
            }
            UseTree::Rename(r) if prev_is_sleep_mod && r.ident == "sleep" => {
                self.imported_sleep_names.insert(r.rename.to_string());
            }
            UseTree::Group(g) => {
                for item in &g.items {
                    self.collect_sleep_imports(prev_is_sleep_mod, item);
                }
            }
            UseTree::Name(_) | UseTree::Rename(_) | UseTree::Glob(_) => {}
        }
    }
}

impl<'ast> Visit<'ast> for SleepCallVisitor {
    fn visit_item_use(&mut self, node: &'ast ItemUse) {
        self.collect_sleep_imports(false, &node.tree);
        visit::visit_item_use(self, node);
    }

    fn visit_expr_call(&mut self, node: &'ast ExprCall) {
        if let Expr::Path(ref p) = *node.func {
            let segs: Vec<String> = p
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            let direct_sleep = matches!(
                segs.as_slice(),
                [.., a, b] if (a == "thread" || a == "time") && b == "sleep"
            );
            let imported_sleep = matches!(
                segs.as_slice(),
                [single] if self.imported_sleep_names.contains(single)
            );
            if direct_sleep || imported_sleep {
                self.violations += 1;
            }
        }
        visit::visit_expr_call(self, node);
    }
}

/// Refuses wildcard `_ =>` match arms inside `crates/domain/src/**/fold*.rs`
/// so every event variant is handled explicitly.
pub(super) fn wildcard_in_fold(root: &Path) -> Result<usize, String> {
    let domain_src = root.join("crates/domain/src");
    if !domain_src.is_dir() {
        return Ok(0);
    }
    let mut total = 0usize;
    for path in rs_files(&domain_src) {
        if is_test_source(&path) {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !name.starts_with("fold") {
            continue;
        }
        let text = read_corpus(&path)?;
        let file = syn::parse_file(&text)
            .map_err(|err| format!("cannot parse `{}` as Rust: {err}", path.display()))?;
        let mut visitor = WildcardArmVisitor { violations: 0 };
        visitor.visit_file(&file);
        total += visitor.violations;
    }
    Ok(total)
}

struct WildcardArmVisitor {
    violations: usize,
}

impl<'ast> Visit<'ast> for WildcardArmVisitor {
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_mod(self, node);
    }

    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_impl(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_fn(self, node);
    }

    fn visit_arm(&mut self, node: &'ast Arm) {
        if matches!(node.pat, Pat::Wild(_)) && node.guard.is_none() {
            self.violations += 1;
        }
        visit::visit_arm(self, node);
    }
}

/// Crates whose production string literals reach end users or daemon HTTP callers
/// rather than source-checkout developers.
const USER_FACING_CRATES: &[&str] = &[
    "bridge",
    "bridge-github",
    "bridge-jira",
    "bridge-slack",
    "cli",
    "client",
    "desktop",
    "mcp",
    "render",
    "server",
    "tui",
];

/// Refuses `"cargo xtask"` inside production string literals of user-facing Rust crates
/// and non-test TypeScript/TSX sources under `web/src/` so packaged binaries never
/// tell users to run source-checkout build commands.
pub(super) fn dev_command_in_user_surface(root: &Path) -> Result<usize, String> {
    let mut total = 0usize;
    for krate in USER_FACING_CRATES {
        let src = root.join("crates").join(krate).join("src");
        if !src.is_dir() {
            continue;
        }
        for path in rs_files(&src) {
            if is_test_source(&path) {
                continue;
            }
            let text = read_corpus(&path)?;
            let file = syn::parse_file(&text)
                .map_err(|err| format!("cannot parse `{}` as Rust: {err}", path.display()))?;
            let mut visitor = DevCommandLiteralVisitor { violations: 0 };
            visitor.visit_file(&file);
            total += visitor.violations;
        }
    }

    let web_src = root.join("web/src");
    for path in walk_files(&web_src, |p| {
        let shown = p.to_string_lossy().replace('\\', "/");
        let is_ts = shown.ends_with(".ts") || shown.ends_with(".tsx");
        let is_other = [".test.", ".spec.", "/testing/", "/generated.ts"];
        is_ts && !is_other.iter().any(|part| shown.contains(part))
    }) {
        let text = read_corpus(&path)?;
        total += count_web_string_literal_hits(&text, "cargo xtask");
    }

    Ok(total)
}

struct DevCommandLiteralVisitor {
    violations: usize,
}

impl<'ast> Visit<'ast> for DevCommandLiteralVisitor {
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_mod(self, node);
    }

    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_impl(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_fn(self, node);
    }

    fn visit_lit_str(&mut self, node: &'ast LitStr) {
        if node.value().to_ascii_lowercase().contains("cargo xtask") {
            self.violations += 1;
        }
    }
}

fn count_web_string_literal_hits(source: &str, needle: &str) -> usize {
    let bytes = source.as_bytes();
    let mut hits = 0usize;
    let mut i = 0usize;
    while let Some(&b) = bytes.get(i) {
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while let Some(&c) = bytes.get(i) {
                i += 1;
                if c == b'\n' {
                    break;
                }
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while let Some(&c) = bytes.get(i) {
                if c == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    i += 2;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if matches!(b, b'"' | b'\'' | b'`') {
            let quote = b;
            i += 1;
            let start = i;
            while let Some(&c) = bytes.get(i) {
                if c == b'\\' {
                    i += 2;
                    continue;
                }
                if c == quote {
                    break;
                }
                i += 1;
            }
            let body = source.get(start..i).unwrap_or_default();
            if body.to_ascii_lowercase().contains(needle) {
                hits += 1;
            }
            if bytes.get(i) == Some(&quote) {
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    hits
}

/// Refuses ad-hoc `json!({ "error": ... })` or `json!({ "ok": false, ... })` REST error
/// payloads inside `crates/server/src/http.rs`, enforcing `ProtocolError` JSON responses.
pub(super) fn ad_hoc_error_json_in_http(root: &Path) -> Result<usize, String> {
    let http_path = root.join("crates/server/src/http.rs");
    if !http_path.is_file() {
        return Ok(0);
    }
    let text = read_corpus(&http_path)?;
    let file = syn::parse_file(&text)
        .map_err(|err| format!("cannot parse `{}` as Rust: {err}", http_path.display()))?;
    let mut visitor = AdHocHttpErrorJsonVisitor { violations: 0 };
    visitor.visit_file(&file);
    Ok(visitor.violations)
}

struct AdHocHttpErrorJsonVisitor {
    violations: usize,
}

impl<'ast> Visit<'ast> for AdHocHttpErrorJsonVisitor {
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_mod(self, node);
    }

    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_impl(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_fn(self, node);
    }

    fn visit_expr_macro(&mut self, node: &'ast ExprMacro) {
        if node
            .mac
            .path
            .segments
            .last()
            .is_some_and(|seg| seg.ident == "json")
            && tokens_hold_ad_hoc_error_json(node.mac.tokens.clone())
        {
            self.violations += 1;
        }
        visit::visit_expr_macro(self, node);
    }
}

fn tokens_hold_ad_hoc_error_json(tokens: proc_macro2::TokenStream) -> bool {
    use proc_macro2::TokenTree;

    let trees: Vec<TokenTree> = tokens.into_iter().collect();
    for (idx, tree) in trees.iter().enumerate() {
        if let TokenTree::Group(group) = tree {
            if tokens_hold_ad_hoc_error_json(group.stream()) {
                return true;
            }
            continue;
        }
        let TokenTree::Literal(lit) = tree else {
            continue;
        };
        let Ok(parsed) = syn::parse_str::<LitStr>(&lit.to_string()) else {
            continue;
        };
        let is_colon =
            matches!(trees.get(idx + 1), Some(TokenTree::Punct(p)) if p.as_char() == ':');
        if !is_colon {
            continue;
        }
        if parsed.value() == "error" {
            return true;
        }
        if parsed.value() == "ok"
            && matches!(trees.get(idx + 2), Some(TokenTree::Ident(id)) if id == "false")
        {
            return true;
        }
    }
    false
}

/// Refuses constructing `RpcErrorObject { ... }` directly outside `crates/protocol/src/rpc.rs`
/// so every JSON-RPC error frame goes through `RpcResponse::err` and mirrors `err.problem`.
pub(super) fn direct_rpc_error_object(root: &Path) -> Result<usize, String> {
    let mut total = 0usize;
    for dir in crate_src_dirs(root) {
        for path in rs_files(&dir) {
            if is_test_source(&path) {
                continue;
            }
            let rel_path = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if rel_path == "crates/protocol/src/rpc.rs" {
                continue;
            }
            let text = read_corpus(&path)?;
            let file = syn::parse_file(&text)
                .map_err(|err| format!("cannot parse `{}` as Rust: {err}", path.display()))?;
            let mut visitor = DirectRpcErrorObjectVisitor { violations: 0 };
            visitor.visit_file(&file);
            total += visitor.violations;
        }
    }
    Ok(total)
}

struct DirectRpcErrorObjectVisitor {
    violations: usize,
}

impl<'ast> Visit<'ast> for DirectRpcErrorObjectVisitor {
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_mod(self, node);
    }

    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_impl(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_fn(self, node);
    }

    fn visit_expr_struct(&mut self, node: &'ast ExprStruct) {
        if node
            .path
            .segments
            .last()
            .is_some_and(|seg| seg.ident == "RpcErrorObject")
        {
            self.violations += 1;
        }
        visit::visit_expr_struct(self, node);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smells::corpus::scratch_tree;

    #[test]
    fn planted_discarded_results_fire_unless_marked_best_effort() {
        assert_eq!(
            discarded_results(
                "let _ = foo();\nlet _: Result<(), ()> = bar();\nlet _: Ack = ok_call()?;\nbaz().ok();\n"
            ),
            3
        );
        assert_eq!(
            discarded_results("// best-effort: cleanup\nlet _ = foo();\n"),
            0
        );
    }

    #[test]
    fn planted_bridge_tool_outside_bridge_fires() {
        let root = scratch_tree(
            "bridge-tool",
            &[
                ("crates/bridge-jira/src/lib.rs", "//! A ticket of Jira.\n"),
                ("crates/cli/src/verify.rs", "struct GitHubRelease;\n"),
                ("crates/connector-github/src/lib.rs", "struct GitHub;\n"),
                (
                    "crates/bridge-github/src/lib.rs",
                    "type Provider = GitHub;\n",
                ),
                ("crates/engine/src/review.rs", "use github::Review;\n"),
                ("crates/forge/src/mock.rs", "struct GitHubCheck;\n"),
                (
                    "crates/domain/src/settings/tests.rs",
                    "const FORGE: &str = \"github\";\n",
                ),
                (
                    "crates/domain/src/ingestion.rs",
                    "/// Reached by: `crates/bridge-jira/src/lib.rs`\n\
                     const SLACK_CHANNEL: &str = \"C1\";\n\
                     /// The Ticket.\n\
                     struct WorkItem;\n",
                ),
                ("crates/bridge/src/lib.rs", "//! For Jira.\n"),
                ("crates/render/src/ask.rs", "struct Ticket;\n"),
                (
                    "crates/server/src/new_run/tests.rs",
                    "const INPUT: &str = \"ticket\";\n",
                ),
                ("web/src/rules.tsx", "<Channel />\nconst slack = 1;\n"),
                ("schemas/rule.json", "{ \"jira_status\": 1 }\n"),
                ("web/tests/manual.spec.ts", "slack\n"),
            ],
        );
        assert_eq!(bridge_tool_outside_bridge(root.path()).unwrap(), 8);
    }

    #[test]
    fn planted_command_new_outside_owner_fires() {
        let root = scratch_tree(
            "cmd-owner",
            &[
                (
                    "crates/engine/src/lib.rs",
                    "fn f() { let _ = Command::new(\"git\"); }\n",
                ),
                (
                    "crates/workspace/src/lib.rs",
                    "fn f() { let _ = Command::new(\"git\"); }\n",
                ),
                (
                    "crates/providers/src/lib.rs",
                    "fn f() { let _ = Command::new(\"bwrap\"); }\n",
                ),
                (
                    "crates/sandbox/src/lib.rs",
                    "fn f() { let _ = Command::new(\"bwrap\"); let _ = Command::new(\"docker\"); }\n",
                ),
                (
                    "crates/desktop/src/terminal/pty_unix.rs",
                    "fn f() { let _ = CommandBuilder::new(\"/bin/sh\"); }\n",
                ),
                (
                    "crates/desktop/src/views/bad.rs",
                    "fn f() { let _ = CommandBuilder::new(\"/bin/sh\"); let _ = Command::new(\"sh\"); }\n",
                ),
                (
                    "crates/tui/src/editor.rs",
                    "fn f(ed: &str) { let _ = Command::new(ed); }\n",
                ),
                (
                    "crates/tui/src/state.rs",
                    "fn f() { let _ = Command::new(\"sh\"); }\n",
                ),
            ],
        );
        assert_eq!(command_new_outside_owner(root.path()).unwrap(), 6);
    }

    #[test]
    fn planted_http_client_outside_owner_fires() {
        let root = scratch_tree(
            "http-owner",
            &[
                (
                    "crates/engine/src/trust.rs",
                    "pub fn b() -> reqwest::ClientBuilder { reqwest::Client::builder() }\n",
                ),
                (
                    "crates/client/src/http.rs",
                    "pub fn b() -> reqwest::ClientBuilder { reqwest::Client::builder() }\n",
                ),
                (
                    "crates/sandbox/src/proxy.rs",
                    "fn f() { let _ = hyper::client::conn::http1::Builder::new(); }\n",
                ),
                (
                    "crates/engine/src/rag.rs",
                    "use reqwest::Client;\nfn f() { let _ = Client::builder(); let _ = Client::new(); }\n",
                ),
                (
                    "crates/store/src/s3.rs",
                    "fn f() { let _ = reqwest::ClientBuilder::new(); let _ = reqwest::get(\"u\"); }\n",
                ),
                (
                    "crates/server/src/gateway.rs",
                    "fn f() { let _ = hyper::client::conn::http2::Builder::new(e); }\n",
                ),
                (
                    "crates/engine/src/cluster.rs",
                    "use kube::Client;\nfn f() { let _ = Client::try_default(); let _ = Client::new(s, ns); }\n",
                ),
                (
                    "crates/worker/src/lib.rs",
                    "use reqwest::Client;\n#[cfg(test)]\nmod tests { fn f() { let _ = super::Client::new(); } }\n",
                ),
                (
                    "crates/connector-github/tests/github_forge.rs",
                    "fn f() { let _ = reqwest::Client::builder(); }\n",
                ),
            ],
        );
        assert_eq!(http_client_outside_owner(root.path()).unwrap(), 5);
    }

    #[test]
    fn planted_home_lookup_outside_owner_fires() {
        let root = scratch_tree(
            "home-owner",
            &[
                (
                    "crates/sandbox/src/host_paths.rs",
                    "pub fn f() { let _ = directories::BaseDirs::new(); let _ = std::env::var(\"PATH\"); }\n",
                ),
                (
                    "crates/engine/src/engine.rs",
                    "use directories::BaseDirs;\nfn f() { let _ = std::env::var(\"HOME\"); let _ = host_home_dir(); }\n",
                ),
                (
                    "crates/workspace/src/git.rs",
                    "fn f() { let _ = env::var_os(\"PATH\"); let _ = std::env::home_dir(); }\n",
                ),
                (
                    "crates/connector-github/src/kind.rs",
                    "fn f() { let _ = std::env::var(\"HOME\"); }\n",
                ),
                (
                    "crates/server/src/policy.rs",
                    "fn f() { let _ = std::env::var(\"YUNTA_SIGNING_KEY\"); let _ = std::env::var(name); }\n",
                ),
                (
                    "crates/providers/src/claude.rs",
                    "#[cfg(test)]\nmod tests { fn f() { let _ = std::env::var(\"PATH\"); } }\n",
                ),
                (
                    "crates/worker/tests/worker.rs",
                    "fn f() { let _ = std::env::var(\"HOME\"); }\n",
                ),
                (
                    "crates/cli/src/lib.rs",
                    "fn f() { let _ = directories::BaseDirs::new(); }\n",
                ),
            ],
        );
        assert_eq!(home_lookup_outside_owner(root.path()).unwrap(), 6);
    }

    #[test]
    fn planted_ui_names_run_state_and_surco_shadow_type_fire() {
        let root = scratch_tree(
            "ui-bounds",
            &[
                (
                    "crates/tui/src/lib.rs",
                    "use yunta_domain::RunState;\npub struct Screen;\n",
                ),
                (
                    "crates/desktop/src/lib.rs",
                    "use yunta_domain::fold;\npub struct Line;\n",
                ),
                ("crates/render/src/lib.rs", "pub enum Doc { A }\n"),
            ],
        );
        assert_eq!(ui_names_run_state(root.path()).unwrap(), 2);
        assert_eq!(surco_shadow_type(root.path()).unwrap(), 1);
    }

    #[test]
    fn planted_sleep_in_tests_and_wildcard_in_fold_fire() {
        let root = scratch_tree(
            "sleep-fold",
            &[
                (
                    "crates/engine/tests/suite.rs",
                    "use tokio::time::sleep;\nfn t() { std::thread::sleep(d); sleep(d); }\n",
                ),
                (
                    "crates/domain/src/fold.rs",
                    "fn apply(e: E) { match e { _ => {} } }\n",
                ),
            ],
        );
        assert_eq!(sleep_in_tests(root.path()).unwrap(), 2);
        assert_eq!(wildcard_in_fold(root.path()).unwrap(), 1);
    }

    #[test]
    fn a_program_a_test_starts_on_the_real_home_fires() {
        let starts = |sets: &str| {
            format!("fn t() {{ Command::new(env!(\"CARGO_BIN_EXE_yunta\")){sets}.output(); }}\n")
        };
        let own = starts(".env(\"HOME\", home)");
        let real = starts(".arg(\"list\")") + "fn u() { x.env(\"HOME\", home); }\n";
        let root = scratch_tree(
            "real-home",
            &[
                ("crates/cli/tests/own.rs", own.as_str()),
                ("crates/cli/tests/real.rs", real.as_str()),
            ],
        );
        assert_eq!(real_home_in_tests(root.path()).unwrap(), 1);
    }

    #[test]
    fn planted_dev_command_in_user_surface_fires_outside_comments_and_tests() {
        let root = scratch_tree(
            "dev-cmd",
            &[
                (
                    "crates/server/src/http.rs",
                    "fn page() -> &'static str { \"Run cargo xtask web\" }\n",
                ),
                (
                    "crates/cli/src/commands/runs.rs",
                    "fn warn() { let _ = \"run cargo xtask web\"; }\n\
                     #[cfg(test)]\nmod tests { fn t() { let _ = \"cargo xtask web\"; } }\n",
                ),
                (
                    "crates/engine/src/prices.rs",
                    "//! Internal comment mentioning cargo xtask prices.\n",
                ),
                (
                    "web/src/lib/codeReaderFromDisk.ts",
                    "// Comment: cargo xtask web --domain-wasm\nexport const x = \"ok\";\n",
                ),
                (
                    "web/src/components/Notice.tsx",
                    "export const msg = \"Please run cargo xtask web\";\n",
                ),
                (
                    "web/src/components/Notice.test.tsx",
                    "export const msg = \"cargo xtask web\";\n",
                ),
            ],
        );
        assert_eq!(dev_command_in_user_surface(root.path()).unwrap(), 3);
    }

    #[test]
    fn planted_ad_hoc_error_json_in_http_and_direct_rpc_error_object_fire() {
        let root = scratch_tree(
            "http-rpc-err",
            &[
                (
                    "crates/server/src/http.rs",
                    "fn bad() { let _ = serde_json::json!({ \"error\": \"oops\" }); }\n\
                     fn bad_ok() { let _ = json!({ \"ok\": false, \"reason\": \"bad\" }); }\n\
                     fn good() { let _ = json!({ \"ok\": true, \"status\": \"healthy\" }); }\n\
                     #[cfg(test)]\nmod tests { fn t() { let _ = json!({ \"error\": \"test\" }); } }\n",
                ),
                (
                    "crates/protocol/src/rpc.rs",
                    "fn err() -> RpcErrorObject { RpcErrorObject { code: -1, message: String::new(), data: d } }\n",
                ),
                (
                    "crates/server/src/dispatch.rs",
                    "fn bypass() -> RpcErrorObject { RpcErrorObject { code: -1, message: String::new(), data: d } }\n",
                ),
            ],
        );
        assert_eq!(ad_hoc_error_json_in_http(root.path()).unwrap(), 2);
        assert_eq!(direct_rpc_error_object(root.path()).unwrap(), 1);
    }
}
