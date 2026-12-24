//! What this machine's administrator imposes on a CLI: the managed settings files the catalog
//! names ([`yunta_provider_catalog::ManagedSettings`]), read under [`HostPaths::system_root`] by
//! every launch of a built-in CLI ([`crate::launch::resolve_provider`] carries them in its value)
//! and by the probe to show them. Yunta never writes them and never works around them: the CLI
//! applies them above anything a launch passes, so a base URL they impose that the launch does not
//! open refuses the launch (`machine_route_issue`), and a session's record names the keys they
//! set.
//!
//! The files are read in the order the CLI merges them, and a later file's value for a key
//! replaces an earlier one's, which is how a nested object merges key by key. A credential's value
//! is never kept, only that a file sets it. A base URL is kept as its scheme, host, port and path
//! ([`ImposedBaseUrl`]): a user name, password, query or fragment never enters the value, so no
//! print, probe, issue or event can carry one, and one the file wrote refuses the launch as the
//! URL's defect. A file that exists but cannot be read, or is larger than the bound, imposes
//! nothing on a CLI the same account runs and refuses no launch; the probe lists it, and the
//! egress proxy still denies a route the launch does not declare. The helper command a file
//! names is kept with the file it came from and whether the machine's administrator owns that
//! file, because only then may the probe run it outside the sandbox. Reading a file and then
//! deciding from it is the shape: an engine that looked up `/Library` itself could not be pointed
//! at a test's directory.

use std::path::{Path, PathBuf};

use serde_json::Value;
use yunta_domain::config::{parse_and_validate_gateway_url, GatewayAccess, KnownCli};
use yunta_domain::launch::{GatewaySource, ImposedUrlDefect, ProviderIssue};
use yunta_provider_catalog::{ManagedFormat, ManagedKey};
use yunta_sandbox::host_paths::HostPaths;
use yunta_sandbox::proxy::validate_port_policy;

/// 256 KiB bounds one managed settings file: a policy is a few kilobytes, a runaway file is not
/// read.
const MAX_MANAGED_FILE_BYTES: u64 = 256 * 1024;

/// What this machine's managed settings impose on one CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineSettings {
    /// The CLI as its own documentation names it: who applies these settings.
    pub applied_by: &'static str,
    /// The files read, in the order the CLI merges them.
    pub files: Vec<PathBuf>,
    /// Each value a file sets that changes a launch, in catalog order.
    pub settings: Vec<MachineSetting>,
    /// The base URL the files send the CLI's model traffic to.
    pub base_url: Option<ImposedBaseUrl>,
    /// The command the CLI runs to obtain its credential.
    pub helper: Option<ManagedHelper>,
    /// Files that exist but give nothing: the file and why.
    pub unreadable: Vec<(PathBuf, String)>,
}

/// One value a managed file sets that changes a launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineSetting {
    /// The key as the CLI spells it (`env.ANTHROPIC_BASE_URL`, `apiKeyHelper`).
    pub key: String,
    /// The value as the file writes it, a base URL as [`ImposedBaseUrl::url`] keeps it; `None`
    /// for a credential, whose value is never kept, and for a base URL that does not parse.
    pub value: Option<String>,
}

/// A base URL the managed settings impose, as Yunta keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImposedBaseUrl {
    /// The managed key that names it, as the CLI spells it.
    pub key: String,
    /// Its scheme, host, port and path; `None` when the value does not parse as a URL with a
    /// host.
    pub url: Option<String>,
    /// What the value as the file writes it carries that a gateway URL may not, found before
    /// anything was taken out of it.
    pub defect: Option<ImposedUrlDefect>,
}

impl ImposedBaseUrl {
    /// `raw` under `key`, with its user name, password, query and fragment taken out and their
    /// presence kept as the defect.
    fn from_written(key: String, raw: &str) -> Self {
        let parsed = url::Url::parse(raw.trim()).ok();
        let Some((parsed, host)) =
            parsed.and_then(|url| url.host_str().map(str::to_string).map(|host| (url, host)))
        else {
            return Self {
                key,
                url: None,
                defect: Some(ImposedUrlDefect::Unparsable),
            };
        };
        let defect = if !parsed.username().is_empty() || parsed.password().is_some() {
            Some(ImposedUrlDefect::Credentials)
        } else if parsed.query().is_some() || parsed.fragment().is_some() {
            Some(ImposedUrlDefect::Query)
        } else {
            None
        };
        let port = parsed
            .port()
            .map(|port| format!(":{port}"))
            .unwrap_or_default();
        let path = match parsed.path() {
            "/" => "",
            path => path,
        };
        Self {
            key,
            url: Some(format!("{}://{host}{port}{path}", parsed.scheme())),
            defect,
        }
    }
}

