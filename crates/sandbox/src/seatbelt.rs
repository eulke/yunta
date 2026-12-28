//! macOS confinement: `/usr/bin/sandbox-exec -D BOX=<name> -p <profile>`.
//!
//! A profile is closed: what no rule opens is refused. `seatbelt/system.sbpl` holds what every box
//! may do with macOS itself, and the words the other rules are written with. This module appends
//! the services, the network and the files of one box. The last rule that matches decides, and its
//! [`Limit`] is the one the system logs with the name of the box, so the order of the rules is part
//! of what they say.
//!
//! # Opening something to every box
//!
//! A tool that runs outside a box and stops inside it met a refusal, and the log of the system has
//! it: `log show --last 1m --predicate 'subsystem == "com.apple.sandbox.reporting"'`. When its limit
//! is `system`, the entry goes in `system.sbpl`, with the tool that needs it. A tool often asks for
//! more than it needs: take the entries away one at a time, and what stops nothing is refused `with
//! no-report` instead. A service that opens programs, files or connections for whoever asks is never
//! an entry, because it does so from outside the box.
//!
//! # Files
//!
//! Writable and readable entries are literal paths. A regex appears only for the temporary siblings
//! of a replaceable file, written and read beside a literal grant on its target, and for leaf globs
//! in `unreadable`. Opening the target's directory instead would let the process plant any file
//! there. Both grants hold for regular files only: a symbolic link renamed over the target would
//! send the next writer of that file, confined or not, to whatever the link names.
//!
//! Every path is granted by its canonical form, so a symbolic link standing at a writable root when
//! the next launch canonicalizes it would hand that launch a grant on whatever the link names, the
//! whole home included. Each writable root therefore carries a rule that refuses a symbolic link at
//! the root itself, created there or renamed onto it. The rules follow every write allow, so a wider
//! writable root that contains a narrower one cannot lift the narrower root's rule. Creating the
//! root as a directory or a file, and writing beneath it, stay allowed; a link beneath a root is
//! harmless, because the sandbox checks the path a write resolves to.
//!
//! A path that is hidden or protected inside a writable root is held in place with every directory
//! above it, up to the root. A rule names a path, so a file under another name is out of its rule.
//!
//! # Network
//!
//! macOS knows two hosts, `*` and `localhost`, and `localhost` is every address of this machine. A
//! box that may use local ports can therefore open a server that other machines reach, when the
//! server listens on every address: no rule tells it from one on `127.0.0.1`.
//!
//! Every box of this machine shares its ports, with each other and with the programs of the
//! person. One that may use local ports is for servers of its own, so the ports that somebody has
//! when it starts are closed to it, to connect and to listen: a database, the Docker API, a server
//! that another box left running. A program that starts to listen later can be reached.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::confinement::{
    canonicalize_best_effort, canonicalize_parent_preserving_leaf, intermediate_ancestors,
    intermediate_ancestors_preserving_leaf, is_leaf_glob, open_nofollow_regular_file,
    verify_declared_paths, verify_no_nested_writable_link, verify_no_protected_symlink_escapes,
    Confinement, Network, ProxyEndpoint, SandboxError, SystemPart, WrappedCommand,
};
use crate::ports::{ports_in_use, Port};
use crate::refusal::Limit;
use yunta_domain::launch::SandboxBackend;

/// Path to the macOS Seatbelt launcher binary.
pub const SANDBOX_EXEC_BIN: &str = "/usr/bin/sandbox-exec";

/// What macOS keeps in `/var` for its own programs, readable where a box hides the rest of
/// `/var`: the time zone, which developer tools `git` and `python3` stand for, and which shell
/// `sh` is. Without them `git` does not run, and macOS asks the person at the screen to install
/// the tools they have. All are links and tables of the system.
pub(crate) const SYSTEM_PLACES: [&str; 3] = [
    "/private/var/db/timezone",
    "/private/var/db/xcode_select_link",
    "/private/var/select",
];

/// Where every program of the person leaves what it needs for a while: copies of what they work
/// on, sockets, the work of another agent. A box has a temporary directory of its own, so it reads
/// none of this unless a rule of the person opens a place by its name.
pub(crate) const TEMPORARY_OF_ALL: [&str; 3] =
    ["/private/tmp", "/private/var/folders", "/private/var/tmp"];

