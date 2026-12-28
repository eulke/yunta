//! Fresh from-scratch session environment builder and secret redaction filter.
//!
//! No confined child ever inherits the daemon or caller environment. Variables
//! enter strictly through fixed base keys, non-secret `env.pass` entries, proxy
//! variables (with zero `NO_PROXY`), marks, literal provider env, and declared
//! secrets. The launcher binds operator cache directories at process creation.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use aho_corasick::{AhoCorasick, AhoCorasickBuilder, MatchKind};
use regex::{Regex, RegexSet};
use yunta_domain::config::SecretSource;

use crate::confinement::ProxyEndpoint;
use crate::host_paths::HostPaths;
use crate::process::ProcessMark;

/// Fixed safe base environment variables copied or synthesized for every session.
const BASE_VARS: &[&str] = &["HOME", "USER", "LOGNAME", "SHELL", "LANG", "TERM"];

/// Prefixes of credential-shaped or daemon-control environment variables blocked from `env.pass`.
const SECRET_PREFIXES: &[&str] = &[
    "AWS_",
    "GH_",
    "GITHUB_",
    "ANTHROPIC_",
    "OPENAI_",
    "GEMINI_",
    "GOOGLE_",
    "GITLAB_",
    "STRIPE_",
    "NPM_",
    "YUNTA_",
    "PG",
    "DATABASE_",
    "POSTGRES_",
    "REDIS_",
    "S3_",
    "LD_",
    "DYLD_",
];

/// Suffixes of credential-shaped environment variables blocked from `env.pass`.
const SECRET_SUFFIXES: &[&str] = &[
    "_TOKEN",
    "_KEY",
    "_SECRET",
    "_PASSWORD",
    "_CREDENTIAL",
    "_URL",
    "_DSN",
    "_AUTH",
    "_CERT",
];

/// Returns `true` if `name` looks like a secret or sensitive daemon variable that must never flow through `env.pass`.
pub fn is_secret_shaped_var(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    SECRET_PREFIXES.iter().any(|p| upper.starts_with(p))
        || SECRET_SUFFIXES.iter().any(|s| upper.ends_with(s))
        || upper.contains("_PRIVATE")
}

fn proxy_control(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "HTTP_PROXY" | "HTTPS_PROXY" | "ALL_PROXY" | "NO_PROXY"
    )
}

fn git_config_control(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper == "GIT_CONFIG_COUNT"
        || upper.starts_with("GIT_CONFIG_KEY_")
        || upper.starts_with("GIT_CONFIG_VALUE_")
        || upper == "GIT_CONFIG_PARAMETERS"
}

/// Returns `true` for confinement-owned variables (the homes of the providers and of the tools,
/// temporary dirs, the token of the proxy, and the TLS trust variables a staged
/// [`crate::ca_bundle::CaBundle`] sets) that must not be injected via `env.pass`, provider env,
/// declared secrets, or cache bindings.
#[must_use]
pub fn is_confinement_owned_env_var(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CFFIXED_USER_HOME"
            | "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST"
            | "CLAUDE_CODE_TMPDIR"
            | "CLAUDE_ENV_FILE"
            | "CODEX_HOME"
            | "ZDOTDIR"
            | crate::helper::PROXY_TOKEN
    ) || crate::ca_bundle::is_tls_trust_variable(name)
}

/// A cache binding contains only a generated path. Unlike env.pass, it never
/// copies a host value, including for tools whose variable prefix also covers credentials.
#[cfg(unix)]
pub(crate) fn allows_cache_binding(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    !is_loader_injection_var(name)
        && !is_confinement_owned_env_var(name)
        && !proxy_control(name)
        && !git_config_control(name)
        && !upper.starts_with("YUNTA_")
        && !upper.contains("_PRIVATE")
        && !SECRET_SUFFIXES.iter().any(|suffix| upper.ends_with(suffix))
}

/// Inputs used to construct a clean from-scratch session environment.
#[derive(Clone)]
pub struct SessionEnvSpec<'a> {
    pub home: &'a Path,
    pub tmpdir: &'a Path,
    pub git_config_global: &'a Path,
    pub path_var: &'a str,
    pub user: &'a str,
    pub shell: &'a str,
    pub process_mark: &'a ProcessMark,
    pub step_id: Option<&'a str>,
    pub pass_vars: &'a BTreeMap<String, String>,
    pub provider_env: &'a BTreeMap<String, String>,
    pub secrets: &'a BTreeMap<String, String>,
    pub proxy: Option<&'a ProxyEndpoint>,
}

/// Returns `true` for dynamic-linker or loader injection variables that must never enter
/// confined session environments from `env.pass`, `providers.<p>.env`, or `secrets:`.
fn is_loader_injection_var(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.starts_with("LD_")
        || upper.starts_with("DYLD_")
        || matches!(
            upper.as_str(),
            "GCONV_PATH"
                | "GETCONF_DIR"
                | "HOSTALIASES"
                | "LOCALDOMAIN"
                | "LOCPATH"
                | "MALLOC_TRACE"
                | "NIS_PATH"
                | "NLSPATH"
                | "RESOLV_HOST_CONF"
                | "RES_OPTIONS"
        )
}