/// The shell command a managed file names for the CLI's credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedHelper {
    /// The key as the CLI spells it.
    pub key: String,
    /// The command, run with `/bin/sh -c`.
    pub command: String,
    /// The file that names it.
    pub file: PathBuf,
    /// Whether the machine's administrator owns that file and no one else can write it.
    pub administrator_owned: bool,
}

/// What `cli`'s managed settings files impose on this machine, or `None` when the catalog names no
/// files for this operating system or none of them exists.
#[must_use]
pub fn read_machine_settings(cli: KnownCli, host_paths: &HostPaths) -> Option<MachineSettings> {
    let managed = cli.profile().managed.as_ref()?;
    let files = managed.files_here()?;
    let mut candidates = vec![host_paths.system_path(files.file)];
    if let Some(dir) = files.drop_in_dir {
        candidates.extend(drop_in_files(
            &host_paths.system_path(dir),
            managed.format.extension(),
        ));
    }
    let mut read = Vec::new();
    let mut unreadable = Vec::new();
    for path in candidates {
        if std::fs::symlink_metadata(&path).is_err() {
            continue;
        }
        match read_document(&path, managed.format) {
            Ok(document) => read.push((path, document)),
            Err(why) => unreadable.push((path, why)),
        }
    }
    if read.is_empty() && unreadable.is_empty() {
        return None;
    }
    let last = |key: &ManagedKey| -> Option<(String, String, PathBuf)> {
        read.iter()
            .rev()
            .find_map(|(path, document)| lookup(document, key).map(|(k, v)| (k, v, path.clone())))
    };
    let mut settings = Vec::new();
    let base_url = managed
        .base_url
        .iter()
        .find_map(last)
        .map(|(key, raw, _)| ImposedBaseUrl::from_written(key, &raw));
    if let Some(imposed) = &base_url {
        settings.push(MachineSetting {
            key: imposed.key.clone(),
            value: imposed.url.clone(),
        });
    }
    for key in managed.credentials {
        if let Some((key, _, _)) = last(key) {
            settings.push(MachineSetting { key, value: None });
        }
    }
    let helper = managed
        .credential_helper
        .as_ref()
        .and_then(last)
        .map(|(key, command, file)| {
            settings.push(MachineSetting {
                key: key.clone(),
                value: Some(command.clone()),
            });
            ManagedHelper {
                administrator_owned: administrator_owns(&file, host_paths.administrator_uid),
                key,
                command,
                file,
            }
        });
    Some(MachineSettings {
        applied_by: cli.profile().name,
        files: read.into_iter().map(|(path, _)| path).collect(),
        settings,
        base_url,
        helper,
        unreadable,
    })
}

/// The route rule, the one place it is decided: the issue a base URL the managed settings impose
/// raises when the launch does not open it, because the CLI sends its traffic there whatever the
/// launch passes and the sandbox refuses what the configuration does not declare. A URL that
/// cannot be a gateway URL refuses the launch with its defect, because no declaration could
/// open it. `None` when the launch's `gateway`, given as its origin and how it was obtained, is
/// at that origin, or a public URL's host is among the `hosts` the provider opens by name and
/// its port is the one the egress proxy lets that scheme reach a named host on; on another port
/// the proxy refuses the CLI's traffic inside the session, so the URL counts as one nothing
/// opens. The issue says whether Yunta's built-in gateway serves the launch and which host, if
/// any, opens the URL once the provider names it, which decide what repairs it.
pub(crate) fn machine_route_issue(
    provider: &str,
    machine: &MachineSettings,
    gateway: Option<(&str, GatewaySource)>,
    hosts: &[String],
) -> Option<ProviderIssue> {
    let imposed = machine.base_url.as_ref()?;
    let unusable = |defect| {
        Some(ProviderIssue::MachineBaseUrlUnusable {
            provider: provider.to_string(),
            setting: imposed.key.clone(),
            defect,
        })
    };
    let url = match (&imposed.defect, &imposed.url) {
        (Some(defect), _) => return unusable(defect.clone()),
        (None, None) => return unusable(ImposedUrlDefect::Unparsable),
        (None, Some(url)) => url,
    };
    let checked = parse_and_validate_gateway_url(url, GatewayAccess::Public)
        .map(|parsed| (parsed, GatewayAccess::Public))
        .or_else(|_| {
            parse_and_validate_gateway_url(url, GatewayAccess::Private)
                .map(|parsed| (parsed, GatewayAccess::Private))
        });
    let (parsed, access) = match checked {
        Ok(checked) => checked,
        Err(detail) => return unusable(ImposedUrlDefect::Refused { detail }),
    };
    let at_gateway = gateway.is_some_and(|(origin, _)| origin == parsed.origin);
    let openable_by_host = access == GatewayAccess::Public
        && validate_port_policy(parsed.scheme == "https", parsed.port, false);
    let opened_host = openable_by_host
        && hosts.iter().any(|host| {
            host.trim()
                .trim_end_matches('.')
                .eq_ignore_ascii_case(&parsed.host)
        });
    if at_gateway || opened_host {
        return None;
    }
    Some(ProviderIssue::MachineBaseUrlUndeclared {
        provider: provider.to_string(),
        setting: imposed.key.clone(),
        url: url.clone(),
        access,
        builtin_gateway: matches!(gateway, Some((_, GatewaySource::Builtin))),
        openable_host: openable_by_host.then(|| parsed.host.clone()),
    })
}