/// The list where the developer tools of macOS note which program each of them is: its file in the
/// person's temporary directory, and the variable that puts it in another place. Every box has its
/// own. `git` prints an error each time it has something to note and cannot, and the person's list
/// is not for a box to write: whatever it names is what `git` runs outside.
const TOOLS_FOUND: &str = "xcrun_db";

/// What every box may do with macOS itself, and the words its other rules are written with.
const SYSTEM: &str = include_str!("seatbelt/system.sbpl");

/// The parameter of a profile that holds the name the system logs its refusals under.
const BOX: &str = "BOX";

/// The service that checks the certificate of a server for the programs that leave it to macOS,
/// as those written in Go and Swift. To check one it may fetch an address the certificate names,
/// from outside the box, so only a box with a network asks it.
const TRUST_SERVICE: &str = "com.apple.trustd.agent";

/// The rules of one box, in the order macOS reads them.
struct Profile(String);

impl Profile {
    /// Adds the rule `(verb filters...)`. A rule with no filter is about everything.
    fn rule(&mut self, verb: &str, filters: &str) {
        self.0.push('(');
        self.0.push_str(verb);
        if !filters.is_empty() {
            self.0.push(' ');
            self.0.push_str(filters);
        }
        self.0.push_str(")\n");
    }

    fn allow(&mut self, operations: &str, filters: &str) {
        self.rule(&format!("allow {operations}"), filters);
    }

    fn deny(&mut self, limit: Limit, operations: &str, filters: &str) {
        self.rule(
            &format!("deny {operations} (refused \"{}\")", limit.word()),
            filters,
        );
    }

    /// Refuses to write at `filter`, for the reason `limit`.
    fn keep(&mut self, limit: Limit, filter: &str) {
        self.rule(&format!("keep \"{}\"", limit.word()), filter);
    }

    /// Lets a program go through `link` to what it leads to, which has a rule of its own. macOS
    /// asks whether a file exists by the name it was given, so the names below are open too.
    fn follow(&mut self, link: &Path) {
        self.rule("show", &at(link));
        self.rule("cross", &below(link));
    }
}

/// `path` and everything below it.
fn below(path: &Path) -> String {
    format!("(subpath \"{}\")", escape_scheme(path))
}

/// `path` alone.
fn at(path: &Path) -> String {
    format!("(literal \"{}\")", escape_scheme(path))
}

/// Every name `glob` matches, when its leaf has a `*`.
fn matching(glob: &Path) -> Option<String> {
    leaf_glob_seatbelt_regex(glob).map(|rx| format!("(regex #\"{rx}$\")"))
}

/// Every name `glob` matches, and everything below it.
fn matching_or_below(glob: &Path) -> Option<String> {
    leaf_glob_seatbelt_regex(glob).map(|rx| format!("(regex #\"{rx}(/|$)\")"))
}

/// A port of this machine, or all of them.
fn on_this_machine(port: impl std::fmt::Display) -> String {
    format!("\"localhost:{port}\"")
}

/// Whoever has `port` of this machine.
fn port_filter(port: impl std::fmt::Display) -> String {
    format!("(remote ip {})", on_this_machine(port))
}

fn depth(path: &Path) -> usize {
    path.components().count()
}

/// The paths of a confinement by the names macOS checks, with every link followed.
struct Places {
    tree: PathBuf,
    scratch: Option<PathBuf>,
    writable: Vec<PathBuf>,
    readable: Vec<PathBuf>,
    hidden: Vec<PathBuf>,
    /// Hidden names with a `*` in their leaf, as written.
    hidden_globs: Vec<PathBuf>,
}

impl Places {
    fn of(confinement: &Confinement) -> Self {
        let real = |paths: &[PathBuf]| -> Vec<PathBuf> {
            paths.iter().map(|p| canonicalize_best_effort(p)).collect()
        };
        let readable = real(&confinement.readable);
        let (globs, whole): (Vec<PathBuf>, Vec<PathBuf>) = confinement
            .unreadable
            .iter()
            .cloned()
            .partition(|path| is_leaf_glob(path));
        let mut hidden = real(&whole);
        hidden.extend(
            TEMPORARY_OF_ALL
                .iter()
                .map(PathBuf::from)
                .filter(|place| !readable.contains(place)),
        );
        Self {
            tree: canonicalize_best_effort(&confinement.tree),
            scratch: confinement
                .session_dir
                .as_deref()
                .map(canonicalize_best_effort),
            writable: real(&confinement.writable),
            readable,
            hidden,
            hidden_globs: globs,
        }
    }