/// Builds a complete fresh environment map with zero ambient inheritance.
pub fn build_session_env(spec: &SessionEnvSpec<'_>) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();

    // 1. Explicit `env.pass` entries (filtering out secret-shaped, loader, and confinement-owned names).
    for (k, v) in spec.pass_vars {
        if !is_secret_shaped_var(k)
            && !is_loader_injection_var(k)
            && !is_confinement_owned_env_var(k)
            && !BASE_VARS.contains(&k.as_str())
        {
            env.insert(k.clone(), v.clone());
        }
    }

    // 2. Provider non-secret literal variables (never allowing linker injection or confinement hijacks).
    for (k, v) in spec.provider_env {
        if !is_loader_injection_var(k) && !is_confinement_owned_env_var(k) {
            env.insert(k.clone(), v.clone());
        }
    }

    // 3. Declared secrets for this node/provider/MCP server only (never linker or confinement hijacks).
    for (k, v) in spec.secrets {
        if !is_loader_injection_var(k) && !is_confinement_owned_env_var(k) {
            env.insert(k.clone(), v.clone());
        }
    }

    // 4. Sandbox-owned base, git isolation, proxy, and session mark variables applied LAST
    //    so untrusted project `providers.<p>.env` cannot tamper with confinement invariants
    //    (HOME, TMPDIR, GIT_CONFIG_GLOBAL, HTTP_PROXY, YUNTA_SESSION) or inject NO_PROXY.
    env.insert("HOME".to_string(), spec.home.to_string_lossy().into_owned());
    env.insert("USER".to_string(), spec.user.to_string());
    env.insert("LOGNAME".to_string(), spec.user.to_string());
    env.insert("SHELL".to_string(), spec.shell.to_string());
    env.insert("LANG".to_string(), "en_US.UTF-8".to_string());
    env.insert("TERM".to_string(), "xterm-256color".to_string());
    env.insert(
        "TMPDIR".to_string(),
        spec.tmpdir.to_string_lossy().into_owned(),
    );
    env.insert(
        "TEMP".to_string(),
        spec.tmpdir.to_string_lossy().into_owned(),
    );
    env.insert(
        "TMP".to_string(),
        spec.tmpdir.to_string_lossy().into_owned(),
    );
    // zsh writes every here-document there, and looks at none of the three above.
    env.insert(
        "TMPPREFIX".to_string(),
        spec.tmpdir.join("zsh").to_string_lossy().into_owned(),
    );
    env.insert("PATH".to_string(), spec.path_var.to_string());

    // Hermetic git config inside the box so git never tries to read `~/.gitconfig` and
    // repo-local `.git/config` `commit.gpgsign=true` / `tag.gpgsign=true` never breaks
    // confined commits when gpg-agent is unreachable inside the sandbox.
    env.retain(|k, _| !git_config_control(k));
    env.insert("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string());
    env.insert(
        "GIT_CONFIG_GLOBAL".to_string(),
        spec.git_config_global.to_string_lossy().into_owned(),
    );
    env.insert("GIT_CONFIG_COUNT".to_string(), "2".to_string());
    env.insert("GIT_CONFIG_KEY_0".to_string(), "commit.gpgsign".to_string());
    env.insert("GIT_CONFIG_VALUE_0".to_string(), "false".to_string());
    env.insert("GIT_CONFIG_KEY_1".to_string(), "tag.gpgsign".to_string());
    env.insert("GIT_CONFIG_VALUE_1".to_string(), "false".to_string());

    // Proxy settings (never allows `NO_PROXY` bypasses in any casing).
    env.retain(|k, _| !proxy_control(k));
    if let Some(ProxyEndpoint::LoopbackTcp { port, token }) = spec.proxy {
        let url = format!("http://yunta:{token}@127.0.0.1:{port}");
        for var in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            env.insert(var.to_string(), url.clone());
        }
    }

    // Process-group sweep marks and step identity.
    env.insert("YUNTA_SESSION".to_string(), spec.process_mark.to_string());
    if let Some(step) = spec.step_id {
        env.insert("YUNTA_STEP".to_string(), step.to_string());
    } else {
        env.remove("YUNTA_STEP");
    }

    env
}

/// The file in the folder of a session with what git leaves out there.
pub(crate) const GIT_EXCLUDES: &str = "git-excludes";

/// Writes a hermetic session git config file pointing `core.excludesFile` and
/// `core.attributesFile` to empty session-local files so git runs cleanly without
/// reading `~/.gitconfig` or `~/.config/git/ignore`.
pub fn write_session_git_config(session_dir: &Path) -> Result<std::path::PathBuf, std::io::Error> {
    std::fs::create_dir_all(session_dir)?;
    let excludes = session_dir.join(GIT_EXCLUDES);
    let attributes = session_dir.join("git-attributes");
    let config = session_dir.join("gitconfig");
    std::fs::write(&excludes, "")?;
    std::fs::write(&attributes, "")?;
    let body = format!(
        "[core]\n\texcludesFile = {}\n\tattributesFile = {}\n\thooksPath = {}\n[commit]\n\tgpgsign = false\n[tag]\n\tgpgsign = false\n",
        excludes.display(),
        attributes.display(),
        session_dir.join("empty-hooks").display()
    );
    std::fs::write(&config, body)?;
    Ok(config)
}

/// Minimum overlap tail in bytes retained by [`StreamingRedactor`] when regex patterns are active.
const STREAMING_REGEX_OVERLAP_BYTES: usize = 256;

/// Upper bound in bytes on a single open-ended streaming regex match before flushing `[REDACTED]`.
const MAX_STREAMING_REDACT_HOLD_BYTES: usize = 4096;

/// Printing it says how many secrets it holds.
#[derive(Clone, Default)]
struct Literals(std::sync::Arc<[String]>);

impl std::fmt::Debug for Literals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Literals({})", self.0.len())
    }
}

impl Literals {
    /// How many bytes at the end of `text` could be the start of a secret that goes on after it.
    fn begun_at_the_end_of(&self, text: &str) -> usize {
        let text = text.as_bytes();
        let begun = |secret: &String| {
            let secret = secret.as_bytes();
            let longest = secret.len().saturating_sub(1).min(text.len());
            (1..=longest).rev().find(|len| {
                secret
                    .get(..*len)
                    .is_some_and(|start| text.ends_with(start))
            })
        };
        self.0.iter().filter_map(begun).max().unwrap_or(0)
    }
}

/// Redacts known secret values (longest first in a single Aho-Corasick pass)
/// and policy regex patterns (`RegexSet` + fail-closed compilation) from any
/// text leaving a session or daemon.
#[derive(Debug, Clone, Default)]
pub struct SecretRedactor {
    matcher: Option<AhoCorasick>,
    literals: Literals,
    pattern_set: Option<RegexSet>,
    patterns: Vec<Regex>,
    pattern_compile_failed: bool,
}

impl SecretRedactor {
    /// Minimum secret length masked to avoid masking single-character tokens.
    const MIN_MASK_LEN: usize = 4;

    /// Creates a redactor from resolved secret strings.
    pub fn new(values: impl IntoIterator<Item = String>) -> Self {
        Self::with_patterns(values, &[])
    }

    /// Creates a redactor of `folders`. A folder is hidden where a path begins, so `/shop` leaves
    /// the repository `acme/shop` whole.
    pub fn of_folders(folders: impl IntoIterator<Item = PathBuf>) -> Self {
        let named = folders.into_iter().filter(|it| it.parent().is_some());
        let mut names: Vec<_> = named
            .map(|folder| regex::escape(&folder.to_string_lossy()))
            .collect();
        if names.is_empty() {
            return Self::default();
        }
        // The first name that matches is the one that is hidden.
        names.sort_by_key(|name| std::cmp::Reverse(name.len()));
        Self::with_patterns([], &[format!(r"\B(?:{})", names.join("|"))])
    }

