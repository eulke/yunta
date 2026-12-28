//! Why a box refuses something, and what the person and the agent read of it.
//!
//! A program that meets a limit of its box prints `Operation not permitted`, `No such file or
//! directory` or nothing at all, and none of them says that a rule decided it. So every rule that
//! refuses carries the [`Limit`] it holds. macOS writes it to the log of the system with each
//! refusal, beside the [`Confinement::name`] of the box.
//!
//! [`explain`] says it beside the output of a command that failed. It asks the three that know:
//! the proxy, for the hosts it did not open, the output itself, for what its words name, and the
//! log of macOS, for the rest. The log takes a few seconds to answer, so it is asked only when the
//! output has the words that a refusal leaves, and not after every test that fails. What the words
//! can say does not wait for it: Linux keeps no such log, and the one of macOS answers only to an
//! account that administers the machine, is late on a busy one, and loses some of the refusals that
//! Node meets.
//!
//! A program says in one line what it wanted and what became of it, so a path or a port counts only
//! with the words beside it: a report that names a hidden file met no limit.
//!
//! It never says whether something is at a hidden path: that is what the box keeps to itself.

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use yunta_domain::network::names_this_machine;
use yunta_domain::protected::OpenedSettings;

use crate::confinement::{canonicalize_best_effort, Confinement, Network};
use crate::proxy::{is_forbidden_ip, ProxyDenial, ProxyDenialReason, ProxyStats};
use crate::sight::{is_temporary_of_all, Sight};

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
    /// A program that runs as another user than the one that starts it.
    RunsAsAnother(PathBuf),
    Hidden(PathBuf),
    /// A service or a driver of the system, which a person can open by its name.
    Service(String),
    /// Another operation of the system, and what it was about.
    System(String),
}

/// Words of a program that ran into a limit of its box on macOS, in lower case. A program can also
/// print them for reasons of its own, so they only say that asking is worth the time.
const WORDS_OF_A_REFUSAL: [&str; 8] = [
    "not permitted",
    "permission",
    "eperm",
    "eacces",
    "connect to",
    "connection invalid",
    "process list",
    "sandbox",
];

/// Words of a program that did not get the address of another machine, or a way to it.
const WORDS_OF_NO_NETWORK: [&str; 11] = [
    "network is unreachable",
    "enetunreach",
    "name resolution",
    "name or service not known",
    "servname",
    "resolve host",
    "lookup address",
    "eai_again",
    // The space keeps out `FileNotFoundException`.
    " enotfound",
    "no such host",
    "unknownhost",
];

/// Words beside a path that a program did not get to.
const WORDS_OF_A_PATH_OUT_OF_REACH: [&str; 9] = [
    "no such",
    "nosuchfile",
    "enoent",
    "notfound",
    "not found",
    "not exist",
    "n't exist",
    "permission denied",
    "eacces",
];

/// How a program says that it did not do something, and what it does with a file.
const WORDS_OF_NOT_DONE: [&str; 4] = ["not ", "n't ", "failed to ", "unable to "];
const DONE_WITH_A_FILE: [&str; 6] = ["access", "find", "load", "open", "read", "stat"];

/// What the system says of a path, which many programs print beside it as it is.
const WORDS_OF_THE_SYSTEM: [&str; 4] = [
    "no such file or directory",
    "permission denied",
    "operation not permitted",
    "read-only file system",
];

/// What macOS answers to all that a box refuses, and Linux only to a write.
const WORDS_OF_A_RULE: [&str; 2] = if cfg!(target_os = "macos") {
    ["operation not permitted", "eperm"]
} else {
    ["read-only file system", "erofs"]
};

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
    refused.extend(of_the_output(confinement, output));
    let low = output.to_ascii_lowercase();
    let is_worth_it = has_any(&low, &WORDS_OF_A_REFUSAL) || has_any(&low, &WORDS_OF_NO_NETWORK);
    if cfg!(target_os = "macos") && is_worth_it {
        let name = confinement.name();
        let log = tokio::time::timeout(LOG_TIME_LIMIT, log_of(name, ran_for)).await;
        refused.extend(of_the_log(&log.unwrap_or_default(), name));
    }
    told(refused, confinement)
}

