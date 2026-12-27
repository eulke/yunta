//! Why a box refuses something, and what the person and the agent read of it.
//!
//! A program that meets a limit of its box prints `Operation not permitted`, `No such file or
//! directory` or nothing at all, and none of them says that a rule decided it. So every rule that
//! refuses carries the [`Limit`] it holds. macOS writes it to the log of the system with each
//! refusal, beside the [`Confinement::name`] of the box.
//!
//! [`explain`] says it beside the output of a command that failed. It asks the three that know:
//! the log of macOS, the proxy, for the hosts it did not open, and the output itself, for a path
//! that the box hides. The log takes a few seconds to answer, so it is asked only when the output
//! has the words that a refusal leaves, and not after every test that fails. Linux keeps no log of
//! this, and there the words alone say which limit it was.
//!
//! It never says whether something is at a hidden path: that is what the box keeps to itself.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::confinement::{
    canonicalize_best_effort, is_leaf_glob, leaf_glob_matches, Confinement, Network,
};
use crate::proxy::{ProxyDenial, ProxyDenialReason, ProxyStats};

/// What a rule of a box holds back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Limit {
    /// A write outside the folders of the box.
    Write,
    /// A write to a file inside those folders that the run protects.
    Protected,
    /// A path the box does not see. It answers that it does not exist.
    Hidden,
    /// A symbolic link in the place of a writable folder, which the next box would follow.
    Link,
    /// The network, this machine's own ports and sockets included.
    Network,
    /// A process that is not of the box.
    Process,
    /// A service or an operation of the system.
    System,
}

impl Limit {
    pub const ALL: [Self; 7] = [
        Self::Write,
        Self::Protected,
        Self::Hidden,
        Self::Link,
        Self::Network,
        Self::Process,
        Self::System,
    ];

    /// The word for it in the rules of a box and in the log of the system.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::Write => "write",
            Self::Protected => "protected",
            Self::Hidden => "hidden",
            Self::Link => "link",
            Self::Network => "network",
            Self::Process => "process",
            Self::System => "system",
        }
    }
}

/// One thing that a box refused, in the order they are told: first what a person can act on.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Refusal {
    /// A write outside the folders of the box, with its path where the system says it.
    Write(Option<PathBuf>),
    Protected(PathBuf),
    /// A host that the proxy did not open.
    Host(String, ProxyDenialReason),
    /// The address of a host, asked without the proxy.
    Address,
    /// A server on this machine, on this port or on any.
    Server(Option<u16>),
    /// A connection to this port, of this machine or of another, without the proxy.
    Port(u16),
    /// A connection to the socket of another program.
    Socket(PathBuf),
    /// Something that this device was asked to do.
    Device(PathBuf),
    /// A process that is not of the box.
    Process,
    Hidden(PathBuf),
    /// A service or a driver of the system, which a person can open by its name.
    Service(String),
    /// Another operation of the system, and what it was about.
    System(String),
}

/// Words of a program that ran into a limit of its box on macOS, in lower case. A program can also
/// print them for reasons of its own, so they only say that asking is worth the time.
const WORDS_OF_A_REFUSAL: [&str; 10] = [
    "not permitted",
    "permission",
    "resolve host",
    "servname",
    "enotfound",
    "no such host",
    "unknownhost",
    "lookup address",
    "connection invalid",
    "sandbox",
];

/// Words that Linux answers inside a box to a write outside its folders.
const WORDS_OF_A_READ_ONLY_PLACE: [&str; 2] = ["read-only file system", "erofs"];

/// Words that Linux answers inside a box to a program that looks for another machine.
const WORDS_OF_NO_NETWORK: [&str; 7] = [
    "network is unreachable",
    "enetunreach",
    "name resolution",
    "name or service not known",
    "resolve host",
    "eai_again",
    "no such host",
];

/// How many refusals are told: an agent acts on the first ones, and the rest are often the same
/// thing tried again.
const TOLD: usize = 6;

/// How many of the paths that a program printed are looked up. Each one asks the disk a few times,
/// and a test run that fails can print thousands; the first ones are about what went wrong first.
const PATHS_LOOKED_UP: usize = 500;

/// How long the log of macOS may take. It answers in one to four seconds on a busy machine, and
/// whoever reads the output of a failed command waits for this.
const LOG_TIME_LIMIT: Duration = Duration::from_secs(10);