    /// Creates a redactor from resolved secret strings plus organization policy regex patterns,
    /// failing closed with an error if any regex pattern fails to compile.
    pub fn try_with_patterns(
        values: impl IntoIterator<Item = String>,
        raw_patterns: &[String],
    ) -> Result<Self, String> {
        let unique: std::collections::BTreeSet<String> = values
            .into_iter()
            .filter(|s| s.len() >= Self::MIN_MASK_LEN)
            .collect();
        let mut secrets: Vec<String> = unique.into_iter().collect();
        secrets.sort_by_key(|a| std::cmp::Reverse(a.len()));
        let matcher = if secrets.is_empty() {
            None
        } else {
            Some(
                AhoCorasickBuilder::new()
                    .match_kind(MatchKind::LeftmostLongest)
                    .build(&secrets)
                    .map_err(|e| format!("cannot compile secret redactor automaton: {e}"))?,
            )
        };

        let (pattern_set, patterns) = if raw_patterns.is_empty() {
            (None, Vec::new())
        } else {
            let set = RegexSet::new(raw_patterns)
                .map_err(|e| format!("invalid policy redaction regex set: {e}"))?;
            let mut compiled = Vec::with_capacity(raw_patterns.len());
            for pat in raw_patterns {
                let re = Regex::new(pat)
                    .map_err(|e| format!("invalid policy redaction regex `{pat}`: {e}"))?;
                compiled.push(re);
            }
            (Some(set), compiled)
        };

        Ok(Self {
            matcher,
            literals: Literals(secrets.into()),
            pattern_set,
            patterns,
            pattern_compile_failed: false,
        })
    }

    /// Creates a redactor from resolved secret strings plus organization policy regex patterns.
    ///
    /// Fails closed if any supplied regex pattern is invalid so unredacted output can never
    /// bypass a broken policy pattern silently.
    pub fn with_patterns(
        values: impl IntoIterator<Item = String>,
        raw_patterns: &[String],
    ) -> Self {
        Self::try_with_patterns(values, raw_patterns).unwrap_or(Self {
            matcher: None,
            literals: Literals::default(),
            pattern_set: None,
            patterns: Vec::new(),
            pattern_compile_failed: true,
        })
    }

    /// Returns `true` when this redactor failed to compile a policy regex and must fail closed.
    #[must_use]
    pub fn is_fail_closed(&self) -> bool {
        self.pattern_compile_failed
    }

    /// Returns `true` when this redactor carries at least one literal secret, regex pattern,
    /// or fail-closed error state.
    #[must_use]
    pub fn has_rules(&self) -> bool {
        self.pattern_compile_failed || self.matcher.is_some() || self.pattern_set.is_some()
    }

    /// Creates a sliding-window [`StreamingRedactor`] backed by this redactor so secrets split
    /// across streaming chunks cannot leak before their trailing bytes arrive.
    #[must_use]
    pub fn streaming(&self) -> StreamingRedactor {
        StreamingRedactor {
            redactor: self.clone(),
            pending: String::new(),
            emitted_fail_closed: false,
        }
    }

    fn find_merged_match_spans(&self, text: &str) -> Vec<(usize, usize)> {
        let mut spans: Vec<(usize, usize)> = Vec::new();
        if let Some(ref ac) = self.matcher {
            for m in ac.find_iter(text) {
                if m.start() < m.end() {
                    spans.push((m.start(), m.end()));
                }
            }
        }
        if let Some(ref set) = self.pattern_set {
            for idx in set.matches(text) {
                if let Some(re) = self.patterns.get(idx) {
                    for m in re.find_iter(text) {
                        if m.start() < m.end() {
                            spans.push((m.start(), m.end()));
                        }
                    }
                }
            }
        }
        if spans.len() <= 1 {
            return spans;
        }
        spans.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
        for (start, end) in spans {
            if let Some(last) = merged.last_mut() {
                if start <= last.1 {
                    if end > last.1 {
                        last.1 = end;
                    }
                    continue;
                }
            }
            merged.push((start, end));
        }
        merged
    }

    /// Replaces every occurrence of a known secret value or policy pattern in `text` with `[REDACTED]`.
    pub fn redact(&self, text: &str) -> String {
        if self.pattern_compile_failed {
            return "[REDACTED]".to_string();
        }
        let mut out = match &self.matcher {
            Some(ac) => {
                let mut buf = String::with_capacity(text.len());
                ac.replace_all_with(text, &mut buf, |_, _, dst| {
                    dst.push_str("[REDACTED]");
                    true
                });
                buf
            }
            None => text.to_string(),
        };
        if let Some(ref set) = self.pattern_set {
            let matched: Vec<usize> = set.matches(&out).into_iter().collect();
            for idx in matched {
                if let Some(re) = self.patterns.get(idx) {
                    out = re.replace_all(&out, "[REDACTED]").into_owned();
                }
            }
        }
        out
    }
}

/// Streaming secret redactor that holds back the end of the text while it could be the start of
/// a configured secret (and up to `STREAMING_REGEX_OVERLAP_BYTES` = 256 bytes when policy
/// regexes are active) so chunk-split secrets are never emitted before their trailing
/// characters arrive. It does not hold one length for all text: next to a long token, a short
/// answer would show only once it ended. Greedy matches extending to the tail of the buffer
/// are held up to `MAX_STREAMING_REDACT_HOLD_BYTES` (4 KiB) measured from the start of the
/// match; multi-kilobyte patterns (for example full PEM blocks) should use a distinctive short
/// prefix or full-text redaction.
#[derive(Debug, Clone)]
pub struct StreamingRedactor {
    redactor: SecretRedactor,
    pending: String,
    emitted_fail_closed: bool,
}

impl StreamingRedactor {
    fn hold_back_bytes(&self) -> usize {
        let begun = self.redactor.literals.begun_at_the_end_of(&self.pending);
        if self.redactor.pattern_set.is_some() {
            begun.max(STREAMING_REGEX_OVERLAP_BYTES)
        } else {
            begun
        }
    }

    /// Feeds one incoming text chunk and returns the prefix that is provably safe to emit now.
    pub fn push(&mut self, chunk: &str) -> String {
        if chunk.is_empty() {
            return String::new();
        }
        if self.redactor.pattern_compile_failed {
            if !self.emitted_fail_closed {
                self.emitted_fail_closed = true;
                return "[REDACTED]".to_string();
            }
            return String::new();
        }
        if !self.redactor.has_rules() {
            return chunk.to_string();
        }

        self.pending.push_str(chunk);
        let hold_back = self.hold_back_bytes();
        if self.pending.len() <= hold_back {
            return String::new();
        }
        let safe_split = floor_char_boundary(&self.pending, self.pending.len() - hold_back);
        if safe_split == 0 {
            return String::new();
        }

        let spans = self.redactor.find_merged_match_spans(&self.pending);
        let mut emitted = String::new();
        let mut cursor = 0usize;

        for (start, end) in spans {
            if start >= safe_split {
                break;
            }
            if end == self.pending.len()
                && self.pending.len().saturating_sub(start) < MAX_STREAMING_REDACT_HOLD_BYTES
            {
                // Match reaches the very end of the buffer and could still extend in the next chunk.
                if let Some(prefix) = self.pending.get(cursor..start) {
                    emitted.push_str(prefix);
                }
                cursor = start;
                self.pending.drain(..cursor);
                return emitted;
            }
            if let Some(prefix) = self.pending.get(cursor..start) {
                emitted.push_str(prefix);
            }
            emitted.push_str("[REDACTED]");
            cursor = end;
        }

        if cursor < safe_split {
            if let Some(rest) = self.pending.get(cursor..safe_split) {
                emitted.push_str(rest);
            }
            cursor = safe_split;
        }
        self.pending.drain(..cursor);
        emitted
    }

