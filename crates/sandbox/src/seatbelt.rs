//! macOS Seatbelt confinement backend (`/usr/bin/sandbox-exec -p <profile>`).
//!
//! Seatbelt evaluates rules in order with last-match wins. Note that macOS
//! `sandbox-exec` requires `"localhost:<port>"` (not `"127.0.0.1:<port>"`) for
//! loopback port allowlist rules.
//!
//! Writable and readable entries are literal paths. A regex appears only for the
//! temporary siblings of a replaceable file, written and read beside a literal grant
//! on its target, and for leaf globs in `unreadable`. Opening the target's directory
//! instead would let the process plant any file there. Both grants hold for regular
//! files only: a symbolic link renamed over the target would send the next writer of
//! that file, confined or not, to whatever the link names.
//!
//! Every path is granted by its canonical form, so a symbolic link standing at a writable
//! root when the next launch canonicalizes it would hand that launch a grant on whatever
//! the link names, the whole home included. Each writable root therefore carries a rule
//! that refuses a symbolic link at the root itself, created there or renamed onto it.
//! The rules follow every write allow, so a wider writable root that contains a narrower
//! one cannot lift the narrower root's rule. Creating the root as a directory or a file,
//! and writing beneath it, stay allowed; a link beneath a root is harmless, because the
//! sandbox checks the path a write resolves to.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::confinement::{
    canonicalize_best_effort, canonicalize_parent_preserving_leaf, intermediate_ancestors,
    intermediate_ancestors_preserving_leaf, is_leaf_glob, open_nofollow_regular_file,
    verify_declared_paths, verify_no_nested_writable_link, verify_no_protected_symlink_escapes,
    Confinement, Network, ProxyEndpoint, SandboxError, WrappedCommand,
};
use yunta_domain::launch::SandboxBackend;

/// Path to the macOS Seatbelt launcher binary.
pub const SANDBOX_EXEC_BIN: &str = "/usr/bin/sandbox-exec";

/// Well-known host loopback service ports denied even when `loopback_ipc` is enabled
/// unless explicitly owned by the session's own egress proxy or ephemeral environments.
const DENIED_HOST_LOOPBACK_PORTS: &[u16] = &[
    22, 80, 443, 2375, 2376, 3306, 5432, 6379, 8000, 8080, 8443, 9200, 11434, 27017,
];

/// What macOS keeps in `/var` for its own programs, readable where a box hides the rest of
/// `/var`: the time zone, which developer tools `git` and `python3` stand for, and which shell
/// `sh` is. Without them `git` does not run, and macOS asks the person at the screen to install
/// the tools they have. All are links and tables of the system.
const SYSTEM_PLACES: [&str; 3] = [
    "/private/var/db/timezone",
    "/private/var/db/xcode_select_link",
    "/private/var/select",
];

/// The list where the developer tools of macOS note which program each of them is: its file in the
/// person's temporary directory, and the variable that puts it in another place. Every box has its
/// own. `git` prints an error each time it has something to note and cannot, and the person's list
/// is not for a box to write: whatever it names is what `git` runs outside.
const TOOLS_FOUND: &str = "xcrun_db";

/// Renders the exact Seatbelt Scheme profile for `confinement`.
pub fn render_profile(confinement: &Confinement) -> String {
    render_profile_for(confinement, None)
}

