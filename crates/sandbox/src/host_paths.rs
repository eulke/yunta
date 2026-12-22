//! The account the daemon runs as: its home directory and its executable search path, plus where
//! the machine keeps the files its administrator manages and which account that administrator is.
//!
//! A binary entry point reads them once with [`HostPaths::from_process`] and passes the value
//! down; nothing below it looks any of them up. One value means a test hands a temporary home and
//! every launch, discovery and check agrees with the daemon about where the home is and which
//! `PATH` finds a binary. Looking the home up where it is needed is the simpler shape, and it
//! is rejected because each lookup can disagree with the others and a test cannot replace it
//! without changing the process environment every other test shares.
//!
//! The value also owns the two rules that place a path under the home: a path a person wrote
//! ([`HostPaths::expand_tilde`]) and a provider catalog entry ([`HostPaths::under_home`]).

use std::path::{Path, PathBuf};

/// `PATH` for a daemon started without one: the system directories plus the two places a
/// package manager installs command-line tools on macOS (`/usr/local/bin` on Intel,
/// `/opt/homebrew/bin` on Apple silicon).
const FALLBACK_PATH_VAR: &str = "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin";

/// The home directory and the executable search path of the account the daemon runs as, and the
/// machine's own files.
///
/// Not [`yunta_domain::config::HostConfig`]: that is what the machine, organization and person
/// layers say; this is what the operating system says about the account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPaths {
    /// The account's home directory.
    pub home: PathBuf,
    /// The account's executable search path, in the `PATH` syntax of the platform.
    pub path_var: String,
    /// The directory a machine-wide path (a CLI's managed settings under `/Library` or `/etc`)
    /// is read under: `/` for the running process, a temporary directory in a test.
    pub system_root: PathBuf,
    /// The user id that owns the files the machine's administrator manages: 0, the superuser, for
    /// the running process. A managed file owned by anyone else, or writable by others, is not
    /// the administrator's.
    pub administrator_uid: u32,
}

impl HostPaths {
    /// Reads the home and `PATH` of the current process. The only lookup of either: a binary
    /// entry point calls it once. A process with no `PATH` or an empty one gets the system
    /// directories plus the two Homebrew prefixes; one whose account has no home gets `/tmp`.
    #[must_use]
    pub fn from_process() -> Self {
        let home = directories::BaseDirs::new()
            .map(|dirs| dirs.home_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let path_var = std::env::var("PATH")
            .ok()
            .filter(|path| !path.is_empty())
            .unwrap_or_else(|| FALLBACK_PATH_VAR.to_string());
        Self {
            home,
            path_var,
            system_root: PathBuf::from("/"),
            administrator_uid: 0,
        }
    }

    /// A machine-wide path as `system_root` places it: `/Library/...` under the root of this
    /// value.
    #[must_use]
    pub fn system_path(&self, absolute: &str) -> PathBuf {
        self.system_root.join(absolute.trim_start_matches('/'))
    }

    /// A path a person wrote (`permissions.read.*`, `network.ca_bundle`, a secret's `file:`
    /// source, `skills_paths`): a leading `~` or `~/` becomes the home, anything else stays as
    /// written. Not [`Self::under_home`], which also places a relative entry under the home.
    #[must_use]
    pub fn expand_tilde(&self, raw: &str) -> PathBuf {
        if raw == "~" {
            return self.home.clone();
        }
        match raw.strip_prefix("~/") {
            Some(rest) => self.home.join(rest.trim_start_matches('/')),
            None => PathBuf::from(raw),
        }
    }

    /// A provider catalog entry (state, readable, protected, personal paths): an absolute entry
    /// stays, a leading `~` or `~/` becomes the home, and a relative entry joins the home.
    #[must_use]
    pub fn under_home(&self, entry: &str) -> PathBuf {
        if Path::new(entry).is_absolute() {
            return PathBuf::from(entry);
        }
        if entry == "~" {
            return self.home.clone();
        }
        let relative = entry.strip_prefix("~/").unwrap_or(entry);
        self.home.join(relative.trim_start_matches('/'))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> HostPaths {
        HostPaths {
            home: PathBuf::from("/home/alice"),
            path_var: "/usr/bin".to_string(),
            system_root: PathBuf::from("/tmp/system"),
            administrator_uid: 0,
        }
    }

    #[test]
    fn a_path_a_person_wrote_expands_only_a_leading_tilde() {
        let host = host();
        for (raw, expected) in [
            ("~", "/home/alice"),
            ("~/", "/home/alice"),
            ("~/.config/gh", "/home/alice/.config/gh"),
            ("~//etc/passwd", "/home/alice/etc/passwd"),
            ("/etc/ssl/cert.pem", "/etc/ssl/cert.pem"),
            ("~bob/.ssh", "~bob/.ssh"),
            ("relative/dir", "relative/dir"),
            ("dir/~/x", "dir/~/x"),
        ] {
            assert_eq!(host.expand_tilde(raw), PathBuf::from(expected), "{raw}");
        }
    }

    #[test]
    fn a_catalog_entry_lands_under_the_home_unless_absolute() {
        let host = host();
        for (entry, expected) in [
            (".claude", "/home/alice/.claude"),
            ("Library/Keychains", "/home/alice/Library/Keychains"),
            ("~", "/home/alice"),
            ("~/.codex/auth.json", "/home/alice/.codex/auth.json"),
            ("~//etc", "/home/alice/etc"),
            ("/opt/tool", "/opt/tool"),
        ] {
            assert_eq!(host.under_home(entry), PathBuf::from(expected), "{entry}");
        }
    }
}