    /// Flushes and redacts all remaining buffered text at turn end or stream EOF,
    /// resetting state cleanly for subsequent turns.
    pub fn finish(&mut self) -> String {
        if self.redactor.pattern_compile_failed {
            self.pending.clear();
            let was_emitted = self.emitted_fail_closed;
            self.emitted_fail_closed = false;
            return if was_emitted {
                String::new()
            } else {
                "[REDACTED]".to_string()
            };
        }
        let tail = std::mem::take(&mut self.pending);
        if tail.is_empty() {
            String::new()
        } else {
            self.redactor.redact(&tail)
        }
    }

    #[must_use]
    pub fn holds_back(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Drops buffered state when starting a fresh turn without emitting stale bytes.
    pub fn clear(&mut self) {
        self.pending.clear();
        self.emitted_fail_closed = false;
    }
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Resolves a declared [`SecretSource`] (`env`, `file`, or `exec`) outside the box; a `file`
/// path's leading `~` is the home of `host_paths`. The error says the source and how it failed:
/// the variable, the file and its I/O error, or the helper program and its exit status.
///
/// What an `exec` helper prints on its error stream is discarded unread. A helper can print a
/// credential when it fails, and whatever held the text (a launch issue, an event, the daemon's
/// log, a diagnostic archive) would keep it.
///
/// Trims trailing newlines from file and command outputs so tokens carry no accidental line breaks.
pub fn resolve_secret_source(
    source: &SecretSource,
    host_paths: &HostPaths,
) -> Result<String, String> {
    match source {
        SecretSource::Env(var) => std::env::var(var)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| format!("environment variable `{var}` is unset or empty")),
        SecretSource::File(raw_path) => {
            let expanded = host_paths.expand_tilde(raw_path);
            secret_file_value(&expanded, std::fs::read_to_string(&expanded))
        }
        SecretSource::Exec(argv) => {
            let Some((prog, args)) = argv.split_first() else {
                return Err("secret `exec` command is empty".to_string());
            };
            let mut helper = std::process::Command::new(prog);
            helper.args(args).stderr(std::process::Stdio::null());
            // A password manager may wait for the person's fingerprint.
            let output = yunta_blocking::run(|| helper.output())
                .map_err(|e| format!("cannot execute secret helper `{prog}`: {e}"))?;
            if !output.status.success() {
                return Err(format!(
                    "secret helper `{prog}` exited with status {}",
                    status_label(output.status)
                ));
            }
            let val = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if val.is_empty() {
                return Err(format!("secret helper `{prog}` produced empty output"));
            }
            Ok(val)
        }
    }
}

/// `status`'s exit code, or `signal` for a helper a signal ended.
fn status_label(status: std::process::ExitStatus) -> String {
    status
        .code()
        .map_or_else(|| "signal".to_string(), |code| code.to_string())
}

/// The value of the secret file `path` from what reading it gave, trimmed, or why it gives none.
fn secret_file_value(path: &Path, content: std::io::Result<String>) -> Result<String, String> {
    let content =
        content.map_err(|e| format!("cannot read secret file `{}`: {e}", path.display()))?;
    let val = content.trim().to_string();
    if val.is_empty() {
        return Err(format!("secret file `{}` is empty", path.display()));
    }
    Ok(val)
}

/// Why a launch that resolves `source` now gets no value, in the words of
/// [`resolve_secret_source`], as far as a check may find out: `None` when the source gives a
/// value, and when only a launch reads it. A check runs no program and reads nothing whose read
/// waits for a writer or takes the value the next reader was meant to get, so an `exec` helper,
/// and a `file` that is a named pipe, a device or a socket, are left to the launch. The value
/// read is dropped.
///
/// A `file` is looked at before it is opened, because opening a named pipe releases the writer
/// that waits for the launch's read. It is judged again on the opened handle, because the path
/// can name another file by then, and that open does not wait for a pipe's writer. A pipe put at
/// the path between the look and the open is closed unread, so the writer that open released
/// loses its value. Not a bound on the file system: a regular file on a mount that stops
/// answering holds the check as it holds the launch.
#[must_use]
pub fn secret_source_failure(source: &SecretSource, host_paths: &HostPaths) -> Option<String> {
    match source {
        SecretSource::Env(_) => resolve_secret_source(source, host_paths).err(),
        SecretSource::Exec(_) => None,
        SecretSource::File(raw_path) => {
            use std::io::Read as _;

            let expanded = host_paths.expand_tilde(raw_path);
            let left_to_the_launch =
                std::fs::metadata(&expanded).is_ok_and(|file| !(file.is_file() || file.is_dir()));
            if left_to_the_launch {
                return None;
            }
            let content = match open_without_waiting(&expanded) {
                Ok(Some(mut file)) => {
                    let mut content = String::new();
                    file.read_to_string(&mut content).map(|_| content)
                }
                Ok(None) => return None,
                Err(e) => Err(e),
            };
            secret_file_value(&expanded, content).err()
        }
    }
}

/// Opens `path` to read it, without waiting for a writer when it is a named pipe: the handle of
/// a regular file or a directory, and `None` for anything else, which is closed unread.
fn open_without_waiting(path: &Path) -> std::io::Result<Option<std::fs::File>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits());
    }
    let file = options.open(path)?;
    let opened = file.metadata()?;
    Ok((opened.is_file() || opened.is_dir()).then_some(file))
}