/// What the box refused to a command that failed after `ran_for`, as a text to go below its
/// `output`. `None` when nothing says that the box refused something.
pub async fn explain(
    confinement: &Confinement,
    ran_for: Duration,
    output: &str,
    proxy: Option<&ProxyStats>,
) -> Option<String> {
    if confinement.external {
        return None;
    }
    let mut refused: BTreeSet<Refusal> = proxy
        .into_iter()
        .flat_map(|stats| &stats.denied_targets)
        .filter_map(of_the_proxy)
        .collect();
    refused.extend(
        hidden_paths(confinement, output)
            .into_iter()
            .map(Refusal::Hidden),
    );
    refused.extend(of_the_system(confinement.name(), ran_for, output).await);
    told(refused, confinement)
}

/// What the system says that it refused: macOS in its log, Linux only in what the program printed.
async fn of_the_system(name: &str, ran_for: Duration, output: &str) -> Vec<Refusal> {
    let low = output.to_ascii_lowercase();
    let says = |words: &[&str]| words.iter().any(|word| low.contains(word));
    let mut refused = Vec::new();
    if cfg!(target_os = "macos") {
        if says(&WORDS_OF_A_REFUSAL) {
            let asked = tokio::time::timeout(LOG_TIME_LIMIT, log_of(name, ran_for)).await;
            refused.extend(of_the_log(&asked.unwrap_or_default(), name));
        }
        return refused;
    }
    if says(&WORDS_OF_A_READ_ONLY_PLACE) {
        refused.push(Refusal::Write(None));
    }
    if says(&WORDS_OF_NO_NETWORK) {
        refused.push(Refusal::Address);
    }
    refused
}

