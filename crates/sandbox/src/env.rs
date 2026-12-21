//! Fresh from-scratch session environment builder and secret redaction filter.
//!
//! No confined child ever inherits the daemon or caller environment. Variables
//! enter strictly through fixed base keys, non-secret `env.pass` entries, proxy
//! variables (with zero `NO_PROXY`), marks, literal provider env, and declared
//! secrets. The launcher binds operator cache directories at process creation.

use std::collections::BTreeMap;
use std::path::Path;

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

/// Returns `true` for confinement-owned variables (isolated provider homes, temporary dirs,
/// and the TLS trust variables a staged [`crate::ca_bundle::CaBundle`] sets) that must not be
/// injected via `env.pass`, provider env, declared secrets, or cache bindings.
#[must_use]
pub fn is_confinement_owned_env_var(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CODEX_HOME" | "CLAUDE_CODE_TMPDIR" | "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST"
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

/// Writes a hermetic session git config file pointing `core.excludesFile` and
/// `core.attributesFile` to empty session-local files so git runs cleanly without
/// reading `~/.gitconfig` or `~/.config/git/ignore`.
pub fn write_session_git_config(session_dir: &Path) -> Result<std::path::PathBuf, std::io::Error> {
    std::fs::create_dir_all(session_dir)?;
    let excludes = session_dir.join("git-excludes");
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

/// Redacts known secret values (longest first in a single Aho-Corasick pass)
/// and policy regex patterns (`RegexSet` + fail-closed compilation) from any
/// text leaving a session or daemon.
#[derive(Debug, Clone, Default)]
pub struct SecretRedactor {
    matcher: Option<AhoCorasick>,
    max_secret_len: usize,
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
        let max_secret_len = secrets.first().map_or(0, String::len);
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
            max_secret_len,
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
            max_secret_len: 0,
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

/// Sliding-window streaming secret redactor that holds back an overlap window equal to the
/// longest configured secret (and up to `STREAMING_REGEX_OVERLAP_BYTES` = 256 bytes when
/// policy regexes are active) so chunk-split secrets are never emitted before their trailing
/// characters arrive. Greedy matches extending to the tail of the buffer are held up to
/// `MAX_STREAMING_REDACT_HOLD_BYTES` (4 KiB) measured from the start of the match; multi-kilobyte
/// patterns (for example full PEM blocks) should use a distinctive short prefix or full-text redaction.
#[derive(Debug, Clone)]
pub struct StreamingRedactor {
    redactor: SecretRedactor,
    pending: String,
    emitted_fail_closed: bool,
}

impl StreamingRedactor {
    fn hold_back_bytes(&self) -> usize {
        let mut hold = self.redactor.max_secret_len.saturating_sub(1);
        if self.redactor.pattern_set.is_some() {
            hold = hold.max(STREAMING_REGEX_OVERLAP_BYTES);
        }
        hold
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
/// path's leading `~` is the home of `host_paths`.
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
            let content = std::fs::read_to_string(&expanded)
                .map_err(|e| format!("cannot read secret file `{}`: {e}", expanded.display()))?;
            let val = content.trim().to_string();
            if val.is_empty() {
                return Err(format!("secret file `{}` is empty", expanded.display()));
            }
            Ok(val)
        }
        SecretSource::Exec(argv) => {
            let Some((prog, args)) = argv.split_first() else {
                return Err("secret `exec` command is empty".to_string());
            };
            let output = std::process::Command::new(prog)
                .args(args)
                .output()
                .map_err(|e| format!("cannot execute secret helper `{prog}`: {e}"))?;
            if !output.status.success() {
                let status_label = output
                    .status
                    .code()
                    .map_or_else(|| "signal".to_string(), |c| c.to_string());
                return Err(format!(
                    "secret helper `{prog}` exited with status {status_label}: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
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

/// Maximum stderr bytes retained from a failing `exec` host source helper (`4 KiB`).
const MAX_EXEC_SOURCE_STDERR_BYTES: usize = 4 * 1024;

/// Chunk size for draining child `stderr` to EOF without deadlocking on full pipes (`1 KiB`).
const EXEC_SOURCE_STDERR_CHUNK_BYTES: usize = 1024;

/// Resolves a host-side [`SecretSource`] (`env`, `file`, or `exec`) asynchronously with strict
/// timeout and byte limits, without leaking `stdout` in error messages.
///
/// - `File` expands `~/` against the home of `host_paths`, opens with `O_NONBLOCK` on Unix (following
///   Kubernetes Secret and dotfile symlinks while rejecting FIFOs without blocking), verifies
///   a regular file, and enforces `max_bytes`.
/// - `Exec` spawns `tokio::process::Command` with `kill_on_drop(true)`, reads `stdout` bounded
///   to `max_bytes + 1` (aborting immediately on overflow), and drains `stderr` to EOF while
///   retaining at most `MAX_EXEC_SOURCE_STDERR_BYTES`.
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
            let prog_name = prog.clone();
            let mut cmd = tokio::process::Command::new(prog);
            cmd.args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            let mut child = cmd
                .spawn()
                .map_err(|e| format!("cannot execute host source helper `{prog_name}`: {e}"))?;
            let stdout_pipe = child
                .stdout
                .take()
                .ok_or_else(|| format!("host source helper `{prog_name}` missing stdout pipe"))?;
            let stderr_pipe = child
                .stderr
                .take()
                .ok_or_else(|| format!("host source helper `{prog_name}` missing stderr pipe"))?;

            let run = async move {
                let read_stdout = async move {
                    let mut buf = Vec::new();
                    let limit = u64::try_from(max_bytes)
                        .unwrap_or(u64::MAX)
                        .saturating_add(1);
                    stdout_pipe
                        .take(limit)
                        .read_to_end(&mut buf)
                        .await
                        .map_err(|e| {
                            format!(
                                "failed reading stdout from host source helper `{prog_name}`: {e}"
                            )
                        })?;
                    if buf.len() > max_bytes {
                        return Err(format!(
                            "host source helper `{prog_name}` output exceeds maximum size of {max_bytes} bytes"
                        ));
                    }
                    Ok::<Vec<u8>, String>(buf)
                };

                let drain_stderr = async move {
                    let mut reader = stderr_pipe;
                    let mut kept = Vec::new();
                    let mut chunk = [0u8; EXEC_SOURCE_STDERR_CHUNK_BYTES];
                    loop {
                        match reader.read(&mut chunk).await {
                            Ok(0) => break,
                            Ok(n) => {
                                if kept.len() < MAX_EXEC_SOURCE_STDERR_BYTES {
                                    let room = MAX_EXEC_SOURCE_STDERR_BYTES - kept.len();
                                    let take = n.min(room);
                                    if let Some(slice) = chunk.get(..take) {
                                        kept.extend_from_slice(slice);
                                    }
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    Ok::<Vec<u8>, String>(kept)
                };

                let (stdout_bytes, stderr_bytes) = tokio::try_join!(read_stdout, drain_stderr)?;
                let status = child
                    .wait()
                    .await
                    .map_err(|e| format!("failed waiting on host source helper `{prog}`: {e}"))?;
                if !status.success() {
                    let status_label = status
                        .code()
                        .map_or_else(|| "signal".to_string(), |c| c.to_string());
                    let err_preview = String::from_utf8_lossy(&stderr_bytes);
                    let trimmed_err = err_preview.trim();
                    if trimmed_err.is_empty() {
                        return Err(format!(
                            "host source helper `{prog}` exited with status {status_label}"
                        ));
                    }
                    return Err(format!(
                        "host source helper `{prog}` exited with status {status_label}: {trimmed_err}"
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
    fn redactor_fails_closed_on_invalid_policy_regex() {
        let err = SecretRedactor::try_with_patterns(Vec::<String>::new(), &["[unclosed".into()]);
        assert!(err.is_err());

        let fail_closed =
            SecretRedactor::with_patterns(Vec::<String>::new(), &["[unclosed".into()]);
        assert_eq!(fail_closed.redact("sensitive output"), "[REDACTED]");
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
    async fn resolve_source_bounded_async_handles_files_symlinks_caps_chatty_stderr_and_timeouts() {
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

            // Failing helper never leaks stdout into error message.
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
            assert!(fail_err.contains("boom"));
            assert!(!fail_err.contains("TOP_SECRET_VAL"));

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