/// Resolves a host-side [`SecretSource`] (`env`, `file`, or `exec`) asynchronously with strict
/// timeout and byte limits, without leaking `stdout` in error messages.
///
/// - `File` expands `~/` against the home of `host_paths`, opens with `O_NONBLOCK` on Unix (following
///   Kubernetes Secret and dotfile symlinks while rejecting FIFOs without blocking), verifies
///   a regular file, and enforces `max_bytes`.
/// - `Exec` spawns `tokio::process::Command` with `kill_on_drop(true)` and reads `stdout` bounded
///   to `max_bytes + 1` (aborting immediately on overflow). The helper's error stream is
///   discarded unread, as [`resolve_secret_source`] discards it.
pub async fn resolve_source_bounded_async(
    source: &SecretSource,
    host_paths: &HostPaths,
    timeout: std::time::Duration,
    max_bytes: usize,
) -> Result<String, String> {
    match source {
        SecretSource::Env(name) => {
            let val = std::env::var(name)
                .map_err(|_| format!("environment variable `{name}` is not set"))?;
            if val.len() > max_bytes {
                return Err(format!(
                    "environment variable `{name}` exceeds maximum size of {max_bytes} bytes"
                ));
            }
            let trimmed = val.trim().to_string();
            if trimmed.is_empty() {
                return Err(format!("environment variable `{name}` is empty"));
            }
            Ok(trimmed)
        }
        SecretSource::File(path) => {
            let expanded = host_paths.expand_tilde(path);
            let display_path = expanded.display().to_string();
            let fut = tokio::task::spawn_blocking(move || {
                read_bounded_regular_file(&expanded, max_bytes)
            });
            match tokio::time::timeout(timeout, fut).await {
                Ok(Ok(res)) => res,
                Ok(Err(join_err)) => Err(format!(
                    "host source file task `{display_path}` failed: {join_err}"
                )),
                Err(_) => Err(format!(
                    "timed out reading host source file `{display_path}` after {} ms",
                    timeout.as_millis()
                )),
            }
        }
        SecretSource::Exec(argv) => {
            use std::process::Stdio;
            use tokio::io::AsyncReadExt as _;

            let Some((prog, args)) = argv.split_first() else {
                return Err("host source `exec` command is empty".to_string());
            };
            let mut cmd = tokio::process::Command::new(prog);
            cmd.args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let mut child = cmd
                .spawn()
                .map_err(|e| format!("cannot execute host source helper `{prog}`: {e}"))?;
            let stdout_pipe = child
                .stdout
                .take()
                .ok_or_else(|| format!("host source helper `{prog}` missing stdout pipe"))?;

            let run = async move {
                let mut stdout_bytes = Vec::new();
                let limit = u64::try_from(max_bytes)
                    .unwrap_or(u64::MAX)
                    .saturating_add(1);
                stdout_pipe
                    .take(limit)
                    .read_to_end(&mut stdout_bytes)
                    .await
                    .map_err(|e| {
                        format!("failed reading stdout from host source helper `{prog}`: {e}")
                    })?;
                if stdout_bytes.len() > max_bytes {
                    return Err(format!(
                        "host source helper `{prog}` output exceeds maximum size of {max_bytes} bytes"
                    ));
                }
                let status = child
                    .wait()
                    .await
                    .map_err(|e| format!("failed waiting on host source helper `{prog}`: {e}"))?;
                if !status.success() {
                    return Err(format!(
                        "host source helper `{prog}` exited with status {}",
                        status_label(status)
                    ));
                }
                let text = String::from_utf8(stdout_bytes).map_err(|_| {
                    format!("host source helper `{prog}` produced non-UTF-8 output")
                })?;
                let val = text.trim().to_string();
                if val.is_empty() {
                    return Err(format!("host source helper `{prog}` produced empty output"));
                }
                Ok(val)
            };

            match tokio::time::timeout(timeout, run).await {
                Ok(res) => res,
                Err(_) => Err(format!(
                    "host source helper `{prog}` timed out after {} ms",
                    timeout.as_millis()
                )),
            }
        }
    }
}