/// Renders the Seatbelt Scheme profile for `confinement`, optionally allowing read access
/// to an absolute `program` binary (so binaries built inside `$HOME` still execute under
/// private-home confinement without exposing `$HOME`).
pub fn render_profile_for(confinement: &Confinement, program: Option<&Path>) -> String {
    let mut lines = vec!["(version 1)".to_string(), "(allow default)".to_string()];

    let mut own_loopback_ports: BTreeSet<u16> = BTreeSet::new();
    if let Network::Proxy(ProxyEndpoint::LoopbackTcp { port, .. }) = &confinement.network {
        own_loopback_ports.insert(*port);
    }
    for ep in &confinement.env_endpoints {
        if let Some(port) = ep.loopback_port {
            own_loopback_ports.insert(port);
        }
    }

    let pinned_ports: BTreeSet<u16> = confinement
        .pinned_loopback
        .iter()
        .map(|ep| ep.port)
        .filter(|&port| port > 0 && !confinement.denied_loopback_ports.contains(&port))
        .collect();

    if confinement.loopback_ipc {
        // macOS Seatbelt ignores per-port `(deny network-outbound (remote ip "localhost:<port>"))`
        // rules if preceded by a blanket `(deny network*)` + `(allow ... "localhost:*")`; scoping
        // each operation explicitly keeps external IPv4/IPv6/UDP, undeclared Unix sockets, AND
        // denied loopback ports kernel-enforced with `EPERM`.
        lines.push("(deny network-bind)".to_string());
        lines.push("(deny network-inbound)".to_string());
        lines.push("(allow network-bind (local ip \"localhost:*\"))".to_string());
        lines.push("(allow network-inbound (local ip \"localhost:*\"))".to_string());
        lines.push("(deny network-outbound (remote unix-socket))".to_string());
        lines.push("(deny network-outbound (remote ip \"*:*\"))".to_string());
        lines.push("(allow network-outbound (remote ip \"localhost:*\"))".to_string());
        let mut denied_ports: BTreeSet<u16> = DENIED_HOST_LOOPBACK_PORTS
            .iter()
            .copied()
            .filter(|port| !pinned_ports.contains(port))
            .collect();
        denied_ports.extend(confinement.denied_loopback_ports.iter().copied());
        for port in denied_ports {
            if !own_loopback_ports.contains(&port) {
                lines.push(format!(
                    "(deny network-outbound (remote ip \"localhost:{port}\"))"
                ));
            }
        }
    } else {
        // Network: deny all by default, then allow only proxy port, pinned loopback gateways,
        // env endpoints, and allowed Unix sockets.
        lines.push("(deny network*)".to_string());
        if let Network::Proxy(ProxyEndpoint::LoopbackTcp { port, .. }) = &confinement.network {
            lines.push(format!(
                "(allow network-outbound (remote ip \"localhost:{port}\"))"
            ));
        }
        for port in &pinned_ports {
            lines.push(format!(
                "(allow network-outbound (remote ip \"localhost:{port}\"))"
            ));
        }
    }

    for ep in &confinement.env_endpoints {
        if let Some(port) = ep.loopback_port {
            lines.push(format!(
                "(allow network-outbound (remote ip \"localhost:{port}\"))"
            ));
        }
        let sock = canonicalize_best_effort(&ep.socket_path);
        lines.push(format!(
            "(allow network-outbound (literal \"{}\"))",
            escape_scheme(&sock)
        ));
    }

    for sock in &confinement.sockets {
        let canon = canonicalize_best_effort(sock);
        lines.push(format!(
            "(allow network-outbound (literal \"{}\"))",
            escape_scheme(&canon)
        ));
    }

    // Writes: deny all, allow standard devices + declared writable paths, then deny protected paths
    // and their intermediate ancestors (blocking `rename` of parent directories).
    lines.push("(deny file-write*)".to_string());
    lines.push("(allow file-write* (literal \"/dev/null\"))".to_string());
    lines.push("(allow file-write* (literal \"/dev/zero\"))".to_string());
    lines.push("(allow file-write* (literal \"/dev/tty\"))".to_string());
    lines.push("(allow file-write* (literal \"/dev/dtracehelper\"))".to_string());
    lines.push("(allow file-write* (regex #\"^/dev/fd/\"))".to_string());

    let mut canon_writable: Vec<PathBuf> = Vec::new();
    for w in &confinement.writable {
        let canon = canonicalize_best_effort(w);
        lines.push(format!(
            "(allow file-write* (subpath \"{}\"))",
            escape_scheme(&canon)
        ));
        canon_writable.push(canon);
    }

    // A replaceable file opens its literal target and its sibling temporary names, never the
    // directory: the rename lands only on the target, and no other name can be created there.
    // `vnode-type` keeps both regular files, so neither a symbolic link nor a directory can be
    // created at those names or renamed onto them from a writable path.
    let mut canon_replaceable: Vec<PathBuf> = Vec::new();
    for file in &confinement.replaceable {
        let canon = canonicalize_best_effort(&file.target);
        lines.push(format!(
            "(allow file-write* (require-all (literal \"{}\") (vnode-type REGULAR-FILE)))",
            escape_scheme(&canon)
        ));
        if let Some(rx) = leaf_glob_seatbelt_regex(&file.temporary) {
            lines.push(format!(
                "(allow file-write* (require-all (regex #\"{rx}\") (vnode-type REGULAR-FILE)))"
            ));
        }
        canon_replaceable.push(canon);
    }

    for root in &canon_writable {
        lines.push(format!(
            "(deny file-write* (require-all (literal \"{}\") (vnode-type SYMLINK)))",
            escape_scheme(root)
        ));
    }

    for p in &confinement.protected {
        let lexical = canonicalize_parent_preserving_leaf(p);
        let canon = canonicalize_best_effort(p);
        lines.push(format!(
            "(deny file-write* (subpath \"{}\"))",
            escape_scheme(&lexical)
        ));
        for w in &canon_writable {
            for ancestor in intermediate_ancestors_preserving_leaf(w, &lexical) {
                lines.push(format!(
                    "(deny file-write* (literal \"{}\"))",
                    escape_scheme(&ancestor)
                ));
            }
        }
        if canon != lexical {
            lines.push(format!(
                "(deny file-write* (subpath \"{}\"))",
                escape_scheme(&canon)
            ));
            for w in &canon_writable {
                for ancestor in intermediate_ancestors(w, &canon) {
                    lines.push(format!(
                        "(deny file-write* (literal \"{}\"))",
                        escape_scheme(&ancestor)
                    ));
                }
            }
        }
    }

    // Reads and metadata: order rules strictly by canonical path depth (shallowest first,
    // deny winning equal-depth ties) so deeper allows (`tree`, `session_dir`, `knowledge_ro`)
    // remain accessible beneath an unreadable `data_dir` (even when `read.allow` opens `~`)
    // while deeper denies (`read.deny`, credential files, `loads: run`) still override enclosing
    // allowed directories.
    let canon_tree = canonicalize_best_effort(&confinement.tree);
    let temporary_globs: Vec<&Path> = confinement
        .replaceable
        .iter()
        .map(|file| file.temporary.as_path())
        .collect();
    let canon_readable: Vec<PathBuf> = confinement
        .readable
        .iter()
        .map(|r| canonicalize_best_effort(r))
        .collect();
    let canon_session_dir = confinement
        .session_dir
        .as_deref()
        .map(canonicalize_best_effort);
    let mut unreadable_globs: Vec<PathBuf> = Vec::new();
    let mut canon_unreadable: Vec<PathBuf> = Vec::new();
    for u in &confinement.unreadable {
        if is_leaf_glob(u) {
            if !unreadable_globs.contains(u) {
                unreadable_globs.push(u.clone());
            }
        } else {
            canon_unreadable.push(canonicalize_best_effort(u));
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum ReadRuleKind {
        Allow = 0,
        Deny = 1,
    }

    #[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
    enum ReadRuleTarget {
        Subpath(PathBuf),
        Literal(PathBuf),
        Regex(String),
    }

    let mut read_rules: Vec<(usize, ReadRuleKind, ReadRuleTarget)> = Vec::new();
    let push_subpath = |rules: &mut Vec<(usize, ReadRuleKind, ReadRuleTarget)>,
                        kind: ReadRuleKind,
                        path: PathBuf| {
        let depth = path.components().count();
        rules.push((depth, kind, ReadRuleTarget::Subpath(path)));
    };
    let push_glob = |rules: &mut Vec<(usize, ReadRuleKind, ReadRuleTarget)>,
                     kind: ReadRuleKind,
                     glob: &Path| {
        if let (Some(parent), Some(rx)) = (glob.parent(), leaf_glob_seatbelt_regex(glob)) {
            let depth = canonicalize_best_effort(parent)
                .components()
                .count()
                .saturating_add(1);
            rules.push((depth, kind, ReadRuleTarget::Regex(rx)));
        }
    };

    push_subpath(&mut read_rules, ReadRuleKind::Allow, canon_tree.clone());
    if let Some(ref sd) = canon_session_dir {
        push_subpath(&mut read_rules, ReadRuleKind::Allow, sd.clone());
    }
    for r in &canon_readable {
        push_subpath(&mut read_rules, ReadRuleKind::Allow, r.clone());
    }
    for w in &canon_writable {
        push_subpath(&mut read_rules, ReadRuleKind::Allow, w.clone());
    }
    for target in &canon_replaceable {
        let depth = target.components().count();
        read_rules.push((
            depth,
            ReadRuleKind::Allow,
            ReadRuleTarget::Literal(target.clone()),
        ));
    }
    for glob in &temporary_globs {
        push_glob(&mut read_rules, ReadRuleKind::Allow, glob);
    }
    let mut system_places = SYSTEM_PLACES.map(PathBuf::from).to_vec();
    system_places.retain(|place| canon_unreadable.iter().any(|root| place.starts_with(root)));
    for place in &system_places {
        push_subpath(&mut read_rules, ReadRuleKind::Allow, place.clone());
    }
    for u in &canon_unreadable {
        push_subpath(&mut read_rules, ReadRuleKind::Deny, u.clone());
    }
    for glob in &unreadable_globs {
        push_glob(&mut read_rules, ReadRuleKind::Deny, glob);
    }
    read_rules.sort();
    read_rules.dedup();

    for (_, kind, target) in &read_rules {
        let verb = match kind {
            ReadRuleKind::Allow => "allow",
            ReadRuleKind::Deny => "deny",
        };
        match target {
            ReadRuleTarget::Subpath(path) => {
                let escaped = escape_scheme(path);
                lines.push(format!("({verb} file-read-data (subpath \"{escaped}\"))"));
                lines.push(format!(
                    "({verb} file-read-metadata (subpath \"{escaped}\"))"
                ));
            }
            ReadRuleTarget::Literal(path) => {
                let escaped = escape_scheme(path);
                lines.push(format!("({verb} file-read-data (literal \"{escaped}\"))"));
                lines.push(format!(
                    "({verb} file-read-metadata (literal \"{escaped}\"))"
                ));
            }
            ReadRuleTarget::Regex(rx) => {
                lines.push(format!("({verb} file-read-data (regex #\"{rx}\"))"));
                lines.push(format!("({verb} file-read-metadata (regex #\"{rx}\"))"));
            }
        }
    }

    // Collect literal paths for allowed binaries and sockets so they remain readable and
    // stat-able even under an unreadable `$HOME`, `/tmp`, or `data_dir`.
    let mut literal_allows: Vec<PathBuf> = Vec::new();
    for extra_bin in [program, confinement.helper_binary.as_deref()]
        .into_iter()
        .flatten()
    {
        if extra_bin.is_absolute() {
            let canon = canonicalize_best_effort(extra_bin);
            literal_allows.push(canon);
            if extra_bin
                != literal_allows
                    .last()
                    .map(PathBuf::as_path)
                    .unwrap_or(extra_bin)
            {
                literal_allows.push(extra_bin.to_path_buf());
            }
        }
    }
    for sock in &confinement.sockets {
        literal_allows.push(canonicalize_best_effort(sock));
    }
    for ep in &confinement.env_endpoints {
        literal_allows.push(canonicalize_best_effort(&ep.socket_path));
    }

    // Allow `file-read-metadata` on exact (`literal`) ancestor directories of every allowed
    // path so `getcwd`, `realpath`, and directory traversal succeed without exposing sibling
    // files or directory listings under `$HOME` (`file-read-data` stays denied).
    let mut traversal_ancestors: BTreeSet<PathBuf> = BTreeSet::new();
    let collect_ancestors = |target: &Path, out: &mut BTreeSet<PathBuf>| {
        let mut cur = target.parent();
        while let Some(anc) = cur {
            if anc.as_os_str().is_empty() || anc == Path::new("/") {
                break;
            }
            out.insert(anc.to_path_buf());
            cur = anc.parent();
        }
    };
    collect_ancestors(&canon_tree, &mut traversal_ancestors);
    if let Some(ref sd) = canon_session_dir {
        collect_ancestors(sd, &mut traversal_ancestors);
    }
    for r in &canon_readable {
        collect_ancestors(r, &mut traversal_ancestors);
    }
    for place in &system_places {
        collect_ancestors(place, &mut traversal_ancestors);
    }
    for w in &canon_writable {
        collect_ancestors(w, &mut traversal_ancestors);
    }
    for target in &canon_replaceable {
        collect_ancestors(target, &mut traversal_ancestors);
    }
    for lit in &literal_allows {
        collect_ancestors(lit, &mut traversal_ancestors);
    }
    for glob in &temporary_globs {
        if let Some(parent) = glob.parent() {
            let canon_parent = canonicalize_best_effort(parent);
            traversal_ancestors.insert(canon_parent.clone());
            collect_ancestors(&canon_parent, &mut traversal_ancestors);
        }
    }
    for anc in traversal_ancestors {
        lines.push(format!(
            "(allow file-read-metadata (literal \"{}\"))",
            escape_scheme(&anc)
        ));
    }

    for lit in literal_allows {
        let escaped = escape_scheme(&lit);
        lines.push(format!("(allow file-read-data (literal \"{escaped}\"))"));
        lines.push(format!(
            "(allow file-read-metadata (literal \"{escaped}\"))"
        ));
    }

    lines.join("\n") + "\n"
}

/// Wraps `(program, args)` in `/usr/bin/sandbox-exec -p <profile>`.
pub fn wrap(
    confinement: &Confinement,
    program: &Path,
    args: &[String],
) -> Result<WrappedCommand, SandboxError> {
    wrap_with_alias(confinement, program, args, None)
}

pub(crate) fn wrap_with_alias(
    confinement: &Confinement,
    program: &Path,
    args: &[String],
    cache_alias: Option<&Path>,
) -> Result<WrappedCommand, SandboxError> {
    verify_no_protected_symlink_escapes(confinement)?;
    verify_declared_paths(confinement)?;
    verify_no_nested_writable_link(&confinement.writable)?;
    let bin = PathBuf::from(SANDBOX_EXEC_BIN);
    if !bin.is_file() {
        return Err(SandboxError::Unavailable {
            backend: "seatbelt",
            reason: format!("`{SANDBOX_EXEC_BIN}` is missing"),
            remediation: "macOS confinement requires `/usr/bin/sandbox-exec`".to_string(),
        });
    }
    let mut profile = render_profile_for(confinement, Some(program));
    // Allow traversal of the link itself. All subtree grants name its fresh target.
    if let Some(alias) = cache_alias {
        profile.push_str(&format!(
            "(allow file-read-data file-read-metadata (literal \"{}\"))\n",
            escape_scheme(alias)
        ));
    }
    let mut wrapped_args = Vec::with_capacity(args.len() + 3);
    wrapped_args.push("-p".to_string());
    wrapped_args.push(profile);
    wrapped_args.push(program.to_string_lossy().into_owned());
    wrapped_args.extend(args.iter().cloned());
    let mut env = confinement.env.clone();
    if let Some(scratch) = &confinement.session_dir {
        let own = own_list_of_tools(scratch, &std::env::temp_dir());
        env.insert(TOOLS_FOUND.to_string(), own.to_string_lossy().into_owned());
    }

    Ok(WrappedCommand {
        cache: None,
        program: bin,
        args: wrapped_args,
        env,
        cwd: canonicalize_best_effort(&confinement.tree),
        backend: SandboxBackend::Seatbelt,
        cleanup_markers: Vec::new(),
    })
}

/// The list of developer tools of the box that writes in `scratch`. It starts as the one of the
/// person, in `temporary`, so that no tool asks Xcode again where it is. What is in its place
/// already stays, whatever it is: a command of the box left it there, or reads it now.
fn own_list_of_tools(scratch: &Path, temporary: &Path) -> PathBuf {
    let own = scratch.join(TOOLS_FOUND);
    let starts = || -> std::io::Result<()> {
        // A link in its place could bring any file of the person into the box.
        let mut known = open_nofollow_regular_file(&temporary.join(TOOLS_FOUND))?;
        let mut list = tempfile::NamedTempFile::new_in(scratch)?;
        std::io::copy(&mut known, &mut list)?;
        list.persist_noclobber(&own)?;
        Ok(())
    };
    // best-effort: the tools write the list that is missing.
    let _ = starts();
    own
}

fn escape_scheme(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => {}
            c => out.push(c),
        }
    }
    out
}