    /// The folders of the box itself.
    fn own(&self) -> impl Iterator<Item = &PathBuf> {
        std::iter::once(&self.tree).chain(&self.scratch)
    }
}

/// Renders the exact Seatbelt Scheme profile for `confinement`, on a machine where nobody listens.
pub fn render_profile(confinement: &Confinement) -> String {
    profile_of(confinement, None, &BTreeSet::new()).0
}

/// The profile of `confinement`, which may read `program`: a binary that was built inside `$HOME`
/// runs in a box that hides it. Somebody has each port of `taken`.
fn profile_of(
    confinement: &Confinement,
    program: Option<&Path>,
    taken: &BTreeSet<Port>,
) -> Profile {
    let places = Places::of(confinement);
    let mut profile = Profile(SYSTEM.to_string());
    network(&mut profile, confinement, &places, taken);
    writes(&mut profile, confinement, &places);
    reads(&mut profile, confinement, &places, program);
    system(&mut profile, confinement);
    profile
}

/// Nothing of the network, then the ports and sockets of the confinement one by one, and the
/// sockets that the box makes in its own folders. Somebody has each port of `taken`.
///
/// How a rule is written decides whether macOS holds it. With `localhost:*` open, a rule against
/// one port closes it only after a rule against every address, and with one port and one direction
/// in each rule. Written as one rule for all the ports, or as an exception of the opening, it
/// closes some and says nothing about the others.
fn network(
    profile: &mut Profile,
    confinement: &Confinement,
    places: &Places,
    taken: &BTreeSet<Port>,
) {
    if confinement.network != Network::None {
        let service = format!("(global-name \"{TRUST_SERVICE}\")");
        profile.allow("mach-lookup", &service);
    }
    let mut own_ports: BTreeSet<u16> = confinement
        .env_endpoints
        .iter()
        .filter_map(|endpoint| endpoint.loopback_port)
        .collect();
    if let Network::Proxy(ProxyEndpoint::LoopbackTcp { port, .. }) = &confinement.network {
        own_ports.insert(*port);
    }
    let pinned_ports: BTreeSet<u16> = confinement
        .pinned_loopback
        .iter()
        .map(|ep| ep.port)
        .filter(|&port| port > 0 && !confinement.denied_loopback_ports.contains(&port))
        .collect();

    if confinement.loopback_ipc {
        let any = "(local ip \"localhost:*\")";
        profile.deny(Limit::Network, "network-bind network-inbound", "");
        profile.allow("network-bind network-inbound", any);
        profile.deny(Limit::Network, "network-outbound", "(remote unix-socket)");
        profile.deny(Limit::Network, "network-outbound", "(remote ip \"*:*\")");
        profile.allow("network-outbound", &port_filter("*"));
        for port in &confinement.denied_loopback_ports {
            profile.rule("taken", &format!("ip {}", on_this_machine(port)));
        }
        for port in taken {
            let (protocol, number) = match port {
                Port::Tcp(number) => ("tcp", number),
                Port::Udp(number) => ("udp", number),
            };
            profile.rule("taken", &format!("{protocol} {}", on_this_machine(number)));
        }
    } else {
        profile.deny(Limit::Network, "network*", "");
    }
    for port in own_ports.union(&pinned_ports) {
        profile.allow("network-outbound", &port_filter(port));
    }

    // Every program of Apple tries the old log first.
    profile.rule(
        "deny network-outbound (with no-report)",
        &at(Path::new("/private/var/run/syslog")),
    );
    let endpoints = confinement.env_endpoints.iter().map(|ep| &ep.socket_path);
    for socket in endpoints.chain(&confinement.sockets) {
        profile.allow("network-outbound", &at(&canonicalize_best_effort(socket)));
    }
    for folder in places.own() {
        profile.allow(
            "network-bind network-inbound network-outbound",
            &below(folder),
        );
    }
}