/// The drop-in files of `dir` with `extension`, hidden ones left out, in alphabetical order.
fn drop_in_files(dir: &Path, extension: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| !name.starts_with('.'))
                && path.extension().and_then(|e| e.to_str()) == Some(extension)
        })
        .collect();
    files.sort();
    files
}

fn read_document(path: &Path, format: ManagedFormat) -> Result<Value, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let bytes = crate::read_at_most(file, MAX_MANAGED_FILE_BYTES)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("larger than {MAX_MANAGED_FILE_BYTES} bytes"))?;
    let text =
        String::from_utf8(bytes).map_err(|_| "stream did not contain valid UTF-8".to_string())?;
    match format {
        ManagedFormat::Json => serde_json::from_str(&text).map_err(|e| e.to_string()),
        ManagedFormat::Toml => toml::from_str::<toml::Value>(&text)
            .map_err(|e| e.to_string())
            .and_then(|value| serde_json::to_value(value).map_err(|e| e.to_string())),
    }
}

/// The key as a reader of the settings writes it and the string the document holds there. A
/// selected entry's key names its selector in place of the entry
/// (`model_providers.<model_provider>.base_url`): the entry's name is a value the file chose, and
/// a key is recorded with the session and shown to a remote reader.
fn lookup(document: &Value, key: &ManagedKey) -> Option<(String, String)> {
    match key {
        ManagedKey::Path(path) => string_at(document, path).map(|v| ((*path).to_string(), v)),
        ManagedKey::Selected {
            selector,
            table,
            field,
        } => {
            let selected = string_at(document, selector)?;
            let value = document.get(table)?.get(&selected)?.get(field)?.as_str()?;
            let value = value.trim();
            (!value.is_empty())
                .then(|| (format!("{table}.<{selector}>.{field}"), value.to_string()))
        }
    }
}