fn has_any(text: &str, words: &[&str]) -> bool {
    words.iter().any(|word| text.contains(word))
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

/// What each line of `output` says that the box closes, on this system.
fn of_the_output(confinement: &Confinement, output: &str) -> BTreeSet<Refusal> {
    let sight = Sight::of(confinement);
    let mut named = BTreeSet::new();
    let mut refused = BTreeSet::new();
    for line in output.lines() {
        let low = line.to_ascii_lowercase();
        for (path, is_socket) in out_of_reach(line, &low) {
            let home = confinement.tools_home.as_ref();
            let path = home
                .and_then(|home| home.place_of_the_person(path))
                .unwrap_or_else(|| path.into());
            let is_new = named.len() < PATHS_LOOKED_UP && named.insert(path.clone());
            if is_new && sight.hides(&path) {
                refused.insert(if is_socket {
                    Refusal::Socket(path)
                } else {
                    Refusal::Hidden(path)
                });
            }
        }
        if has_any(&low, &WORDS_OF_NO_NETWORK) {
            refused.insert(Refusal::Address);
        }
        if has_any(&low, &WORDS_OF_A_RULE) {
            refused.extend(if cfg!(target_os = "macos") {
                program_of_another(&sight, line)
                    .or_else(|| port_refused_in(line, &low))
                    .or_else(|| write_refused_in(confinement, line))
            } else {
                write_refused_in(confinement, line).or(Some(Refusal::Write(None)))
            });
        }
    }
    refused
}

/// The paths of `line` that a program says it did not get to, each with whether it is the one of a
/// socket. `low` is the line in lower case. A client that reaches no server often names its settings
/// too, and it did get to those.
fn out_of_reach<'a>(line: &'a str, low: &str) -> Vec<(&'a Path, bool)> {
    let is_of_a_file = |after: &str| DONE_WITH_A_FILE.iter().any(|done| after.starts_with(done));
    let is_missed = has_any(low, &WORDS_OF_A_PATH_OUT_OF_REACH)
        || WORDS_OF_NOT_DONE
            .iter()
            .any(|not| low.split(not).skip(1).any(is_of_a_file));
    if !is_missed && !low.contains("connect") {
        return Vec::new();
    }
    words(line)
        .into_iter()
        .filter_map(|word| Some((path_in(word)?, names_a_socket(word))))
        .filter(|(_, is_socket)| is_missed || *is_socket)
        .collect()
}

/// The words of `line`, without the marks around them and without [`WORDS_OF_THE_SYSTEM`], which are
/// no names. A path is one word, with its spaces, where the line says where it ends: beside those,
/// and between quotes.
fn words(line: &str) -> Vec<&str> {
    let low = line.to_ascii_lowercase();
    let said = WORDS_OF_THE_SYSTEM
        .iter()
        .find_map(|said| Some((low.find(said)?, said.len())));
    let Some((at, length)) = said else {
        return words_of(line);
    };
    let (before, said) = line.split_at(at);
    let after = said.get(length..).unwrap_or_default();

    // `cat: /a b: No such file or directory`, which Java puts in parentheses.
    let ended = before
        .strip_suffix(": ")
        .or_else(|| before.strip_suffix(" ("));
    let (before, path) = ended
        .map(|text| text.split_at(text.rfind(" /").map_or(0, |space| space + 1)))
        .filter(|(_, path)| path.starts_with('/') && !path.contains(": "))
        .unwrap_or((before, ""));
    let mut words = words_of(before);
    words.extend(Some(path).filter(|path| !path.is_empty()));
    // `zsh: no such file or directory: /a b`
    let path = after.strip_prefix(": ");
    if let Some(path) = path.filter(|path| path.starts_with('/')) {
        words.push(path);
    } else {
        words.extend(words_of(after));
    }
    words
}

/// The words of `text`, where a path between quotes is one.
fn words_of(text: &str) -> Vec<&str> {
    let pieces: Vec<&str> = text.split(|c: char| "\"'`‘’“”".contains(c)).collect();
    let mut words = Vec::new();
    for (at, piece) in pieces.iter().enumerate() {
        let is_quoted = at > 0 && at + 1 < pieces.len();
        if is_quoted && path_in(piece).is_some() {
            words.push(*piece);
            continue;
        }
        let parts = piece.split(|c: char| c.is_whitespace() || "<>|;,()[]{}=".contains(c));
        words.extend(parts.map(|word| word.trim_end_matches([':', '.'])));
    }
    words.retain(|word| !word.is_empty());
    words
}

