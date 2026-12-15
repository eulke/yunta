//! Fresh from-scratch session environment builder and secret redaction filter.
//!
//! No confined child ever inherits the daemon or caller environment. Variables
//! enter strictly through fixed base keys, non-secret `env.pass` entries, proxy
//! variables (with zero `NO_PROXY`), marks, literal provider env, and declared
//! secrets.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use aho_corasick::{AhoCorasick, AhoCorasickBuilder, MatchKind};
use regex::{Regex, RegexSet};
use yunta_domain::config::SecretSource;

use crate::confinement::ProxyEndpoint;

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

/// Inputs used to construct a clean from-scratch session environment.
#[derive(Debug, Clone)]
pub struct SessionEnvSpec<'a> {
    pub home: &'a Path,
    pub tmpdir: &'a Path,
    pub git_config_global: &'a Path,
    pub path_var: &'a str,
    pub user: &'a str,
    pub shell: &'a str,
    pub session_mark: &'a str,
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

    // 1. Explicit `env.pass` entries (filtering out any secret-shaped or loader-injection names).
    for (k, v) in spec.pass_vars {
        if !is_secret_shaped_var(k)
            && !is_loader_injection_var(k)
            && !BASE_VARS.contains(&k.as_str())
        {
            env.insert(k.clone(), v.clone());
        }
    }

    // 2. Provider non-secret literal variables (never allowing dynamic linker injection).
    for (k, v) in spec.provider_env {
        if !is_loader_injection_var(k) {
            env.insert(k.clone(), v.clone());
        }
    }

    // 3. Declared secrets for this node/provider/MCP server only (never linker injection).
    for (k, v) in spec.secrets {
        if !is_loader_injection_var(k) {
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

    // Hermetic git config inside the box so git never tries to read `~/.gitconfig`.
    env.insert("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string());
    env.insert(
        "GIT_CONFIG_GLOBAL".to_string(),
        spec.git_config_global.to_string_lossy().into_owned(),
    );

    // Proxy settings (never allows `NO_PROXY` bypasses in any casing).
    env.retain(|k, _| {
        !k.eq_ignore_ascii_case("no_proxy")
            && !k.eq_ignore_ascii_case("http_proxy")
            && !k.eq_ignore_ascii_case("https_proxy")
            && !k.eq_ignore_ascii_case("all_proxy")
    });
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
    env.insert("YUNTA_SESSION".to_string(), spec.session_mark.to_string());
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
        "[core]\n\texcludesFile = {}\n\tattributesFile = {}\n\thooksPath = {}\n",
        excludes.display(),
        attributes.display(),
        session_dir.join("empty-hooks").display()
    );
    std::fs::write(&config, body)?;
    Ok(config)
}

/// Redacts known secret values (longest first in a single Aho-Corasick pass)
/// and policy regex patterns (`RegexSet` + fail-closed compilation) from any
/// text leaving a session or daemon.
#[derive(Debug, Clone, Default)]
pub struct SecretRedactor {
    matcher: Option<AhoCorasick>,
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
            pattern_set: None,
            patterns: Vec::new(),
            pattern_compile_failed: true,
        })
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

/// Resolves a declared [`SecretSource`] (`env`, `file`, or `exec`) outside the box.
///
/// Trims trailing newlines from file and command outputs so tokens carry no accidental line breaks.
pub fn resolve_secret_source(source: &SecretSource) -> Result<String, String> {
    match source {
        SecretSource::Env(var) => std::env::var(var)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| format!("environment variable `{var}` is unset or empty")),
        SecretSource::File(raw_path) => {
            let expanded = expand_tilde(raw_path);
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

fn expand_tilde(raw: &str) -> PathBuf {
    let expanded = shellexpand::tilde_with_context(raw, || {
        directories::BaseDirs::new().and_then(|dirs| dirs.home_dir().to_str().map(str::to_owned))
    });
    PathBuf::from(expanded.as_ref())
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
            session_mark: "sess-1",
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
        let env = build_session_env(&SessionEnvSpec {
            home: &PathBuf::from("/tmp/session-home"),
            tmpdir: &PathBuf::from("/tmp/session-tmp"),
            git_config_global: &PathBuf::from("/tmp/session-home/gitconfig"),
            path_var: "/usr/bin:/bin",
            user: "yunta",
            shell: "/bin/sh",
            session_mark: "real-session",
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
            Some("real-session")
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
    }
}