fn string_at(document: &Value, dotted: &str) -> Option<String> {
    let value = dotted
        .split('.')
        .try_fold(document, |value, key| value.get(key))?
        .as_str()?
        .trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// Whether `file` is a regular file `administrator_uid` owns that neither its group nor others can
/// write.
#[cfg(unix)]
fn administrator_owns(file: &Path, administrator_uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt as _;

    std::fs::symlink_metadata(file).is_ok_and(|meta| {
        meta.file_type().is_file() && meta.uid() == administrator_uid && meta.mode() & 0o022 == 0
    })
}

/// No platform but Unix tells Yunta who owns a file, so no managed file counts as the
/// administrator's there.
#[cfg(not(unix))]
fn administrator_owns(_file: &Path, _administrator_uid: u32) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(root: &Path) -> HostPaths {
        HostPaths {
            home: root.join("home"),
            path_var: String::new(),
            system_root: root.join("system"),
            administrator_uid: 0,
        }
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// The files merge in the CLI's order (the main file, then the drop-ins alphabetically, hidden
    /// ones skipped); a credential's value is never kept; nothing exists, nothing is shown.
    #[test]
    fn managed_files_merge_in_the_clis_order_and_keep_no_credential() {
        let tmp = tempfile::tempdir().unwrap();
        let host = host(tmp.path());
        assert_eq!(read_machine_settings(KnownCli::Claude, &host), None);
        let Some(files) = KnownCli::Claude
            .profile()
            .managed
            .as_ref()
            .and_then(|m| m.files_here())
        else {
            return;
        };
        write(
            &host.system_path(files.file),
            r#"{"env":{"ANTHROPIC_BASE_URL":"https://first.example","ANTHROPIC_AUTH_TOKEN":"sk-secret"},"apiKeyHelper":"/opt/corp/token"}"#,
        );
        let dir = host.system_path(files.drop_in_dir.unwrap());
        write(
            &dir.join("20-route.json"),
            r#"{"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:18787"}}"#,
        );
        write(
            &dir.join(".99-hidden.json"),
            r#"{"env":{"ANTHROPIC_BASE_URL":"https://hidden.example"}}"#,
        );
        let machine = read_machine_settings(KnownCli::Claude, &host).expect("settings");
        assert_eq!(machine.files.len(), 2);
        assert_eq!(
            machine.base_url,
            Some(ImposedBaseUrl {
                key: "env.ANTHROPIC_BASE_URL".to_string(),
                url: Some("http://127.0.0.1:18787".to_string()),
                defect: None,
            })
        );
        let printed = format!("{machine:?}");
        assert!(!printed.contains("sk-secret"), "{printed}");
        assert!(machine.settings.contains(&MachineSetting {
            key: "env.ANTHROPIC_AUTH_TOKEN".to_string(),
            value: None
        }));
        assert_eq!(
            machine.helper.as_ref().map(|h| h.command.as_str()),
            Some("/opt/corp/token")
        );
    }

    /// Codex's base URL is the selected provider's `base_url`, else `openai_base_url`. Its key
    /// names the selector in place of the entry: the entry's name is a value the file chose, and
    /// a key is recorded and shown to a remote reader.
    #[test]
    fn codex_takes_the_selected_providers_base_url() {
        let tmp = tempfile::tempdir().unwrap();
        let host = host(tmp.path());
        let Some(files) = KnownCli::Codex
            .profile()
            .managed
            .as_ref()
            .and_then(|m| m.files_here())
        else {
            return;
        };
        write(
            &host.system_path(files.file),
            "model_provider = \"corp\"\nopenai_base_url = \"https://ignored.example\"\n[model_providers.corp]\nbase_url = \"https://llm.corp.example/openai\"\n",
        );
        let machine = read_machine_settings(KnownCli::Codex, &host).expect("settings");
        assert_eq!(
            machine.base_url,
            Some(ImposedBaseUrl {
                key: "model_providers.<model_provider>.base_url".to_string(),
                url: Some("https://llm.corp.example/openai".to_string()),
                defect: None,
            })
        );
    }

    /// A managed base URL is kept as its scheme, host, port and path: a user name, password or
    /// query never enters the value, its print or the shown setting, and one the file wrote, or a
    /// URL no gateway declaration could open, refuses the launch with its defect.
    #[test]
    fn a_managed_url_keeps_no_credential_and_refuses_what_no_gateway_could_open() {
        let Some(files) = KnownCli::Claude
            .profile()
            .managed
            .as_ref()
            .and_then(|m| m.files_here())
        else {
            return;
        };
        for (written, kept, defect) in [
            (
                "https://u:tok-secret@llm.corp.example/llm",
                Some("https://llm.corp.example/llm"),
                Some(ImposedUrlDefect::Credentials),
            ),
            (
                "https://llm.corp.example:8443/llm?key=sk-live-123#frag-secret",
                Some("https://llm.corp.example:8443/llm"),
                Some(ImposedUrlDefect::Query),
            ),
            ("http://127.0.0.2:9000", Some("http://127.0.0.2:9000"), None),
            ("not a url", None, Some(ImposedUrlDefect::Unparsable)),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let host = host(tmp.path());
            write(
                &host.system_path(files.file),
                &format!(r#"{{"env":{{"ANTHROPIC_BASE_URL":"{written}"}}}}"#),
            );
            let machine = read_machine_settings(KnownCli::Claude, &host).expect("settings");
            let imposed = machine.base_url.clone().expect("a base URL");
            assert_eq!(imposed.url.as_deref(), kept, "{written}");
            assert_eq!(imposed.defect, defect, "{written}");
            assert_eq!(
                machine.settings[0].value.as_deref(),
                kept,
                "the shown setting is the kept URL: {written}"
            );
            let printed = format!("{machine:?}");
            let issue = machine_route_issue("claude", &machine, None, &[]).expect("refused");
            assert_eq!(issue.code(), "machine_base_url_unusable", "{written}");
            for secret in ["tok-secret", "sk-live-123", "frag-secret"] {
                assert!(!printed.contains(secret), "{printed}");
                assert!(!format!("{issue:?}").contains(secret), "{issue:?}");
                assert!(!issue.message(false).contains(secret), "{issue:?}");
            }
            assert!(issue.message(false).contains("env.ANTHROPIC_BASE_URL"));
            assert!(issue.fix(false).contains("ask the administrator"));
            assert!(!issue.message(true).contains("127.0.0.2"), "{issue:?}");
        }
    }
}