/// The absolute path that `word` is, without the line and the column that can follow it.
fn absolute(word: &str) -> Option<&Path> {
    let path = word.split(':').next()?;
    let is_absolute = path.len() > 1 && path.starts_with('/') && !path.starts_with("//");
    is_absolute.then(|| Path::new(path))
}

/// The path that `word` is, or that it has as the address of a socket: `unix:/path` or
/// `unix:///path`.
fn path_in(word: &str) -> Option<&Path> {
    let address = word.strip_prefix("unix:");
    absolute(address.map_or(word, |path| path.strip_prefix("//").unwrap_or(path)))
}

/// Whether `word` names a socket. The name alone tells it from a file, because the text never says
/// what is at a hidden path.
fn names_a_socket(word: &str) -> bool {
    let name = word.rsplit('/').next().unwrap_or_default();
    word.starts_with("unix:") || name.ends_with(".sock") || name.starts_with(".s.PGSQL.")
}

/// The program that `line` says was not started, when it runs as another user, such as `ps` and
/// `sudo`. macOS starts none of those in a sandbox, whatever its rules say, and its log does not
/// say in which one it was.
fn program_of_another(sight: &Sight, line: &str) -> Option<Refusal> {
    // After these comes its name alone. Anywhere else, `at` or `write` is a word of the language.
    let alone = ["spawn ", "not permitted: "]
        .into_iter()
        .filter_map(|before| words(line.split_once(before)?.1).into_iter().next())
        .flat_map(|name| {
            ["/bin", "/usr/bin", "/usr/sbin", "/sbin"].map(|folder| Path::new(folder).join(name))
        });
    let named = words(line).into_iter().filter_map(absolute);
    named
        .map(PathBuf::from)
        .chain(alone)
        .find(|program| !sight.hides(program) && runs_as_another(program))
        .map(Refusal::RunsAsAnother)
}

fn runs_as_another(program: &Path) -> bool {
    /// The bits of a file that make a program run as its owner or as its group.
    const AS_OWNER_OR_GROUP: u32 = 0o6000;
    std::fs::metadata(program)
        .is_ok_and(|meta| meta.is_file() && meta.mode() & AS_OWNER_OR_GROUP != 0)
}

/// The connection or the server that `line` says was refused, by the port beside it.
fn port_refused_in(line: &str, low: &str) -> Option<Refusal> {
    if has_any(low, &["listen", "bind"]) {
        Some(Refusal::Server(Some(port_in(line)?)))
    } else if has_any(low, &["connect", "dial"]) {
        port_in(line).map(Refusal::Port)
    } else {
        None
    }
}

/// The port of the last address in `line`, such as `127.0.0.1:5432`, `:::3000` or `port 5432`.
/// Port 0 is any, and Node ends its lines with one.
fn port_in(line: &str) -> Option<u16> {
    let words = words_of(line);
    let of_an_address = words.iter().filter_map(|word| {
        let (host, port) = word.rsplit_once(':')?;
        let is_a_host =
            host.is_empty() || names_this_machine(host) || host.parse::<IpAddr>().is_ok();
        is_a_host.then_some(port)
    });
    let of_a_sentence = words
        .iter()
        .zip(words.iter().skip(1))
        .filter(|(word, _)| **word == "port")
        .map(|(_, port)| *port);
    of_an_address
        .chain(of_a_sentence)
        .filter_map(|port| port.parse().ok().filter(|port| *port != 0))
        .next_back()
}