/// Nothing, then the devices and the folders the box may write, less what it hides or protects
/// inside them. A path refused inside a writable folder has its parents held in place too:
/// a parent under another name would take the path out of its rule.
fn writes(profile: &mut Profile, confinement: &Confinement, places: &Places) {
    profile.deny(Limit::Write, "file-write*", "");
    for device in ["/dev/null", "/dev/zero", "/dev/tty", "/dev/dtracehelper"] {
        profile.allow("file-write*", &at(Path::new(device)));
    }
    profile.allow(
        "file-write*",
        "(literal \"/dev/ptmx\") (regex #\"^/dev/fd/\")",
    );
    profile.allow(
        "file-write*",
        "(require-all (regex #\"^/dev/ttys[0-9]+$\") (extension \"com.apple.sandbox.pty\"))",
    );

    // Shallowest first, so that a folder of the box inside a hidden place stays writable.
    let mut folders: Vec<(usize, bool, String)> = Vec::new();
    for root in &places.writable {
        folders.push((depth(root), false, below(root)));
        for hidden in &places.hidden {
            if hidden != root && hidden.starts_with(root) {
                folders.push((depth(hidden), true, below(hidden)));
                let parents = intermediate_ancestors(root, hidden);
                folders.extend(parents.iter().map(|dir| (depth(dir), true, at(dir))));
            }
        }
        for glob in &places.hidden_globs {
            let Some((parent, filter)) = glob.parent().zip(matching_or_below(glob)) else {
                continue;
            };
            let parent = canonicalize_best_effort(parent);
            if parent.starts_with(root) {
                let inside = parent.join("inside");
                folders.push((depth(&inside), true, filter));
                let parents = intermediate_ancestors(root, &inside);
                folders.extend(parents.iter().map(|dir| (depth(dir), true, at(dir))));
            }
        }
    }
    folders.sort();
    folders.dedup();
    for (_, hidden, filter) in &folders {
        if *hidden {
            profile.keep(Limit::Hidden, filter);
        } else {
            profile.allow("file-write*", filter);
        }
    }

    // A replaceable file opens its literal target and its sibling temporary names, never the
    // directory: the rename lands only on the target, and no other name can be created there.
    // `vnode-type` keeps both regular files, so neither a symbolic link nor a directory can be
    // created at those names or renamed onto them from a writable path.
    for file in &confinement.replaceable {
        let target = at(&canonicalize_best_effort(&file.target));
        for names in [Some(target), matching(&file.temporary)]
            .into_iter()
            .flatten()
        {
            profile.allow(
                "file-write*",
                &format!("(require-all {names} (vnode-type REGULAR-FILE))"),
            );
        }
    }

    for root in &places.writable {
        profile.keep(
            Limit::Link,
            &format!("(require-all {} (vnode-type SYMLINK))", at(root)),
        );
    }

    for path in &confinement.protected {
        let lexical = canonicalize_parent_preserving_leaf(path);
        let real = canonicalize_best_effort(path);
        profile.keep(Limit::Protected, &below(&lexical));
        for root in &places.writable {
            for dir in intermediate_ancestors_preserving_leaf(root, &lexical) {
                profile.keep(Limit::Protected, &at(&dir));
            }
        }
        if real != lexical {
            profile.keep(Limit::Protected, &below(&real));
            for root in &places.writable {
                for dir in intermediate_ancestors(root, &real) {
                    profile.keep(Limit::Protected, &at(&dir));
                }
            }
        }
    }
}

