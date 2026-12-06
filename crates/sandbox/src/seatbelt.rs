//! macOS Seatbelt (`sandbox-exec -p <sbpl>`) profile rendering and command wrapping.

use std::path::{Path, PathBuf};

use crate::{SandboxError, SandboxPolicy};

/// System path to macOS `sandbox-exec`.
pub const SANDBOX_EXEC_PATH: &str = "/usr/bin/sandbox-exec";

/// Renders an SBPL profile string enforcing `policy`.
///
/// Seatbelt evaluates matching rules in order with the last matching rule
/// winning, so writable grants precede `cwd` read-only and protected-path
/// denies.
pub fn render_sbpl(policy: &SandboxPolicy) -> String {
    if !policy.is_confined() {
        return "(version 1)(allow default)".to_string();
    }
    let mut sbpl = String::from("(version 1)\n(allow default)\n(deny file-write*)\n");
    append_device_allows(&mut sbpl);
    append_writable_grants(&mut sbpl, policy);
    append_write_denies(&mut sbpl, policy);
    append_network_rules(&mut sbpl, policy);
    sbpl
}

/// Wraps `program` and `args` in `/usr/bin/sandbox-exec -p <sbpl>`.
pub fn wrap_parts(
    policy: &SandboxPolicy,
    program: &Path,
    args: &[String],
) -> Result<(PathBuf, Vec<String>), SandboxError> {
    let bin = Path::new(SANDBOX_EXEC_PATH);
    if !bin.is_file() {
        return Err(SandboxError::Unavailable {
            detail: format!("`{SANDBOX_EXEC_PATH}` was not found"),
        });
    }
    let mut wrapped = Vec::with_capacity(args.len() + 3);
    wrapped.push("-p".to_string());
    wrapped.push(render_sbpl(policy));
    wrapped.push(program.display().to_string());
    wrapped.extend(args.iter().cloned());
    Ok((bin.to_path_buf(), wrapped))
}

fn append_device_allows(sbpl: &mut String) {
    for dev in ["/dev/null", "/dev/zero", "/dev/tty", "/dev/dtracehelper"] {
        sbpl.push_str(&format!("(allow file-write* (literal \"{dev}\"))\n"));
    }
    sbpl.push_str("(allow file-write* (regex #\"^/dev/fd/\"))\n");
}

fn append_writable_grants(sbpl: &mut String, policy: &SandboxPolicy) {
    for dir in policy.writable_dirs() {
        let escaped = escape_sbpl_path(dir);
        sbpl.push_str(&format!("(allow file-write* (subpath \"{escaped}\"))\n"));
    }
    for file in policy.writable_files() {
        let escaped = escape_sbpl_path(file);
        sbpl.push_str(&format!("(allow file-write* (literal \"{escaped}\"))\n"));
    }
}

fn append_write_denies(sbpl: &mut String, policy: &SandboxPolicy) {
    if !policy.writes_worktree() {
        let escaped = escape_sbpl_path(policy.cwd());
        sbpl.push_str(&format!("(deny file-write* (subpath \"{escaped}\"))\n"));
    }
    for tree in policy.denied_trees() {
        let escaped = escape_sbpl_path(tree);
        sbpl.push_str(&format!("(deny file-write* (subpath \"{escaped}\"))\n"));
    }
    for file in policy.denied_files() {
        let escaped = escape_sbpl_path(file);
        sbpl.push_str(&format!("(deny file-write* (literal \"{escaped}\"))\n"));
    }
    for ancestor in policy.denied_ancestors() {
        let escaped = escape_sbpl_path(ancestor);
        sbpl.push_str(&format!("(deny file-write* (literal \"{escaped}\"))\n"));
    }
}

fn append_network_rules(sbpl: &mut String, policy: &SandboxPolicy) {
    if policy.network() {
        return;
    }
    sbpl.push_str("(deny network*)\n");
    if policy.allow_loopback() {
        // Seatbelt ORs multiple filters inside one (allow ...) form, so outbound,
        // inbound, and bind localhost rules must stand as separate forms.
        sbpl.push_str("(allow network-outbound (remote ip \"localhost:*\"))\n");
        sbpl.push_str("(allow network-inbound (local ip \"localhost:*\"))\n");
        sbpl.push_str("(allow network-bind (local ip \"localhost:*\"))\n");
    }
}

fn escape_sbpl_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let trimmed = if raw.len() > 1 {
        raw.trim_end_matches('/')
    } else {
        raw.as_ref()
    };
    let mut escaped = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            other => escaped.push(other),
        }
    }
    escaped
}