fn leaf_glob_seatbelt_regex(path: &Path) -> Option<String> {
    let parent = path.parent()?;
    let leaf = path.file_name()?.to_str()?;
    if !leaf.contains('*') {
        return None;
    }
    let canon_parent = canonicalize_best_effort(parent);
    let mut out = String::from("^");
    push_scheme_regex_escaped(&canon_parent.to_string_lossy(), &mut out);
    if !out.ends_with('/') {
        out.push('/');
    }
    for ch in leaf.chars() {
        if ch == '*' {
            out.push_str("[^/]*");
        } else {
            let mut buf = [0u8; 4];
            push_scheme_regex_escaped(ch.encode_utf8(&mut buf), &mut out);
        }
    }
    out.push('$');
    Some(out)
}

fn push_scheme_regex_escaped(raw: &str, out: &mut String) {
    for ch in raw.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => {}
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '.' | '+' | '*' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '^' | '$' | '|' => {
                out.push('\\');
                out.push(ch);
            }
            c => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::confinement::ReplaceableFile;
    use std::collections::BTreeMap;

    #[test]
    fn renders_localhost_port_rule_and_protected_ancestors() {
        let conf = Confinement {
            tree: PathBuf::from("/tmp/work"),
            writable: vec![PathBuf::from("/tmp/work")],
            protected: vec![PathBuf::from("/tmp/work/.yunta/config.yaml")],
            unreadable: vec![PathBuf::from("/Users/alice")],
            readable: vec![PathBuf::from("/Users/alice/.cargo")],
            network: Network::Proxy(ProxyEndpoint::LoopbackTcp {
                port: 43210,
                token: "tok".to_string(),
            }),
            sockets: vec![PathBuf::from("/tmp/s/run.sock")],
            env_endpoints: vec![],
            env: BTreeMap::new(),
            limits: Default::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: None,
            cache_templates: None,
            marker_dir: None,
        };
        let profile = render_profile(&conf);
        assert!(profile.contains("(allow network-outbound (remote ip \"localhost:43210\"))"));
        assert!(!profile.contains("127.0.0.1:43210"));
        assert!(profile.contains("(deny file-write* (literal \""));
        assert!(profile.contains("(deny file-read-data (subpath \""));
        assert!(profile.contains("(allow file-read-data (subpath \""));
    }

    #[test]
    fn default_home_yunta_data_layout_keeps_worktree_session_and_knowledge_readable_while_hiding_nested_credentials(
    ) {
        let home = PathBuf::from("/Users/alice");
        let yunta_dir = home.join(".yunta");
        let data_dir = yunta_dir.join("data");
        let tree = data_dir.join("worktrees/proj/run-1");
        let session = data_dir.join("r/run-1/s/1");
        let knowledge_ro = data_dir.join("runs/run-1/ro");
        let cargo_dir = home.join(".cargo");
        let cargo_creds = cargo_dir.join("credentials.toml");
        let conf = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone(), session.clone()],
            protected: Vec::new(),
            unreadable: vec![
                home.clone(),
                yunta_dir.clone(),
                data_dir.clone(),
                cargo_creds.clone(),
            ],
            readable: vec![
                tree.clone(),
                session.clone(),
                knowledge_ro.clone(),
                cargo_dir.clone(),
            ],
            network: Network::None,
            sockets: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: Default::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: None,
            cache_templates: None,
            marker_dir: None,
        };
        let profile = render_profile(&conf);
        let deny_yunta = profile
            .rfind("(deny file-read-data (subpath \"/Users/alice/.yunta\"))")
            .expect("yunta deny");
        let deny_data = profile
            .rfind("(deny file-read-data (subpath \"/Users/alice/.yunta/data\"))")
            .expect("data deny");
        let allow_tree = profile
            .rfind(
                "(allow file-read-data (subpath \"/Users/alice/.yunta/data/worktrees/proj/run-1\"))",
            )
            .expect("tree allow");
        let allow_session = profile
            .rfind("(allow file-read-data (subpath \"/Users/alice/.yunta/data/r/run-1/s/1\"))")
            .expect("session allow");
        let allow_ro = profile
            .rfind("(allow file-read-data (subpath \"/Users/alice/.yunta/data/runs/run-1/ro\"))")
            .expect("knowledge allow");
        assert!(allow_tree > deny_yunta && allow_tree > deny_data);
        assert!(allow_session > deny_yunta && allow_session > deny_data);
        assert!(allow_ro > deny_yunta && allow_ro > deny_data);

        let allow_cargo = profile
            .find("(allow file-read-data (subpath \"/Users/alice/.cargo\"))")
            .expect("cargo allow");
        let deny_cargo_creds = profile
            .rfind("(deny file-read-data (subpath \"/Users/alice/.cargo/credentials.toml\"))")
            .expect("cargo credentials deny");
        assert!(
            deny_cargo_creds > allow_cargo,
            "nested credential file inside readable toolchain dir must be denied last"
        );
    }

    #[test]
    fn read_allow_home_keeps_tree_session_knowledge_and_sockets_readable_while_hiding_credentials()
    {
        let home = PathBuf::from("/Users/alice");
        let yunta_dir = home.join(".yunta");
        let data_dir = yunta_dir.join("data");
        let ssh_dir = home.join(".ssh");
        let tree = data_dir.join("worktrees/proj/run-1");
        let session = data_dir.join("r/run-1/s/1");
        let knowledge_ro = data_dir.join("runs/run-1/ro");
        let sock = session.join("yunta.sock");
        let conf = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone(), session.clone()],
            protected: Vec::new(),
            unreadable: vec![yunta_dir.clone(), data_dir.clone(), ssh_dir.clone()],
            readable: vec![
                home.clone(),
                tree.clone(),
                session.clone(),
                knowledge_ro.clone(),
            ],
            network: Network::None,
            sockets: vec![sock.clone()],
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: Default::default(),
            loopback_ipc: true,
            denied_loopback_ports: vec![19001, 54321],
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: Some(session.clone()),
            cache_templates: None,
            marker_dir: None,
        };
        let profile = render_profile(&conf);
        let deny_data = profile
            .rfind("(deny file-read-data (subpath \"/Users/alice/.yunta/data\"))")
            .expect("data deny");
        let allow_tree = profile
            .rfind(
                "(allow file-read-data (subpath \"/Users/alice/.yunta/data/worktrees/proj/run-1\"))",
            )
            .expect("tree allow");
        let allow_session = profile
            .rfind("(allow file-read-data (subpath \"/Users/alice/.yunta/data/r/run-1/s/1\"))")
            .expect("session allow");
        let allow_ro = profile
            .rfind("(allow file-read-data (subpath \"/Users/alice/.yunta/data/runs/run-1/ro\"))")
            .expect("knowledge allow");
        let allow_sock = profile
            .rfind("(allow file-read-data (literal \"/Users/alice/.yunta/data/r/run-1/s/1/yunta.sock\"))")
            .expect("socket allow");
        assert!(allow_tree > deny_data);
        assert!(allow_session > deny_data);
        assert!(allow_ro > deny_data);
        assert!(allow_sock > deny_data);
        assert!(profile.contains("(deny file-read-metadata (subpath \"/Users/alice/.ssh\"))"));
        assert!(profile.contains("(deny network-outbound (remote ip \"localhost:22\"))"));
        assert!(profile.contains("(deny network-outbound (remote ip \"localhost:19001\"))"));
        assert!(profile.contains("(deny network-outbound (remote ip \"localhost:54321\"))"));
    }

    #[test]
    fn replaceable_file_opens_only_its_target_and_temporaries_and_yields_to_read_denies() {
        let home = PathBuf::from("/Users/alice");
        let target = home.join(".claude.json");
        let key_glob = home.join(".config/*.key");
        let conf = Confinement {
            tree: PathBuf::from("/tmp/tree"),
            writable: vec![PathBuf::from("/tmp/tree")],
            replaceable: vec![ReplaceableFile {
                target: target.clone(),
                temporary: home.join(".claude.json.tmp.*"),
            }],
            protected: Vec::new(),
            unreadable: vec![
                home.clone(),
                target,
                home.join(".claude.json.tmp.secret"),
                key_glob,
            ],
            readable: vec![home.join(".config")],
            network: Network::None,
            sockets: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: Default::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: None,
            cache_templates: None,
            marker_dir: None,
        };
        let profile = render_profile(&conf);
        assert!(
            profile.contains(
                "(allow file-write* (require-all (literal \"/Users/alice/.claude.json\") (vnode-type REGULAR-FILE)))"
            ),
            "{profile}"
        );
        assert!(
            profile.contains(
                "(allow file-write* (require-all (regex #\"^/Users/alice/\\.claude\\.json\\.tmp\\.[^/]*$\") (vnode-type REGULAR-FILE)))"
            ),
            "{profile}"
        );
        assert!(
            !profile.contains("(allow file-write* (subpath \"/Users/alice\"))"),
            "the target's directory must stay closed to writes:\n{profile}"
        );
        assert!(
            profile.contains("(allow file-read-metadata (literal \"/Users/alice\"))"),
            "the target's directory must stay traversable:\n{profile}"
        );
        let allow_target = profile
            .find("(allow file-read-data (literal \"/Users/alice/.claude.json\"))")
            .expect("target read allow");
        let deny_target = profile
            .rfind("(deny file-read-data (subpath \"/Users/alice/.claude.json\"))")
            .expect("target read deny");
        assert!(
            deny_target > allow_target,
            "an equal-depth read deny must follow the target's read allow:\n{profile}"
        );
        let allow_temporary = profile
            .find(
                "(allow file-read-data (regex #\"^/Users/alice/\\.claude\\.json\\.tmp\\.[^/]*$\"))",
            )
            .expect("temporary read allow");
        let deny_temporary = profile
            .rfind("(deny file-read-data (subpath \"/Users/alice/.claude.json.tmp.secret\"))")
            .expect("temporary read deny");
        assert!(
            deny_temporary > allow_temporary,
            "an equal-depth read deny must follow the temporaries' read allow:\n{profile}"
        );
        assert!(
            profile.contains(
                "(deny file-read-data (regex #\"^/Users/alice/\\.config/[^/]*\\.key$\"))"
            ),
            "unreadable leaf glob must render as a Seatbelt regex deny:\n{profile}"
        );

        let wildcard_writable = Confinement {
            writable: vec![home.join(".claude.json.tmp.*")],
            ..conf
        };
        assert!(matches!(
            wrap(&wildcard_writable, Path::new("/bin/sh"), &[]),
            Err(SandboxError::WildcardPath {
                list: "writable",
                ..
            })
        ));
    }

    /// Each writable root refuses a symbolic link at the root itself, and that rule follows every
    /// write allow: a wider root holding a narrower one, and a replaceable file's grants, come
    /// first, so neither lifts it.
    #[test]
    fn every_writable_root_refuses_a_link_at_itself_after_every_write_allow() {
        let roots = [
            PathBuf::from("/tmp/yunta-link-rule/work"),
            PathBuf::from("/tmp/yunta-link-rule/work/nested"),
            PathBuf::from("/tmp/yunta-link-rule/home/.codex/auth.lock"),
        ];
        let conf = Confinement {
            tree: roots[0].clone(),
            writable: roots.to_vec(),
            replaceable: vec![ReplaceableFile {
                target: PathBuf::from("/tmp/yunta-link-rule/home/.codex/auth.json"),
                temporary: PathBuf::from("/tmp/yunta-link-rule/home/.codex/.auth-*"),
            }],
            protected: Vec::new(),
            unreadable: Vec::new(),
            readable: Vec::new(),
            network: Network::None,
            sockets: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: Default::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: None,
            cache_templates: None,
            marker_dir: None,
        };
        let profile = render_profile(&conf);
        let last_allow = profile.rfind("(allow file-write*").expect("a write allow");
        for root in &roots {
            let rule = format!(
                "(deny file-write* (require-all (literal \"{}\") (vnode-type SYMLINK)))",
                escape_scheme(&canonicalize_best_effort(root))
            );
            let at = profile
                .find(&rule)
                .unwrap_or_else(|| panic!("{rule} is missing:\n{profile}"));
            assert!(
                at > last_allow,
                "{rule} must follow every write allow:\n{profile}"
            );
        }
    }

    #[test]
    fn escape_scheme_neutralizes_newlines_and_carriage_returns() {
        let evil = PathBuf::from("/tmp/ok\"))\n(allow default)\r(deny \"x");
        let escaped = escape_scheme(&evil);
        assert!(!escaped.contains('\n') && !escaped.contains('\r'));
        assert!(escaped.contains("\\n") && escaped.contains("\\r") && escaped.contains("\\\""));
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_protected_path_denies_lexical_location_and_wrap_refuses_escape() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let tree = tmp.path().join("tree");
        let ssh = tmp.path().join("home/.ssh");
        std::fs::create_dir_all(&tree).expect("tree");
        std::fs::create_dir_all(&ssh).expect("ssh");
        let secret = ssh.join("id_ed25519");
        std::fs::write(&secret, "SSH_SECRET").expect("secret");
        let agents_link = tree.join("AGENTS.md");
        std::os::unix::fs::symlink(&secret, &agents_link).expect("symlink");

        // Nested in-tree symlink (`sub/CLAUDE.md -> ../notes.md`) must deny both lexical and
        // canonical locations AND pin its lexical intermediate ancestor `tree/sub` against rename.
        let in_tree_target = tree.join("notes.md");
        std::fs::write(&in_tree_target, "notes").expect("notes");
        let sub_dir = tree.join("sub");
        std::fs::create_dir_all(&sub_dir).expect("sub");
        let in_tree_link = sub_dir.join("CLAUDE.md");
        std::os::unix::fs::symlink(Path::new("../notes.md"), &in_tree_link)
            .expect("in-tree symlink");

        let conf = Confinement {
            tree: tree.clone(),
            writable: vec![tree.clone()],
            protected: vec![agents_link.clone(), in_tree_link.clone()],
            unreadable: vec![tmp.path().join("home")],
            readable: vec![tree.clone()],
            network: Network::None,
            sockets: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: Default::default(),
            loopback_ipc: false,
            denied_loopback_ports: Vec::new(),
            pinned_loopback: Vec::new(),
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: None,
            cache_templates: None,
            marker_dir: None,
        };
        let profile = render_profile(&conf);
        let lexical_agents = canonicalize_parent_preserving_leaf(&agents_link);
        let lexical_claude = canonicalize_parent_preserving_leaf(&in_tree_link);
        let canon_sub = canonicalize_best_effort(&sub_dir);
        let canon_notes = canonicalize_best_effort(&in_tree_target);
        assert!(
            profile.contains(&format!(
                "(deny file-write* (subpath \"{}\"))",
                escape_scheme(&lexical_agents)
            )),
            "lexical symlink path must be write-denied:\n{profile}"
        );
        assert!(
            profile.contains(&format!(
                "(deny file-write* (subpath \"{}\"))",
                escape_scheme(&lexical_claude)
            )),
            "in-tree symlink lexical path must be write-denied:\n{profile}"
        );
        assert!(
            profile.contains(&format!(
                "(deny file-write* (literal \"{}\"))",
                escape_scheme(&canon_sub)
            )),
            "nested in-tree symlink parent dir must be pinned against rename:\n{profile}"
        );
        assert!(
            profile.contains(&format!(
                "(deny file-write* (subpath \"{}\"))",
                escape_scheme(&canon_notes)
            )),
            "in-tree symlink canonical target must be write-denied:\n{profile}"
        );
        let err = wrap(&conf, Path::new("/bin/sh"), &[])
            .expect_err("escaping symlink in protected must fail closed");
        assert!(matches!(err, SandboxError::ProtectedSymlinkEscape { .. }));

        // Multi-hop in-tree symlink chain (`chain.md -> hop.md -> notes.md`) and bounce-out
        // symlink (`bounce.md -> ../outside/back -> tree/notes.md`) must both fail closed.
        let hop_link = tree.join("hop.md");
        let chain_link = tree.join("chain.md");
        std::os::unix::fs::symlink(Path::new("notes.md"), &hop_link).expect("hop");
        std::os::unix::fs::symlink(Path::new("hop.md"), &chain_link).expect("chain");
        let multi_hop_conf = Confinement {
            protected: vec![chain_link],
            ..conf.clone()
        };
        assert!(matches!(
            wrap(&multi_hop_conf, Path::new("/bin/sh"), &[]),
            Err(SandboxError::ProtectedSymlinkEscape { .. })
        ));

        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).expect("outside");
        let outside_back = outside.join("back");
        std::os::unix::fs::symlink(&in_tree_target, &outside_back).expect("back");
        let bounce_link = tree.join("bounce.md");
        std::os::unix::fs::symlink(&outside_back, &bounce_link).expect("bounce");
        let bounce_conf = Confinement {
            protected: vec![bounce_link],
            ..conf.clone()
        };
        assert!(matches!(
            wrap(&bounce_conf, Path::new("/bin/sh"), &[]),
            Err(SandboxError::ProtectedSymlinkEscape { .. })
        ));

        // Lexical `..` collapse hijacks (`escape/../notes.md` where `escape -> dir_a/sub` is
        // a writable symlink, and transient exit `../tree/notes.md`) must both fail closed.
        let dir_a_sub = tree.join("dir_a/sub");
        std::fs::create_dir_all(&dir_a_sub).expect("dir_a/sub");
        std::fs::write(tree.join("dir_a/notes.md"), "real-target").expect("dir_a/notes");
        let escape_dir_link = tree.join("escape");
        std::os::unix::fs::symlink(Path::new("dir_a/sub"), &escape_dir_link).expect("escape");
        let dotdot_hijack = tree.join("hijack.md");
        std::os::unix::fs::symlink(Path::new("escape/../notes.md"), &dotdot_hijack)
            .expect("dotdot hijack");
        let dotdot_conf = Confinement {
            protected: vec![dotdot_hijack],
            ..conf.clone()
        };
        assert!(matches!(
            wrap(&dotdot_conf, Path::new("/bin/sh"), &[]),
            Err(SandboxError::ProtectedSymlinkEscape { .. })
        ));

        let transient_exit = tree.join("transient.md");
        std::os::unix::fs::symlink(Path::new("../tree/notes.md"), &transient_exit)
            .expect("transient exit");
        let transient_conf = Confinement {
            protected: vec![transient_exit],
            ..conf.clone()
        };
        assert!(matches!(
            wrap(&transient_conf, Path::new("/bin/sh"), &[]),
            Err(SandboxError::ProtectedSymlinkEscape { .. })
        ));

        // Real unpinned intermediate directory with trailing `..` (`dir_a/../notes.md` and
        // absolute `<canon_tree>/dir_a/../notes.md`) must also fail closed so the confined
        // process cannot rename `dir_a` and replace it with a symlink at runtime.
        let real_dir_dotdot = tree.join("real-dir-dotdot.md");
        std::os::unix::fs::symlink(Path::new("dir_a/../notes.md"), &real_dir_dotdot)
            .expect("real_dir_dotdot");
        let real_dir_conf = Confinement {
            protected: vec![real_dir_dotdot],
            ..conf.clone()
        };
        assert!(matches!(
            wrap(&real_dir_conf, Path::new("/bin/sh"), &[]),
            Err(SandboxError::ProtectedSymlinkEscape { .. })
        ));

        let canon_tree = std::fs::canonicalize(&tree).expect("canon tree");
        let abs_dir_dotdot = tree.join("abs-dir-dotdot.md");
        std::os::unix::fs::symlink(canon_tree.join("dir_a/../notes.md"), &abs_dir_dotdot)
            .expect("abs_dir_dotdot");
        let abs_dir_conf = Confinement {
            protected: vec![abs_dir_dotdot],
            ..conf.clone()
        };
        assert!(matches!(
            wrap(&abs_dir_conf, Path::new("/bin/sh"), &[]),
            Err(SandboxError::ProtectedSymlinkEscape { .. })
        ));

        // Raw `..` in `confinement.protected` must fail closed even when spelled through a
        // host symlink alias to `tree` (before `relative_path_within_root` normalizes `..`).
        let tree_alias = tmp.path().join("tree-alias");
        std::os::unix::fs::symlink(&canon_tree, &tree_alias).expect("tree_alias");
        let alias_dotdot_conf = Confinement {
            tree: canon_tree.clone(),
            writable: vec![canon_tree.clone()],
            protected: vec![tree_alias.join("escape/../notes.md")],
            ..conf.clone()
        };
        assert!(matches!(
            wrap(&alias_dotdot_conf, Path::new("/bin/sh"), &[]),
            Err(SandboxError::ProtectedSymlinkEscape { .. })
        ));

        // On case-insensitive macOS APFS, a direct single-hop in-tree symlink whose target
        // differs only by case (`Notes.md` -> `notes.md`) must stay accepted via inode match.
        let probe_upper = tree.join("NOTES.MD");
        if std::fs::symlink_metadata(&probe_upper).is_ok() {
            let case_link = tree.join("case-alias.md");
            std::os::unix::fs::symlink(Path::new("Notes.md"), &case_link).expect("case link");
            let case_conf = Confinement {
                protected: vec![case_link],
                ..conf
            };
            assert!(
                wrap(&case_conf, Path::new("/bin/sh"), &[]).is_ok(),
                "case-only in-tree single-hop symlink must stay permitted on case-insensitive APFS"
            );
        }
    }

    #[test]
    fn pinned_loopback_allows_exact_port_and_never_overrides_denied_ports() {
        let base = Confinement {
            tree: PathBuf::from("/tmp/work"),
            writable: vec![PathBuf::from("/tmp/work")],
            protected: Vec::new(),
            unreadable: Vec::new(),
            readable: Vec::new(),
            network: Network::None,
            sockets: Vec::new(),
            env_endpoints: Vec::new(),
            env: BTreeMap::new(),
            limits: crate::confinement::ResourceLimits::default(),
            loopback_ipc: false,
            denied_loopback_ports: vec![19000],
            pinned_loopback: vec![
                crate::confinement::PinnedLoopbackEndpoint {
                    port: 18787,
                    socket_path: None,
                },
                crate::confinement::PinnedLoopbackEndpoint {
                    port: 19000,
                    socket_path: None,
                },
            ],
            readonly_file_overlays: Vec::new(),
            replaceable: Vec::new(),
            external: false,
            helper_binary: None,
            session_dir: None,
            cache_templates: None,
            marker_dir: None,
        };
        let strict = render_profile(&base);
        assert!(strict.contains("(allow network-outbound (remote ip \"localhost:18787\"))"));
        assert!(!strict.contains("localhost:19000"));

        // Under `loopback_ipc: true`, a pinned port (8080) is exempted from static well-known
        // port denies, while `denied_loopback_ports` (19000) stays unconditionally denied.
        let ipc = Confinement {
            loopback_ipc: true,
            pinned_loopback: vec![
                crate::confinement::PinnedLoopbackEndpoint {
                    port: 8080,
                    socket_path: None,
                },
                crate::confinement::PinnedLoopbackEndpoint {
                    port: 19000,
                    socket_path: None,
                },
            ],
            ..base
        };
        let ipc_profile = render_profile(&ipc);
        assert!(!ipc_profile.contains("(deny network-outbound (remote ip \"localhost:8080\"))"));
        assert!(ipc_profile.contains("(deny network-outbound (remote ip \"localhost:5432\"))"));
        assert!(ipc_profile.contains("(deny network-outbound (remote ip \"localhost:19000\"))"));
    }

    /// The daemon copies the person's list of developer tools into a box. A command that ran before
    /// can leave a link to a file of the person at either end of the copy.
    #[cfg(unix)]
    #[test]
    fn the_list_of_tools_of_a_box_follows_no_link() {
        use std::os::unix::fs::symlink;
        let [scratch, person] = [(); 2].map(|()| tempfile::tempdir().unwrap());
        let theirs = person.path().join(TOOLS_FOUND);
        std::fs::write(&theirs, "git").unwrap();
        let own = own_list_of_tools(scratch.path(), person.path());
        assert!(own.starts_with(scratch.path()));
        assert_eq!(std::fs::read_to_string(&own).unwrap(), "git");

        let notes = person.path().join("notes");
        std::fs::write(&notes, "private").unwrap();
        std::fs::remove_file(&own).unwrap();
        symlink(&notes, &own).unwrap();
        own_list_of_tools(scratch.path(), person.path());
        assert_eq!(std::fs::read_to_string(&notes).unwrap(), "private");

        for list in [&own, &theirs] {
            std::fs::remove_file(list).unwrap();
        }
        symlink(&notes, &theirs).unwrap();
        own_list_of_tools(scratch.path(), person.path());
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0);
    }
}