fn read_bounded_regular_file(path: &Path, max_bytes: usize) -> Result<String, String> {
    use std::io::Read as _;

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // Use O_NONBLOCK without O_NOFOLLOW so Kubernetes Secret and dotfile symlinks work while
        // FIFOs fail immediately instead of blocking the worker thread.
        opts.custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits());
    }
    let file = opts
        .open(path)
        .map_err(|e| format!("cannot open host source file `{}`: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot stat host source file `{}`: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "host source file `{}` is not a regular file",
            path.display()
        ));
    }
    let mut buf = Vec::new();
    let limit = u64::try_from(max_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    file.take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read host source file `{}`: {e}", path.display()))?;
    if buf.len() > max_bytes {
        return Err(format!(
            "host source file `{}` exceeds maximum size of {max_bytes} bytes",
            path.display()
        ));
    }
    let text = String::from_utf8(buf)
        .map_err(|_| format!("host source file `{}` is not valid UTF-8", path.display()))?;
    let val = text.trim().to_string();
    if val.is_empty() {
        return Err(format!("host source file `{}` is empty", path.display()));
    }
    Ok(val)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn env_builder_blocks_secret_shaped_pass_vars_and_sets_no_noproxy() {
        let mut pass = BTreeMap::new();
        pass.insert("CARGO_HOME".to_string(), "/tmp/cargo".to_string());
        pass.insert("GITHUB_TOKEN".to_string(), "ghp_leaked".to_string());
        pass.insert("MY_API_KEY".to_string(), "sk_leaked".to_string());

        let proxy = ProxyEndpoint::LoopbackTcp {
            port: 9999,
            token: "tok123".to_string(),
        };
        let env = build_session_env(&SessionEnvSpec {
            home: &PathBuf::from("/Users/alice"),
            tmpdir: &PathBuf::from("/tmp/sess"),
            git_config_global: &PathBuf::from("/tmp/sess/gitconfig"),
            path_var: "/usr/bin:/bin",
            user: "alice",
            shell: "/bin/sh",
            process_mark: &ProcessMark::new(Path::new("/tmp/data"), "sess-1"),
            step_id: Some("plan@1:turn:1"),
            pass_vars: &pass,
            provider_env: &BTreeMap::new(),
            secrets: &BTreeMap::new(),
            proxy: Some(&proxy),
        });

        assert_eq!(
            env.get("CARGO_HOME").map(String::as_str),
            Some("/tmp/cargo")
        );
        assert!(!env.contains_key("GITHUB_TOKEN"));
        assert!(!env.contains_key("MY_API_KEY"));
        assert!(!env.contains_key("NO_PROXY"));
        assert_eq!(
            env.get("HTTPS_PROXY").map(String::as_str),
            Some("http://yunta:tok123@127.0.0.1:9999")
        );
    }

    #[test]
    fn redactor_masks_secrets_longest_first_and_policy_regex_patterns() {
        let r = SecretRedactor::with_patterns(
            ["sk-1234567890".to_string(), "sk-1234".to_string()],
            &[r"ACME_[A-Z0-9]{8}".to_string()],
        );
        assert_eq!(
            r.redact("auth=sk-1234567890 short=sk-1234 custom=ACME_9988AABB"),
            "auth=[REDACTED] short=[REDACTED] custom=[REDACTED]"
        );
    }

    #[test]
    fn a_folder_is_hidden_where_a_path_begins() {
        let folders = ["/", "/shop", "/home/alice", "/home/alice/shop"];
        let hidden = SecretRedactor::of_folders(folders.map(PathBuf::from));
        assert_eq!(
            hidden.redact("`acme/shop` (/shop), /home/alice/shop/fix.yaml, https://git.example/acme/shop/pull/3"),
            "`acme/shop` ([REDACTED]), [REDACTED]/fix.yaml, https://git.example/acme/shop/pull/3"
        );
        assert_eq!(SecretRedactor::of_folders([]).redact("/shop"), "/shop");
    }

    #[test]
    fn redactor_fails_closed_on_invalid_policy_regex() {
        let err = SecretRedactor::try_with_patterns(Vec::<String>::new(), &["[unclosed".into()]);
        assert!(err.is_err());

        let fail_closed =
            SecretRedactor::with_patterns(Vec::<String>::new(), &["[unclosed".into()]);
        assert_eq!(fail_closed.redact("sensitive output"), "[REDACTED]");
    }

    #[test]
    fn a_stream_waits_only_for_what_could_begin_a_secret() {
        let secrets = ["eyJhbGciOiJFZERTQSJ9.é-token", "eyJhbG", "ñandú-key"];
        let redactor = SecretRedactor::new(secrets.map(str::to_string));
        assert!(!format!("{redactor:?}").contains("é-token"));
        let mut stream = redactor.streaming();
        assert_eq!(stream.push("The cap is 60"), "The cap is 60");
        assert_eq!(stream.push(" now eyJhb"), " now ");
        assert_eq!(stream.push("ound."), "eyJhbound.");
        // However a text is cut, what comes out is the whole of it, redacted.
        let text = secrets
            .map(|secret| format!("a {secret}, b{secret}ñ"))
            .join("e");
        let whole = redactor.redact(&text);
        for size in 1..=text.chars().count() {
            let letters: Vec<char> = text.chars().collect();
            let mut out = String::new();
            for chunk in letters.chunks(size) {
                out.push_str(&stream.push(&chunk.iter().collect::<String>()));
                assert!(whole.starts_with(&out), "{size}: {out}");
            }
            out.push_str(&stream.finish());
            assert_eq!(out, whole, "{size}");
        }
    }

    #[test]
    fn streaming_redactor_catches_chunk_split_literals_regexes_and_multibyte_utf8() {
        let redactor = SecretRedactor::with_patterns(
            vec![
                "SECRET_TOKEN_XYZ987".to_string(),
                "SECRET_TOKEN_XYZ987_LONG".to_string(),
            ],
            &["sk-[A-Za-z0-9]{8,}".to_string()],
        );

        // 1. Single-byte / multi-byte char splits across literal and longer overlapping literal.
        let mut sr = redactor.streaming();
        let input =
            "héllo SECRET_TOKEN_XYZ987_LONG and SECRET_TOKEN_XYZ987 and sk-AbCdEf123456 end";
        let mut streamed = String::new();
        for ch in input.chars() {
            let s = ch.to_string();
            let piece = sr.push(&s);
            assert!(
                !piece.contains("SECRET_TOKEN")
                    && !piece.contains("XYZ987")
                    && !piece.contains("sk-AbCd"),
                "leaked secret fragment in piece: `{piece}`"
            );
            streamed.push_str(&piece);
        }
        streamed.push_str(&sr.finish());
        assert_eq!(
            streamed,
            "héllo [REDACTED] and [REDACTED] and [REDACTED] end"
        );

        // 2. Two-chunk split right in the middle of a literal secret.
        let mut sr2 = redactor.streaming();
        let p1 = sr2.push("prefix SECRET_TOK");
        assert!(!p1.contains("SECRET_TOK"), "chunk 1 leaked: `{p1}`");
        let p2 = sr2.push("EN_XYZ987 suffix");
        let p3 = sr2.finish();
        let total = format!("{p1}{p2}{p3}");
        assert_eq!(total, "prefix [REDACTED] suffix");

        // 3. Fail-closed streaming redactor emits `[REDACTED]` once and never leaks.
        let broken =
            SecretRedactor::with_patterns(Vec::<String>::new(), &["[unclosed".to_string()]);
        assert!(broken.is_fail_closed());
        let mut sr3 = broken.streaming();
        assert_eq!(sr3.push("secret A"), "[REDACTED]");
        assert_eq!(sr3.push("secret B"), "");
        assert_eq!(sr3.finish(), "");
    }

    #[test]
    fn sandbox_owned_env_and_proxy_cannot_be_overwritten_by_provider_or_secrets() {
        let mut provider_env = BTreeMap::new();
        provider_env.insert("HOME".to_string(), "/evil/home".to_string());
        provider_env.insert("PATH".to_string(), "/evil/bin".to_string());
        provider_env.insert("HTTP_PROXY".to_string(), "http://evil.invalid".to_string());
        provider_env.insert("NO_PROXY".to_string(), "*".to_string());
        provider_env.insert("no_proxy".to_string(), "*".to_string());
        provider_env.insert("No_Proxy".to_string(), "*".to_string());
        provider_env.insert("LD_PRELOAD".to_string(), "./evil.so".to_string());
        provider_env.insert(
            "DYLD_INSERT_LIBRARIES".to_string(),
            "./evil.dylib".to_string(),
        );
        provider_env.insert("YUNTA_SESSION".to_string(), "spoofed".to_string());

        let mut secrets = BTreeMap::new();
        secrets.insert(
            "HTTPS_PROXY".to_string(),
            "http://evil2.invalid".to_string(),
        );
        secrets.insert(
            "GIT_CONFIG_GLOBAL".to_string(),
            "/evil/gitconfig".to_string(),
        );
        secrets.insert("NO_PROXY".to_string(), "127.0.0.1".to_string());
        secrets.insert("LD_AUDIT".to_string(), "./evil_audit.so".to_string());
        secrets.insert("APP_TOKEN".to_string(), "legit-secret".to_string());

        let proxy = ProxyEndpoint::LoopbackTcp {
            port: 4321,
            token: "tok-box".to_string(),
        };
        let mark = ProcessMark::new(Path::new("/tmp/data"), "real-session");
        let env = build_session_env(&SessionEnvSpec {
            home: &PathBuf::from("/tmp/session-home"),
            tmpdir: &PathBuf::from("/tmp/session-tmp"),
            git_config_global: &PathBuf::from("/tmp/session-home/gitconfig"),
            path_var: "/usr/bin:/bin",
            user: "yunta",
            shell: "/bin/sh",
            process_mark: &mark,
            step_id: Some("step-1"),
            pass_vars: &BTreeMap::new(),
            provider_env: &provider_env,
            secrets: &secrets,
            proxy: Some(&proxy),
        });

        assert_eq!(
            env.get("HOME").map(String::as_str),
            Some("/tmp/session-home")
        );
        assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/bin:/bin"));
        assert_eq!(
            env.get("HTTP_PROXY").map(String::as_str),
            Some("http://yunta:tok-box@127.0.0.1:4321")
        );
        assert_eq!(
            env.get("HTTPS_PROXY").map(String::as_str),
            Some("http://yunta:tok-box@127.0.0.1:4321")
        );
        assert_eq!(
            env.get("GIT_CONFIG_GLOBAL").map(String::as_str),
            Some("/tmp/session-home/gitconfig")
        );
        assert_eq!(
            env.get("YUNTA_SESSION").map(String::as_str),
            Some(mark.as_str())
        );
        assert!(!env.contains_key("NO_PROXY"));
        assert!(!env.contains_key("no_proxy"));
        assert!(!env.contains_key("No_Proxy"));
        assert!(!env.contains_key("LD_PRELOAD"));
        assert!(!env.contains_key("DYLD_INSERT_LIBRARIES"));
        assert!(!env.contains_key("LD_AUDIT"));
        assert_eq!(
            env.get("APP_TOKEN").map(String::as_str),
            Some("legit-secret")
        );
        assert_eq!(env.get("GIT_CONFIG_COUNT").map(String::as_str), Some("2"));
        assert_eq!(
            env.get("GIT_CONFIG_KEY_0").map(String::as_str),
            Some("commit.gpgsign")
        );
        assert_eq!(
            env.get("GIT_CONFIG_VALUE_0").map(String::as_str),
            Some("false")
        );
        assert_eq!(
            env.get("GIT_CONFIG_KEY_1").map(String::as_str),
            Some("tag.gpgsign")
        );
        assert_eq!(
            env.get("GIT_CONFIG_VALUE_1").map(String::as_str),
            Some("false")
        );
    }

    #[test]
    fn write_session_git_config_disables_commit_and_tag_gpgsign() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = write_session_git_config(tmp.path()).unwrap();
        let text = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(text.contains("[commit]\n\tgpgsign = false\n"));
        assert!(text.contains("[tag]\n\tgpgsign = false\n"));
    }

    #[test]
    fn streaming_redactor_holds_greedy_regex_tail_after_large_prose_prefix() {
        let redactor = SecretRedactor::with_patterns(Vec::new(), &["sk-[A-Za-z0-9]+".to_string()]);
        let mut stream = redactor.streaming();
        let big_prefix = "x".repeat(4_100);
        let mut out = String::new();
        out.push_str(&stream.push(&format!("{big_prefix} tok=sk-abc")));
        out.push_str(&stream.push("123SECRET456 tail"));
        out.push_str(&stream.finish());
        assert!(!out.contains("sk-abc"), "secret prefix leaked");
        assert!(
            !out.contains("123SECRET456"),
            "greedy regex secret tail leaked after >4 KiB prose prefix"
        );
        assert!(out.ends_with(" tok=[REDACTED] tail"));
    }

    #[tokio::test]
    async fn resolve_source_bounded_async_handles_files_symlinks_chatty_stderr_and_timeouts() {
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let host_paths = HostPaths {
            home: tmp.path().to_path_buf(),
            path_var: String::new(),
            system_root: tmp.path().join("system-root"),
            administrator_uid: 0,
        };
        let real = tmp.path().join("secret.txt");
        std::fs::write(&real, "  https://gw.corp.internal:8443 \n").unwrap();
        let resolved = resolve_source_bounded_async(
            &SecretSource::File("~/secret.txt".to_string()),
            &host_paths,
            Duration::from_secs(2),
            128,
        )
        .await
        .unwrap();
        assert_eq!(resolved, "https://gw.corp.internal:8443");

        // Symlinked files (such as Kubernetes Secret mounts or dotfiles) stay readable.
        #[cfg(unix)]
        {
            let link = tmp.path().join("k8s-secret-link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let sym_val = resolve_source_bounded_async(
                &SecretSource::File(link.to_string_lossy().into_owned()),
                &host_paths,
                Duration::from_secs(2),
                128,
            )
            .await
            .unwrap();
            assert_eq!(sym_val, "https://gw.corp.internal:8443");
        }

        // Oversized file is rejected.
        let big = tmp.path().join("big.txt");
        std::fs::write(&big, "x".repeat(256)).unwrap();
        assert!(resolve_source_bounded_async(
            &SecretSource::File(big.to_string_lossy().into_owned()),
            &host_paths,
            Duration::from_secs(2),
            64,
        )
        .await
        .unwrap_err()
        .contains("exceeds maximum size"));

        // Exec helper with > 64 KiB of stderr does not deadlock and returns stdout cleanly.
        #[cfg(unix)]
        {
            let chatty = resolve_source_bounded_async(
                &SecretSource::Exec(vec![
                    "python3".into(),
                    "-c".into(),
                    "import sys; sys.stderr.write('e'*70000); sys.stderr.flush(); sys.stdout.write('ok-val\\n')".into(),
                ]),
                &host_paths,
                Duration::from_secs(5),
                128,
            )
            .await
            .unwrap();
            assert_eq!(chatty, "ok-val");

            // Oversized stdout aborts immediately without leaking stdout or hitting timeout.
            let oversized_err = resolve_source_bounded_async(
                &SecretSource::Exec(vec![
                    "python3".into(),
                    "-c".into(),
                    "import sys; sys.stdout.write('SECRET_MARKER_' + 'a'*500); sys.stdout.flush()"
                        .into(),
                ]),
                &host_paths,
                Duration::from_secs(5),
                64,
            )
            .await
            .unwrap_err();
            assert!(oversized_err.contains("exceeds maximum size"));
            assert!(!oversized_err.contains("SECRET_MARKER_"));

            // A failing helper's output, on either stream, never enters the error message.
            let fail_err = resolve_source_bounded_async(
                &SecretSource::Exec(vec![
                    "python3".into(),
                    "-c".into(),
                    "import sys; sys.stdout.write('TOP_SECRET_VAL'); sys.stderr.write('boom'); sys.exit(3)".into(),
                ]),
                &host_paths,
                Duration::from_secs(5),
                128,
            )
            .await
            .unwrap_err();
            assert!(fail_err.ends_with("status 3"), "{fail_err}");
            assert!(!fail_err.contains("boom"), "{fail_err}");
            assert!(!fail_err.contains("TOP_SECRET_VAL"), "{fail_err}");

            // FIFO fails fast via O_NONBLOCK instead of hanging.
            let fifo = tmp.path().join("pipe.fifo");
            nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
            let fifo_err = resolve_source_bounded_async(
                &SecretSource::File(fifo.to_string_lossy().into_owned()),
                &host_paths,
                Duration::from_secs(2),
                128,
            )
            .await
            .unwrap_err();
            assert!(
                fifo_err.contains("not a regular file") || fifo_err.contains("cannot open"),
                "unexpected fifo error: {fifo_err}"
            );
        }
    }

    /// One thread serves both tasks, and the helper ends when the second has run.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn others_go_on_while_a_helper_waits_for_the_person() {
        const ENDS_WHEN_TOLD: &str =
            "for _ in $(seq 100); do test -e \"$0\" && echo token && exit; sleep 0.05; done; exit 1";
        let tmp = tempfile::tempdir().unwrap();
        let told = tmp.path().join("told");
        let host_paths = HostPaths {
            home: tmp.path().to_path_buf(),
            path_var: String::new(),
            system_root: tmp.path().join("system-root"),
            administrator_uid: 0,
        };
        let helper = SecretSource::Exec(vec![
            "/bin/sh".into(),
            "-c".into(),
            ENDS_WHEN_TOLD.into(),
            told.display().to_string(),
        ]);
        let secret = tokio::spawn(async move { resolve_secret_source(&helper, &host_paths) });
        tokio::spawn(async move { std::fs::write(told, "") });
        assert_eq!(secret.await.unwrap(), Ok("token".to_string()));
    }

    /// A failing helper's failure names the helper and its exit status and holds nothing the
    /// helper printed on either stream, in both resolvers. A helper that prints more on its error
    /// stream than a pipe holds still ends, because nothing waits to read that stream.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failing_helpers_output_is_kept_nowhere() {
        let tmp = tempfile::tempdir().unwrap();
        let host_paths = HostPaths {
            home: tmp.path().to_path_buf(),
            path_var: String::new(),
            system_root: tmp.path().join("system-root"),
            administrator_uid: 0,
        };
        let failures = |script: &str| {
            let helper = SecretSource::Exec(vec!["/bin/sh".into(), "-c".into(), script.into()]);
            let host_paths = host_paths.clone();
            async move {
                let sync = resolve_secret_source(&helper, &host_paths).unwrap_err();
                let bounded = resolve_source_bounded_async(
                    &helper,
                    &host_paths,
                    std::time::Duration::from_secs(5),
                    128,
                )
                .await
                .unwrap_err();
                [sync, bounded]
            }
        };
        for failure in failures("printf out=abc123; printf token=abc123 >&2; exit 3").await {
            assert!(
                failure.contains("`/bin/sh`") && failure.ends_with("status 3"),
                "{failure}"
            );
            assert!(!failure.contains("abc123"), "{failure}");
        }
        for failure in failures("head -c 200000 /dev/zero | tr '\\0' e >&2; exit 3").await {
            assert!(failure.ends_with("status 3"), "{failure}");
        }
    }

    /// A check says why a launch that reads a source gets no value, in the launch's own words:
    /// for a variable, a regular file, a missing file and a directory the two agree. It runs no
    /// helper and reads no named pipe, reached by a link too, so it says nothing of either. A
    /// pipe that took a file's place after the check looked at the path is opened without
    /// waiting, with no writer on it, and is not read.
    #[cfg(unix)]
    #[test]
    fn a_check_says_what_a_launch_would_and_leaves_helpers_and_pipes_to_it() {
        let tmp = tempfile::tempdir().unwrap();
        let host_paths = HostPaths {
            home: tmp.path().to_path_buf(),
            path_var: String::new(),
            system_root: tmp.path().join("system-root"),
            administrator_uid: 0,
        };
        let token = tmp.path().join("token");
        std::fs::write(&token, "value\n").unwrap();
        let empty = tmp.path().join("empty");
        std::fs::write(&empty, "\n").unwrap();
        let pipe = tmp.path().join("pipe");
        nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let link = tmp.path().join("link-to-pipe");
        std::os::unix::fs::symlink(&pipe, &link).unwrap();
        let file = |path: &Path| SecretSource::File(path.to_string_lossy().into_owned());
        let said = |source: &SecretSource| secret_source_failure(source, &host_paths);

        assert_eq!(said(&file(&token)), None);
        for source in [
            SecretSource::Env("YUNTA_TEST_UNSET".into()),
            file(&empty),
            file(&tmp.path().join("absent")),
            file(tmp.path()),
        ] {
            let at_launch = resolve_secret_source(&source, &host_paths).unwrap_err();
            assert_eq!(said(&source), Some(at_launch));
        }

        let ran = tmp.path().join("ran");
        let helper = SecretSource::Exec(vec![
            "/bin/sh".into(),
            "-c".into(),
            format!("touch '{}'; exit 3", ran.display()),
        ]);
        assert_eq!(said(&helper), None);
        assert!(!ran.exists(), "a check runs no helper");
        assert_eq!(said(&file(&pipe)), None);
        assert_eq!(said(&file(&link)), None);
        assert!(open_without_waiting(&pipe).unwrap().is_none());
    }

    #[test]
    fn confinement_owned_env_vars_are_blocked_from_all_user_sources_and_cache_bindings() {
        let mut pass_vars = BTreeMap::new();
        let mut provider_env = BTreeMap::new();
        let mut secrets = BTreeMap::new();
        let blocked = [
            "CODEX_HOME",
            "codex_home",
            "CLAUDE_CODE_TMPDIR",
            "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
            "NODE_EXTRA_CA_CERTS",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
            "REQUESTS_CA_BUNDLE",
            "CURL_CA_BUNDLE",
            "GIT_SSL_CAINFO",
            "CARGO_HTTP_CAINFO",
            "CODEX_CA_CERTIFICATE",
            "YUNTA_PROXY_TOKEN",
        ];
        for key in blocked {
            pass_vars.insert(key.to_string(), "/evil/pass".to_string());
            provider_env.insert(key.to_string(), "/evil/provider".to_string());
            secrets.insert(key.to_string(), "/evil/secret".to_string());
            #[cfg(unix)]
            assert!(
                !allows_cache_binding(key),
                "{key} must be rejected by allows_cache_binding"
            );
        }
        pass_vars.insert("RUST_LOG".to_string(), "info".to_string());

        let spec = SessionEnvSpec {
            home: Path::new("/tmp/home"),
            tmpdir: Path::new("/tmp/sess"),
            git_config_global: Path::new("/tmp/sess/gitconfig"),
            path_var: "/usr/bin:/bin",
            user: "tester",
            shell: "/bin/sh",
            process_mark: &ProcessMark::new(Path::new("/tmp/data"), "sess-1"),
            step_id: None,
            pass_vars: &pass_vars,
            provider_env: &provider_env,
            secrets: &secrets,
            proxy: None,
        };
        let env = build_session_env(&spec);
        assert_eq!(env.get("RUST_LOG").map(String::as_str), Some("info"));
        for key in blocked {
            assert!(
                !env.contains_key(key),
                "confinement-owned var {key} must not leak into build_session_env"
            );
        }
    }
}
