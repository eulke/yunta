//! Embeds a compile-time `YUNTA_BUILD_ID` fingerprint into the `yunta` binary
//! via `vergen-gitcl` so local clients can detect stale running daemons across
//! rebuilds.

use vergen_gitcl::{Emitter, Gitcl};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=YUNTA_BUILD_ID");
    if let Ok(explicit) = std::env::var("YUNTA_BUILD_ID") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            println!("cargo:rustc-env=YUNTA_BUILD_ID={trimmed}");
            return;
        }
    }

    let gitcl = Gitcl::builder().sha(true).dirty(false).build();
    // best-effort: fall back to a deterministic nogit fingerprint in git-less builds.
    let _ = Emitter::default()
        .add_instructions(&gitcl)
        .and_then(|e| e.emit_and_set());

    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());
    let profile = std::env::var("PROFILE").unwrap_or_else(|_| "dev".to_string());
    let sha = std::env::var("VERGEN_GIT_SHA")
        .ok()
        .filter(|s| !s.is_empty() && s != "VERGEN_IDEMPOTENT_OUTPUT")
        .unwrap_or_else(|| "nogit".to_string());
    let dirty_suffix = match std::env::var("VERGEN_GIT_DIRTY").ok().as_deref() {
        Some("true") => "-dirty",
        _ => "",
    };

    println!("cargo:rustc-env=YUNTA_BUILD_ID={version}-{profile}-{sha}{dirty_suffix}");
}