/// Everything, less what the box hides, shallowest first with the hidden last at one depth: the
/// tree and the scratch directory stay open beneath a hidden data directory, even when
/// `read.allow` opens `~`, and a credential stays hidden inside a folder that is open.
fn reads(
    profile: &mut Profile,
    confinement: &Confinement,
    places: &Places,
    program: Option<&Path>,
) {
    let targets: Vec<PathBuf> = confinement
        .replaceable
        .iter()
        .map(|file| canonicalize_best_effort(&file.target))
        .collect();
    let temporaries: Vec<&Path> = confinement
        .replaceable
        .iter()
        .map(|file| file.temporary.as_path())
        .collect();
    let system_places: Vec<PathBuf> = SYSTEM_PLACES
        .iter()
        .map(PathBuf::from)
        .filter(|place| places.hidden.iter().any(|root| place.starts_with(root)))
        .collect();
    let folders = || {
        places
            .own()
            .chain(&places.readable)
            .chain(&places.writable)
            .chain(&system_places)
    };

    let mut rules: Vec<(usize, bool, String)> = Vec::new();
    rules.extend(folders().map(|path| (depth(path), false, below(path))));
    rules.extend(targets.iter().map(|path| (depth(path), false, at(path))));
    rules.extend(places.hidden.iter().map(|p| (depth(p), true, below(p))));
    let shown = temporaries.iter();
    let shown = shown.map(|glob| (*glob, false, matching(glob)));
    let hidden = places.hidden_globs.iter();
    let hidden = hidden.map(|glob| (glob.as_path(), true, matching_or_below(glob)));
    for (glob, is_hidden, filter) in shown.chain(hidden) {
        if let Some((parent, filter)) = glob.parent().zip(filter) {
            let leaf = depth(&canonicalize_best_effort(parent)).saturating_add(1);
            rules.push((leaf, is_hidden, filter));
        }
    }
    rules.sort();
    rules.dedup();
    for (_, hidden, filter) in &rules {
        profile.rule(if *hidden { "hide" } else { "show" }, filter);
    }

    let mut files: Vec<PathBuf> = Vec::new();
    for binary in [program, confinement.helper_binary.as_deref()]
        .into_iter()
        .flatten()
        .filter(|binary| binary.is_absolute())
    {
        let real = canonicalize_best_effort(binary);
        if binary != real {
            files.push(binary.to_path_buf());
        }
        files.push(real);
    }
    files.extend(confinement.named_places());
    let links: Vec<PathBuf> = confinement
        .links_to_what_it_shows()
        .into_iter()
        .filter(|link| places.hidden.iter().any(|root| link.starts_with(root)))
        .collect();

    // The parents of all that is open can be crossed and not listed: `getcwd` and `realpath` ask
    // about each one.
    let siblings = temporaries.iter().filter_map(|glob| glob.parent());
    let inside: Vec<PathBuf> = siblings
        .map(|dir| canonicalize_best_effort(dir).join("inside"))
        .collect();
    let parents: BTreeSet<&Path> = folders()
        .chain(&targets)
        .chain(&files)
        .chain(&links)
        .chain(&inside)
        .flat_map(|path| path.ancestors().skip(1))
        .filter(|dir| !dir.as_os_str().is_empty() && *dir != Path::new("/"))
        .chain(TEMPORARY_OF_ALL.iter().map(Path::new))
        .collect();
    for dir in parents {
        profile.rule("cross", &at(dir));
    }
    for file in &files {
        profile.rule("show", &at(file));
    }
    for link in &links {
        profile.follow(link);
    }
    // The language of the person, which every program of Apple asks for and does without.
    profile.rule(
        "deny file-read* (with no-report)",
        "(regex #\"/\\.CFUserTextEncoding$\")",
    );
}