/// The write that `line` says was refused: to a protected file, or outside the folders of the box.
/// Both get the same words, and a program that works in another folder may name neither.
fn write_refused_in(confinement: &Confinement, line: &str) -> Option<Refusal> {
    let is_in = |path: &Path, places: &[PathBuf]| places.iter().any(|at| path.starts_with(at));
    let mut outside = None;
    for (at, word) in words(line).into_iter().enumerate() {
        let path = confinement.tree.join(word);
        if is_in(&path, &confinement.protected) {
            return Some(Refusal::Protected(canonicalize_best_effort(&path)));
        }
        // The first word of a line is the program that says it.
        if at > 0 && absolute(word).is_some_and(|path| !is_in(path, &confinement.writable)) {
            outside = absolute(word).or(outside);
        }
    }
    let outside = canonicalize_best_effort(outside?);
    Some(if outside.starts_with("/dev") {
        Refusal::Device(outside)
    } else {
        Refusal::Write(Some(outside))
    })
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
    let mut text = "The sandbox closes this to the command. It may not be why the command \
                    failed.\n"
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
            Self::Write(None) => format!(
                "A write outside its folders, or to a file that the run protects. It writes \
                 {places}."
            ),
            Self::Protected(path) => {
                let opens = if is_a_setting(path, confinement) {
                    " A `scope` that names it opens it."
                } else {
                    ""
                };
                format!(
                    "A change to `{}`, which the run protects.{opens}",
                    path.display()
                )
            }
            Self::Host(host, reason) => {
                let is_private = matches!(
                    reason,
                    ProxyDenialReason::PrivateOrLoopbackForbidden
                        | ProxyDenialReason::DeniedLoopbackPort
                ) || host.parse::<IpAddr>().is_ok_and(is_forbidden_ip);
                let of_this_machine = names_this_machine(host);
                let why = match reason {
                    ProxyDenialReason::PolicyDeniedHost => {
                        ", which the organization denies.".into()
                    }
                    _ if of_this_machine && confinement.starts_servers() => {
                        " through the proxy of `HTTPS_PROXY`, which opens no port of this machine. \
                         It is open without the proxy."
                            .into()
                    }
                    _ if of_this_machine => format!(". {OPENS_PORTS}"),
                    _ if is_private => ", a private address. No setting opens one.".into(),
                    ProxyDenialReason::NonStandardPortForbidden => {
                        " on a port that is not 443 or 80.".into()
                    }
                    _ => format!(". {OPENS_HOSTS}"),
                };
                format!("A connection to `{host}`{why}")
            }
            Self::Address if confinement.network == Network::None => {
                format!("The address of a host. {OPENS_HOSTS}")
            }
            Self::Address => "The address of a host, for a program that does not use the proxy of \
                              `HTTPS_PROXY`. Every host is behind it."
                .to_string(),
            Self::Server(Some(port)) if confinement.loopback_ipc => format!(
                "A server on port {port}, which another program had when the command started. The \
                 ports that nobody had are open."
            ),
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
            Self::RunsAsAnother(program) => format!(
                "`{}`, which runs as another user. macOS starts no such program in a sandbox.",
                program.display()
            ),
            Self::Hidden(path) => {
                let instead = if is_temporary_of_all(&canonicalize_best_effort(path)) {
                    "`$TMPDIR` is its temporary folder."
                } else {
                    "`permissions.read.allow` opens a path to read, when it keeps no credentials."
                };
                format!(
                    "`{}`, which is hidden. A program finds nothing there, or cannot open it. \
                     {instead}",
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

/// Whether `path` is one of the settings of a person's tools in the worktree.
fn is_a_setting(path: &Path, confinement: &Confinement) -> bool {
    let tree = canonicalize_best_effort(&confinement.tree);
    let path = canonicalize_best_effort(path);
    path.strip_prefix(tree)
        .is_ok_and(|path| OpenedSettings::default().leave_closed(&path.to_string_lossy()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::confinement::{tests::writable_box, ProxyEndpoint};
    use crate::tools_home::ToolsHome;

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
        let met = [
            Refusal::Write(Some(root.join("outside"))),
            Refusal::Protected(tree.join("AGENTS.md")),
            Refusal::Port(39171),
        ];
        // The system writes its log in its own time, and a busy machine is late with it.
        let mut told = Vec::new();
        while !met.iter().all(|one| told.contains(one)) {
            assert!(
                started.elapsed() < 3 * LOG_TIME_LIMIT,
                "{met:?} not all in {told:?}"
            );
            told = of_the_log(&log_of(name, started.elapsed()).await, name);
        }
    }

    /// Linux keeps no log of this, and the one of macOS is not for every account. The words of the
    /// program say which limit it was, as each system and each language writes them.
    #[test]
    fn the_words_of_a_program_say_which_limit_it_met() {
        let plain = writable_box(Path::new("/w"), vec!["/w".into()]);
        let outside = |path: &str| Some(Refusal::Write(Some(path.into())));
        let (port, server) = (Some(Refusal::Port(5432)), Some(Refusal::Server(Some(3000))));
        let on_both = [
            ("assertion failed: left == right", None),
            (
                "curl: (6) Could not resolve host: a.example",
                Some(Refusal::Address),
            ),
            (
                "Error: getaddrinfo ENOTFOUND a.example",
                Some(Refusal::Address),
            ),
        ];
        let on_macos = [
            ("open /opt/x: operation not permitted", outside("/opt/x")),
            (
                "Error: connect EPERM 127.0.0.1:5432 - Local (0.0.0.0:0)",
                port.clone(),
            ),
            ("connect EPERM ::1:5432 - Local (:::0)", port.clone()),
            (
                "22:55:41 dial tcp [::1]:5432: connect: operation not permitted",
                port.clone(),
            ),
            (
                "connection to server at \"127.0.0.1\", port 5432 failed: Operation not permitted",
                port,
            ),
            (
                "listen EPERM: operation not permitted 0.0.0.0:3000",
                server.clone(),
            ),
            (
                "listen tcp :3000: bind: operation not permitted",
                server.clone(),
            ),
            ("listen EPERM: operation not permitted :::3000", server),
            ("connect: operation not permitted at 22:55:41", None),
            ("connect ECONNREFUSED 127.0.0.1:5432", None),
            ("kill: (81) - Operation not permitted", None),
        ];
        let on_linux = [
            (
                "touch: cannot touch '/usr/x': Read-only file system",
                outside("/usr/x"),
            ),
            (
                "bash: line 1: note: Read-only file system",
                Some(Refusal::Write(None)),
            ),
            ("connect ECONNREFUSED 127.0.0.1:5432", None),
        ];
        let of_this_system: &[_] = if cfg!(target_os = "macos") {
            &on_macos
        } else {
            &on_linux
        };
        for (line, refused) in on_both.iter().chain(of_this_system) {
            let expected = refused.iter().cloned().collect();
            assert_eq!(of_the_output(&plain, line), expected, "{line}");
        }
    }

    /// A system says the same of a protected file and of a folder that the box does not write.
    #[test]
    fn a_refused_write_is_told_by_the_name_beside_it() {
        let mut plain = writable_box(Path::new("/w"), vec!["/w".into()]);
        plain.protected = ["/w/AGENTS.md", "/w/tests/", "/w/system"]
            .map(PathBuf::from)
            .to_vec();
        let protected = |path: &str| Some(Refusal::Protected(path.into()));
        let outside = |path: &str| Some(Refusal::Write(Some(path.into())));
        for (line, refused) in [
            (
                "/bin/sh: 1: cannot create AGENTS.md: Read-only file system",
                protected("/w/AGENTS.md"),
            ),
            (
                "touch: cannot touch './tests/new.rs': Read-only file system",
                protected("/w/tests/new.rs"),
            ),
            (
                "Error: EROFS: read-only file system, open '/w/tests/a.rs'",
                protected("/w/tests/a.rs"),
            ),
            (
                "OSError: [Errno 30] Read-only file system: '/usr/x'",
                outside("/usr/x"),
            ),
            (
                "/bin/bash: line 1: /usr/a folder/x: Read-only file system",
                outside("/usr/a folder/x"),
            ),
            ("/bin/bash: line 1: note.txt: Read-only file system", None),
            (
                "rm: AGENTS.md: Operation not permitted",
                protected("/w/AGENTS.md"),
            ),
            (
                "EPERM: operation not permitted, mkdir '/opt/a folder'",
                outside("/opt/a folder"),
            ),
            ("chown: /w/src/a.rs: Operation not permitted", None),
            (
                "cat: /dev/random: Operation not permitted",
                Some(Refusal::Device("/dev/random".into())),
            ),
        ] {
            assert_eq!(write_refused_in(&plain, line), refused, "{line}");
        }
    }

    /// The nearest rule says whether a path is hidden. A program that names one without missing it
    /// met no limit, and the place of a socket opens with another key than a file.
    #[test]
    fn a_hidden_path_is_told_when_a_program_misses_it() {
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
        plain.sockets = vec![home.join("open.sock")];
        plain.tools_home = Some(ToolsHome {
            path: root.join("own"),
            person: home.clone(),
            shown: Vec::new(),
            downloads: false,
        });
        let output = format!(
            "cat: {home}/.netrc: No such file or directory\n\
             warning: unable to access '{home}/.gitconfig': Permission denied\n\
             Error: ENOENT, open '{home}/.tool/token', '{home}/.tool/version'\n\
             can't open {root}/open/a.key:3:7 nor {root}/open/b.txt nor {root}/w/main.rs\n\
             cat: {root}/own/.npmrc: No such file or directory\n\
             ls: {home}/App Support/ls: No such file or directory\n\
             ls: cannot access '{home}/App Support/gnu ls': No such file or directory\n\
             zsh:1: no such file or directory: {home}/App Support/zsh\n\
             FileNotFoundException: {home}/App Support/java (No such file or directory)\n\
             Cannot connect to the daemon at unix://{home}/.docker/docker.sock. Is it running?\n\
             connect {home}/open.sock\n\
             failed to connect to 127.0.0.1:4 (connection refused), config={home}/service.yaml\n\
             assertion failed, see {home}/report.txt and https://example.com/x",
            home = home.display(),
            root = root.display(),
        );
        let missed = [
            ".netrc",
            ".gitconfig",
            ".tool/token",
            ".npmrc",
            "App Support/ls",
            "App Support/gnu ls",
            "App Support/zsh",
            "App Support/java",
        ];
        let expected: BTreeSet<Refusal> = missed
            .map(|place| Refusal::Hidden(home.join(place)))
            .into_iter()
            .chain([
                Refusal::Hidden(root.join("open/a.key")),
                Refusal::Socket(home.join(".docker/docker.sock")),
            ])
            .collect();
        assert_eq!(of_the_output(&plain, &output), expected);

        let line = |at: usize| format!("missing: a b c d {}/{at} not found\n", home.display());
        let long: String = (0..PATHS_LOOKED_UP * 2).map(line).collect();
        let first = of_the_output(&plain, &long);
        assert!(first.contains(&Refusal::Hidden(home.join("0"))));
        assert_eq!(first.len(), PATHS_LOOKED_UP);
    }

    /// macOS starts no program that runs as another user in a sandbox. The name of one is also an
    /// English word, and then nothing was refused.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_program_of_another_user_is_told_by_its_name() {
        let sight = Sight::of(&writable_box(Path::new("/w"), vec!["/w".into()]));
        for (line, told) in [
            ("/bin/sh: /bin/ps: Operation not permitted", Some("/bin/ps")),
            ("zsh:1: operation not permitted: ps", Some("/bin/ps")),
            ("Error: spawn ps EPERM", Some("/bin/ps")),
            (
                "PermissionError: Operation not permitted: 'top'",
                Some("/usr/bin/top"),
            ),
            ("operation not permitted at line 3, no write", None),
            ("/bin/sh: /bin/ls: Operation not permitted", None),
        ] {
            let told = told.map(|program| Refusal::RunsAsAnother(program.into()));
            assert_eq!(program_of_another(&sight, line), told, "{line}");
        }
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
        let mut starts_servers = reaches_hosts.clone();
        starts_servers.loopback_ipc = true;
        let (write, port) = (Refusal::Write(None), Refusal::Port(5432));
        let server = Refusal::Server(Some(3000));
        let not_allowed = ProxyDenialReason::HostNotAllowed;
        let host = |host: &str| Refusal::Host(host.into(), not_allowed);
        let (own, private) = (host("127.0.0.1"), host("10.0.0.7"));
        let protected = |path: &str| Refusal::Protected(Path::new("/w").join(path));
        let (settings, rules) = (protected(".vscode/tasks.json"), protected("AGENTS.md"));
        // A box of Linux has ports of its own, with the permission or without it.
        let its_own_server = if cfg!(target_os = "linux") {
            "It is open without the proxy."
        } else {
            "opens the ports of this machine."
        };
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
            (&server, &writes, "opens the ports of this machine."),
            (
                &server,
                &starts_servers,
                "The ports that nobody had are open.",
            ),
            (&own, &reaches_hosts, its_own_server),
            (&own, &starts_servers, "It is open without the proxy."),
            (&private, &reaches_hosts, "No setting opens one."),
            (&settings, &writes, "A `scope` that names it opens it."),
            (&rules, &writes, "which the run protects."),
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