/// What the log of macOS has of the box `name` since a command that ran for `ran_for` started.
async fn log_of(name: &str, ran_for: Duration) -> String {
    let Ok(started) = jiff::Timestamp::now().checked_sub(ran_for) else {
        return String::new();
    };
    let about = format!(
        "subsystem == \"com.apple.sandbox.reporting\" AND eventMessage CONTAINS \"{name}\" \
         AND NOT eventMessage ENDSWITH \" {}\"",
        Limit::Hidden.word()
    );
    let output = tokio::process::Command::new("/usr/bin/log")
        .args(["show", "--style", "ndjson", "--start"])
        .arg(started.strftime("%Y-%m-%d %H:%M:%S+0000").to_string())
        .args(["--predicate", &about])
        .env_clear()
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await;
    output.map_or_else(
        |_| String::new(),
        |output| String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

/// Reads the refusals of the box `name` in the lines of the log, one JSON object in each.
fn of_the_log(lines: &str, name: &str) -> Vec<Refusal> {
    lines
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|entry| of_a_report(entry.get("eventMessage")?.as_str()?, name))
        .collect()
}

/// Reads one report: `Sandbox: sh(20743) deny(1) file-write-create /etc/x`, and in a line of its
/// own the name of the box and the word of the limit. One that stands for others that say the same
/// has their number before it.
fn of_a_report(report: &str, name: &str) -> Option<Refusal> {
    let (what, named) = report.rsplit_once('\n')?;
    let word = named.trim().strip_prefix(name)?.trim();
    let limit = Limit::ALL.into_iter().find(|limit| limit.word() == word)?;
    let (_, asked) = what.split_once(" deny(")?;
    let (operation, target) = asked.split_once(") ")?.1.split_once(' ')?;
    let port = || {
        target
            .rsplit_once(':')
            .and_then(|(_, port)| port.parse().ok())
    };
    Some(match limit {
        Limit::Write | Limit::System if target.starts_with("/dev/") => {
            Refusal::Device(target.into())
        }
        Limit::Write | Limit::Link => Refusal::Write(Some(target.into())),
        Limit::Protected => Refusal::Protected(target.into()),
        Limit::Hidden => Refusal::Hidden(target.into()),
        Limit::Process => Refusal::Process,
        Limit::Network if target.ends_with("/mDNSResponder") => Refusal::Address,
        Limit::Network if target.starts_with('/') => Refusal::Socket(target.into()),
        Limit::Network if operation == "network-outbound" => Refusal::Port(port()?),
        Limit::Network => Refusal::Server(port().filter(|port| *port != 0)),
        Limit::System => match operation {
            "mach-lookup" | "mach-register" | "iokit-open-user-client" => {
                Refusal::Service(target.trim_end_matches(" (xpc)").to_string())
            }
            _ => Refusal::System(format!("{operation} {target}")),
        },
    })
}

/// What the proxy refused. A host that did not answer, or a client with no password, is no limit
/// of the box.
fn of_the_proxy(denial: &ProxyDenial) -> Option<Refusal> {
    match denial.reason {
        ProxyDenialReason::HostNotAllowed
        | ProxyDenialReason::PolicyDeniedHost
        | ProxyDenialReason::PrivateOrLoopbackForbidden
        | ProxyDenialReason::NonStandardPortForbidden
        | ProxyDenialReason::DeniedLoopbackPort => {
            Some(Refusal::Host(denial.host.clone()?, denial.reason))
        }
        ProxyDenialReason::UpstreamProxyError
        | ProxyDenialReason::UpstreamConnectFailed
        | ProxyDenialReason::DnsResolutionFailed
        | ProxyDenialReason::MalformedTarget
        | ProxyDenialReason::AuthRequired
        | ProxyDenialReason::ConcurrencyLimit => None,
    }
}

/// The paths in `output` that the box hides: the program found nothing there, whatever there is.
fn hidden_paths(confinement: &Confinement, output: &str) -> BTreeSet<PathBuf> {
    let ends_a_path = |c: char| c.is_whitespace() || "\"'`<>|;,()[]{}=".contains(c);
    let mut named = BTreeSet::new();
    let printed = output
        .split(ends_a_path)
        .map(|word| word.trim_end_matches([':', '.']))
        .filter(|word| word.len() > 1 && word.starts_with('/') && !word.starts_with("//"))
        .filter(|word| named.insert(*word));
    let sight = Sight::of(confinement);
    printed
        .take(PATHS_LOOKED_UP)
        .map(PathBuf::from)
        .filter(|path| sight.hides(path))
        .collect()
}

/// The rules of a box about what it sees, each at the place where its links lead.
struct Sight {
    shown: Vec<PathBuf>,
    hidden: Vec<PathBuf>,
}

impl Sight {
    fn of(confinement: &Confinement) -> Self {
        let in_place = |rule: &PathBuf| match (rule.parent(), rule.file_name()) {
            (Some(folder), Some(glob)) if is_leaf_glob(rule) => {
                canonicalize_best_effort(folder).join(glob)
            }
            _ => canonicalize_best_effort(rule),
        };
        let shown = confinement.readable.iter().chain(&confinement.writable);
        Self {
            shown: shown.map(in_place).collect(),
            hidden: confinement.unreadable.iter().map(in_place).collect(),
        }
    }

    /// Whether the box hides `path`: the nearest of its rules decides, and hiding wins a tie.
    fn hides(&self, path: &Path) -> bool {
        let path = canonicalize_best_effort(path);
        let nearest = |rules: &[PathBuf]| {
            rules
                .iter()
                .filter(|rule| covers(rule, &path))
                .map(|rule| rule.components().count())
                .max()
        };
        let (shown, hidden) = (nearest(&self.shown), nearest(&self.hidden));
        (hidden.is_some() && hidden >= shown) || (shown.is_none() && is_temporary_of_all(&path))
    }
}

/// Whether `path` is in a temporary folder that every program shares. A box of Linux has empty
/// ones of its own in their place.
fn is_temporary_of_all(path: &Path) -> bool {
    cfg!(target_os = "macos")
        && crate::seatbelt::TEMPORARY_OF_ALL
            .iter()
            .any(|root| path.starts_with(root))
}

/// Whether `rule`, a path or a leaf glob, is about `path` or a folder that holds it.
fn covers(rule: &Path, path: &Path) -> bool {
    if !is_leaf_glob(rule) {
        return path.starts_with(rule);
    }
    let (Some(folder), Some(glob)) = (
        rule.parent(),
        rule.file_name().and_then(|name| name.to_str()),
    ) else {
        return false;
    };
    path.strip_prefix(folder)
        .ok()
        .and_then(|rest| rest.components().next()?.as_os_str().to_str())
        .is_some_and(|name| leaf_glob_matches(glob, name))
}

/// The text for whoever reads the output. A service of the system is told only when nothing else
/// was refused: common programs ask for many, and go on without them.
fn told(refused: BTreeSet<Refusal>, confinement: &Confinement) -> Option<String> {
    let services = refused
        .iter()
        .take_while(|refusal| !matches!(refusal, Refusal::Service(_) | Refusal::System(_)))
        .count();
    let count = if services == 0 {
        refused.len()
    } else {
        services
    };
    if count == 0 {
        return None;
    }
    let mut text = "While the command ran, the sandbox refused this. It may not be why the \
                    command failed.\n"
        .to_string();
    for refusal in refused.iter().take(count.min(TOLD)) {
        text.push_str(&format!("- {}\n", refusal.sentence(confinement)));
    }
    if count > TOLD {
        text.push_str(&format!("- {} more.\n", count - TOLD));
    }
    Some(text)
}

impl Refusal {
    /// What was refused, and what opens it.
    fn sentence(&self, confinement: &Confinement) -> String {
        const OPENS_HOSTS: &str = "`network` of the step or the command opens hosts.";
        const OPENS_PORTS: &str = "`network: [localhost]` opens the ports of this machine.";
        const OPENS_THE_SYSTEM: &str = "A person opens it with `permissions.system.allow`.";
        let places = confinement.places_it_writes();
        let other_hosts = match confinement.network {
            Network::None => OPENS_HOSTS,
            Network::Proxy(_) => "Other hosts are behind the proxy of `HTTPS_PROXY`.",
        };
        match self {
            Self::Write(Some(path)) => {
                format!("A write to `{}`. It writes {places}.", path.display())
            }
            Self::Write(None) => format!("A write outside its folders. It writes {places}."),
            Self::Protected(path) => {
                format!("A change to `{}`, which the run protects.", path.display())
            }
            Self::Host(host, reason) => match reason {
                ProxyDenialReason::PolicyDeniedHost => {
                    format!("A connection to `{host}`, which the organization denies.")
                }
                ProxyDenialReason::PrivateOrLoopbackForbidden
                | ProxyDenialReason::DeniedLoopbackPort => {
                    format!("A connection to `{host}`, a private address. {OPENS_PORTS}")
                }
                ProxyDenialReason::NonStandardPortForbidden => {
                    format!("A connection to `{host}` on a port that is not 443 or 80.")
                }
                _ => format!("A connection to `{host}`. {OPENS_HOSTS}"),
            },
            Self::Address if confinement.network == Network::None => {
                format!("The address of a host. {OPENS_HOSTS}")
            }
            Self::Address => "The address of a host, for a program that does not use the proxy of \
                              `HTTPS_PROXY`. Every host is behind it."
                .to_string(),
            Self::Server(port) => {
                let port = port.map_or_else(String::new, |port| format!(" on port {port}"));
                format!("A server{port}. {OPENS_PORTS}")
            }
            Self::Port(port) if confinement.loopback_ipc => format!(
                "A connection to port {port}. Another program had it when the command started, or \
                 it is of another machine. {other_hosts}"
            ),
            Self::Port(port) => {
                format!("A connection to port {port}. {OPENS_PORTS} {other_hosts}")
            }
            Self::Socket(path) => {
                format!(
                    "A connection to `{}`, a socket of another program. {OPENS_THE_SYSTEM}",
                    path.display()
                )
            }
            Self::Device(path) => {
                format!("`{}`, a device. {OPENS_THE_SYSTEM}", path.display())
            }
            Self::Process => "A signal to a process that it did not start.".to_string(),
            Self::Hidden(path) => {
                let instead = if is_temporary_of_all(&canonicalize_best_effort(path)) {
                    "`$TMPDIR` is its temporary folder."
                } else {
                    "`permissions.read.allow` opens a path that keeps no credentials."
                };
                format!(
                    "`{}`, which is hidden and answers that it does not exist. {instead}",
                    path.display()
                )
            }
            Self::Service(name) => {
                format!("`{name}`, a service of the system. {OPENS_THE_SYSTEM}")
            }
            Self::System(asked) => format!("`{asked}`, an operation of the system."),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::confinement::{tests::writable_box, ProxyEndpoint};

    /// The words are those macOS writes, one report of each kind that a box gives.
    #[test]
    fn each_report_of_the_system_is_read_as_what_was_refused() {
        let read = |report: &str, word: &str| {
            let said = format!("Sandbox: {report}\none {word}");
            let line = serde_json::json!({ "eventMessage": said }).to_string();
            of_the_log(&format!("a line of another kind\n{line}\n"), "one")
        };
        let of_python = |rest: &str| format!("Python(81930) deny(1) {rest}");
        for (report, word, refused) in [
            (
                "bash(81921) deny(1) file-write-create /opt/a b/c".to_string(),
                "write",
                Refusal::Write(Some("/opt/a b/c".into())),
            ),
            (
                "3 duplicate reports for Sandbox: mv(1) deny(1) file-write-unlink /w/AGENTS.md"
                    .into(),
                "protected",
                Refusal::Protected("/w/AGENTS.md".into()),
            ),
            (
                of_python("network-bind local:*:3000"),
                "network",
                Refusal::Server(Some(3000)),
            ),
            (
                of_python("network-bind local:*:0"),
                "network",
                Refusal::Server(None),
            ),
            (
                of_python("network-outbound remote:*:5432"),
                "network",
                Refusal::Port(5432),
            ),
            (
                of_python("network-outbound /private/var/run/mDNSResponder"),
                "network",
                Refusal::Address,
            ),
            (
                of_python("network-outbound /private/var/run/usbmuxd"),
                "network",
                Refusal::Socket("/private/var/run/usbmuxd".into()),
            ),
            (
                of_python("signal pgrp [zsh(81848)] signum:15"),
                "process",
                Refusal::Process,
            ),
            (
                of_python("mach-lookup com.apple.pasteboard.1"),
                "system",
                Refusal::Service("com.apple.pasteboard.1".into()),
            ),
            (
                of_python("mach-lookup com.apple.MTLCompilerService (xpc)"),
                "system",
                Refusal::Service("com.apple.MTLCompilerService".into()),
            ),
            (
                of_python("iokit-open-user-client AGXDeviceUserClient"),
                "system",
                Refusal::Service("AGXDeviceUserClient".into()),
            ),
            (
                of_python("file-ioctl /dev/cu.usbserial-10"),
                "system",
                Refusal::Device("/dev/cu.usbserial-10".into()),
            ),
            (
                of_python("appleevent-send com.apple.finder"),
                "system",
                Refusal::System("appleevent-send com.apple.finder".into()),
            ),
        ] {
            assert_eq!(read(&report, word), [refused], "{report}");
        }
        let of_another = "Sandbox: sh(1) deny(1) file-write-create /x\ntwo write";
        assert_eq!(of_a_report(of_another, "one"), None);
    }

    /// One command meets three limits of a real box, and the log names each of them.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn the_log_of_the_system_says_what_a_box_refused() {
        if std::fs::read_dir("/private/var/db/diagnostics").is_err() {
            eprintln!("skipped: this account may not read the log of the system");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let tree = root.join("w");
        std::fs::create_dir(&tree).unwrap();
        let mut plain = writable_box(&tree, vec![tree.clone()]);
        plain.readable = vec![root.clone()];
        plain.protected = vec![tree.join("AGENTS.md")];
        let mark = crate::process::ProcessMark::new(&root, "refused");
        let env = &mut plain.env;
        env.insert("YUNTA_SESSION".to_string(), mark.to_string());
        let script = "echo x > ../outside; echo x > AGENTS.md; /usr/bin/nc -z 127.0.0.1 39171";
        let started = std::time::Instant::now();
        let args = ["-c".to_string(), script.to_string()];
        let wrapped = crate::confinement::wrap_command(&plain, Path::new("/bin/sh"), &args);
        let mut child = crate::process::ConfinedChild::spawn(wrapped.unwrap(), mark).unwrap();
        assert_ne!(child.wait_exit_code().await, Some(0));

        let name = plain.name();
        let refused = of_the_log(&log_of(name, started.elapsed()).await, name);
        for expected in [
            Refusal::Write(Some(root.join("outside"))),
            Refusal::Protected(tree.join("AGENTS.md")),
            Refusal::Port(39171),
        ] {
            assert!(
                refused.contains(&expected),
                "{expected:?} not in {refused:?}"
            );
        }
    }

    /// Linux keeps no log of this, and the words of the program say which limit it was.
    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn the_words_of_a_program_say_which_limit_it_met() {
        let plain = writable_box(Path::new("/w"), vec!["/w".into()]);
        for (output, told) in [
            (
                "touch: cannot touch '/usr/x': Read-only file system",
                Some("A write outside its folders."),
            ),
            (
                "curl: (6) Could not resolve host: example.com",
                Some("The address of a host."),
            ),
            ("assertion failed: left == right", None),
        ] {
            let text = explain(&plain, Duration::ZERO, output, None).await;
            assert_eq!(text.is_some(), told.is_some(), "{output}: {text:?}");
            assert!(text.unwrap_or_default().contains(told.unwrap_or_default()));
        }
    }

    /// The nearest rule says whether a path is hidden, and only those the output names are told.
    #[test]
    fn a_hidden_path_is_told_when_the_output_names_it() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let home = root.join("home");
        let mut plain = writable_box(&root.join("w"), vec![root.join("w")]);
        plain.unreadable = vec![
            home.clone(),
            root.join("open/*.key"),
            home.join(".tool/token"),
        ];
        plain.readable = vec![home.join(".tool"), root.join("open")];
        let output = format!(
            "cat: {home}/.netrc: No such file or directory\n\
             open '{home}/.tool/token', '{home}/.tool/version' or '{root}/open/a.key'.\n\
             see https://example.com/x, {root}/open/b.txt and {root}/w/main.rs:3:7",
            home = home.display(),
            root = root.display(),
        );
        let hidden = [
            home.join(".netrc"),
            home.join(".tool/token"),
            root.join("open/a.key"),
        ];
        assert_eq!(hidden_paths(&plain, &output), hidden.into());

        let line = |at: usize| format!("{}/{at}\n", home.display());
        let long: String = (0..PATHS_LOOKED_UP * 2).map(line).collect();
        let first = hidden_paths(&plain, &long);
        assert_eq!(first.len(), PATHS_LOOKED_UP);
        assert!(first.contains(&home.join("0")));
    }

    /// A box that only reads the worktree, or that has no proxy, hears of none.
    #[test]
    fn a_refusal_speaks_only_of_what_this_box_has() {
        let writes = writable_box(Path::new("/w"), vec!["/w".into()]);
        let reads = writable_box(Path::new("/w"), Vec::new());
        let mut reaches_hosts = writes.clone();
        reaches_hosts.network = Network::Proxy(ProxyEndpoint::LoopbackTcp {
            port: 1,
            token: String::new(),
        });
        let (write, port) = (Refusal::Write(None), Refusal::Port(5432));
        for (refusal, of, said) in [
            (&write, &writes, "It writes in the worktree and `$TMPDIR`."),
            (
                &write,
                &reads,
                "It writes in `$TMPDIR`, and not in the worktree.",
            ),
            (
                &port,
                &writes,
                "`network` of the step or the command opens hosts.",
            ),
            (&port, &reaches_hosts, "behind the proxy of `HTTPS_PROXY`."),
        ] {
            let sentence = refusal.sentence(of);
            assert!(sentence.ends_with(said), "{sentence}");
        }
    }

    /// The text says what opens each thing, the same thing once, and a service of the system only
    /// when it is all there is.
    #[test]
    fn the_text_says_what_was_refused_and_what_opens_it() {
        let plain = writable_box(Path::new("/w"), vec!["/w".into()]);
        let service = Refusal::Service("com.apple.lsd.modifydb".into());
        let refused = |host: &str| {
            of_the_proxy(&ProxyDenial {
                host: Some(host.into()),
                port: Some(443),
                reason: ProxyDenialReason::HostNotAllowed,
            })
        };
        let mut all: BTreeSet<Refusal> = [service.clone(), Refusal::Server(Some(3000))].into();
        all.extend(refused("crates.io"));
        let text = told(all, &plain).unwrap();
        let lines: Vec<&str> = text.lines().skip(1).collect();
        assert_eq!(
            lines,
            [
                "- A connection to `crates.io`. `network` of the step or the command opens hosts.",
                "- A server on port 3000. `network: [localhost]` opens the ports of this machine.",
            ]
        );
        assert!(told([service].into(), &plain)
            .unwrap()
            .contains("com.apple.lsd.modifydb"));
        assert_eq!(told(BTreeSet::new(), &plain), None);
        let many = (1..=9).map(|port| Refusal::Server(Some(port))).collect();
        assert!(told(many, &plain).unwrap().ends_with("- 3 more.\n"));
        let late = ProxyDenial {
            host: Some("crates.io".into()),
            port: Some(443),
            reason: ProxyDenialReason::UpstreamConnectFailed,
        };
        assert_eq!(of_the_proxy(&late), None);
    }
}