/// What a person lets the box use of this machine, over all that the other rules close.
fn system(profile: &mut Profile, confinement: &Confinement) {
    for place in confinement.system_paths() {
        profile.rule("use-at", &format!("\"{}\"", escape_scheme(&place)));
    }
    for part in &confinement.system {
        let SystemPart::Name(name) = part else {
            continue;
        };
        let (word, name) = name
            .strip_suffix('*')
            .map_or(("use", name.as_str()), |start| ("use-all", start));
        profile.rule(word, &format!("\"{}\"", escape_scheme(Path::new(name))));
    }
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
    let taken = if confinement.loopback_ipc {
        yunta_blocking::run(ports_in_use)?
    } else {
        BTreeSet::new()
    };
    let mut profile = profile_of(confinement, Some(program), &taken);
    if let Some(alias) = cache_alias {
        profile.follow(alias);
    }
    let mut wrapped_args = Vec::with_capacity(args.len() + 5);
    wrapped_args.push("-D".to_string());
    wrapped_args.push(format!("{BOX}={}", confinement.name()));
    wrapped_args.push("-p".to_string());
    wrapped_args.push(profile.0);
    wrapped_args.push(program.to_string_lossy().into_owned());
    wrapped_args.extend(args.iter().cloned());
    let mut env = confinement.env.clone();
    if let Some(scratch) = &confinement.session_dir {
        let own = own_list_of_tools(scratch, &std::env::temp_dir());
        env.insert(TOOLS_FOUND.to_string(), own.to_string_lossy().into_owned());
    }

    Ok(WrappedCommand {
        belongings: Vec::new(),
        program: bin,
        options: Vec::new(),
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

/// The start of a path up to a leaf that the leaf glob `path` matches.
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

    /// Whatever no rule opens is refused, and each refusal says which limit decided it.
    #[test]
    fn the_fixed_rules_close_the_default_and_name_known_limits() {
        let rules: Vec<&str> = SYSTEM
            .lines()
            .filter(|line| !line.trim_start().starts_with(';'))
            .collect();
        let rules = rules.join("\n");
        assert!(rules.contains("(deny default (refused \"system\"))"));
        assert!(!rules.contains("(allow default"));
        let named: BTreeSet<&str> = rules
            .split("(refused \"")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .collect();
        let known: BTreeSet<&str> = Limit::ALL.iter().map(|limit| limit.word()).collect();
        assert!(named.is_subset(&known), "{named:?} is not all in {known:?}");
    }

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
            system: Vec::new(),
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
            tools_home: None,
            marker_dir: None,
        };
        let profile = render_profile(&conf);
        assert!(profile.contains("(allow network-outbound (remote ip \"localhost:43210\"))"));
        assert!(!profile.contains("127.0.0.1:43210"));
        assert!(profile.contains("(keep \"protected\" (literal \""));
        assert!(profile.contains("(hide (subpath \""));
        assert!(profile.contains("(show (subpath \""));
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
            system: Vec::new(),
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
            tools_home: None,
            marker_dir: None,
        };
        let profile = render_profile(&conf);
        let deny_yunta = profile
            .rfind("(hide (subpath \"/Users/alice/.yunta\"))")
            .expect("yunta deny");
        let deny_data = profile
            .rfind("(hide (subpath \"/Users/alice/.yunta/data\"))")
            .expect("data deny");
        let allow_tree = profile
            .rfind("(show (subpath \"/Users/alice/.yunta/data/worktrees/proj/run-1\"))")
            .expect("tree allow");
        let allow_session = profile
            .rfind("(show (subpath \"/Users/alice/.yunta/data/r/run-1/s/1\"))")
            .expect("session allow");
        let allow_ro = profile
            .rfind("(show (subpath \"/Users/alice/.yunta/data/runs/run-1/ro\"))")
            .expect("knowledge allow");
        assert!(allow_tree > deny_yunta && allow_tree > deny_data);
        assert!(allow_session > deny_yunta && allow_session > deny_data);
        assert!(allow_ro > deny_yunta && allow_ro > deny_data);

        let allow_cargo = profile
            .find("(show (subpath \"/Users/alice/.cargo\"))")
            .expect("cargo allow");
        let deny_cargo_creds = profile
            .rfind("(hide (subpath \"/Users/alice/.cargo/credentials.toml\"))")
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
            system: Vec::new(),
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
            tools_home: None,
            marker_dir: None,
        };
        let profile = render_profile(&conf);
        let deny_data = profile
            .rfind("(hide (subpath \"/Users/alice/.yunta/data\"))")
            .expect("data deny");
        let allow_tree = profile
            .rfind("(show (subpath \"/Users/alice/.yunta/data/worktrees/proj/run-1\"))")
            .expect("tree allow");
        let allow_session = profile
            .rfind("(show (subpath \"/Users/alice/.yunta/data/r/run-1/s/1\"))")
            .expect("session allow");
        let allow_ro = profile
            .rfind("(show (subpath \"/Users/alice/.yunta/data/runs/run-1/ro\"))")
            .expect("knowledge allow");
        let allow_sock = profile
            .rfind("(show (literal \"/Users/alice/.yunta/data/r/run-1/s/1/yunta.sock\"))")
            .expect("socket allow");
        assert!(allow_tree > deny_data);
        assert!(allow_session > deny_data);
        assert!(allow_ro > deny_data);
        assert!(allow_sock > deny_data);
        assert!(profile.contains("(hide (subpath \"/Users/alice/.ssh\"))"));
        assert!(profile.contains("(taken ip \"localhost:19001\")"));
        assert!(profile.contains("(taken ip \"localhost:54321\")"));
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
            system: Vec::new(),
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
            tools_home: None,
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
            profile.contains("(cross (literal \"/Users/alice\"))"),
            "the target's directory must stay traversable:\n{profile}"
        );
        let allow_target = profile
            .find("(show (literal \"/Users/alice/.claude.json\"))")
            .expect("target read allow");
        let deny_target = profile
            .rfind("(hide (subpath \"/Users/alice/.claude.json\"))")
            .expect("target read deny");
        assert!(
            deny_target > allow_target,
            "an equal-depth read deny must follow the target's read allow:\n{profile}"
        );
        let allow_temporary = profile
            .find("(show (regex #\"^/Users/alice/\\.claude\\.json\\.tmp\\.[^/]*$\"))")
            .expect("temporary read allow");
        let deny_temporary = profile
            .rfind("(hide (subpath \"/Users/alice/.claude.json.tmp.secret\"))")
            .expect("temporary read deny");
        assert!(
            deny_temporary > allow_temporary,
            "an equal-depth read deny must follow the temporaries' read allow:\n{profile}"
        );
        assert!(
            profile.contains("(hide (regex #\"^/Users/alice/\\.config/[^/]*\\.key(/|$)\"))"),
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
            system: Vec::new(),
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
            tools_home: None,
            marker_dir: None,
        };
        let profile = render_profile(&conf);
        let last_allow = profile.rfind("(allow file-write*").expect("a write allow");
        for root in &roots {
            let rule = format!(
                "(keep \"link\" (require-all (literal \"{}\") (vnode-type SYMLINK)))",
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
            system: Vec::new(),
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
            tools_home: None,
            marker_dir: None,
        };
        let profile = render_profile(&conf);
        let lexical_agents = canonicalize_parent_preserving_leaf(&agents_link);
        let lexical_claude = canonicalize_parent_preserving_leaf(&in_tree_link);
        let canon_sub = canonicalize_best_effort(&sub_dir);
        let canon_notes = canonicalize_best_effort(&in_tree_target);
        assert!(
            profile.contains(&format!(
                "(keep \"protected\" (subpath \"{}\"))",
                escape_scheme(&lexical_agents)
            )),
            "lexical symlink path must be write-denied:\n{profile}"
        );
        assert!(
            profile.contains(&format!(
                "(keep \"protected\" (subpath \"{}\"))",
                escape_scheme(&lexical_claude)
            )),
            "in-tree symlink lexical path must be write-denied:\n{profile}"
        );
        assert!(
            profile.contains(&format!(
                "(keep \"protected\" (literal \"{}\"))",
                escape_scheme(&canon_sub)
            )),
            "nested in-tree symlink parent dir must be pinned against rename:\n{profile}"
        );
        assert!(
            profile.contains(&format!(
                "(keep \"protected\" (subpath \"{}\"))",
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
            system: Vec::new(),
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
            tools_home: None,
            marker_dir: None,
        };
        let strict = render_profile(&base);
        assert!(strict.contains("(allow network-outbound (remote ip \"localhost:18787\"))"));
        assert!(!strict.contains("localhost:19000"));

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
        let taken = [Port::Tcp(5432), Port::Tcp(8080)].into();
        let ipc_profile = profile_of(&ipc, None, &taken).0;
        // The last rule about a port decides whether the box reaches it.
        let last_about = |port: u16| {
            let named = format!("localhost:{port}\"");
            let mut about = ipc_profile.lines().filter(|rule| rule.contains(&named));
            about.next_back().unwrap().to_string()
        };
        assert_eq!(
            last_about(8080),
            "(allow network-outbound (remote ip \"localhost:8080\"))"
        );
        assert_eq!(last_about(5432), "(taken tcp \"localhost:5432\")");
        assert_eq!(last_about(19000), "(taken ip \"localhost:19000\")");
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
