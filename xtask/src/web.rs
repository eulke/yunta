//! `cargo xtask web`: builds `yunta-web` for `wasm32-unknown-unknown`, bundles
//! `index.html`, `surco.css`, `boot.js`, and `pkg/` via `surco-web::build`, and
//! enforces the compressed 2 MiB browser download ceiling.

use std::process::Command;

use surco_web::{build_bundle, WebBuild};

use crate::workspace_root;

/// Maximum compressed `.wasm` download budget in bytes (2 MiB).
const MAX_WEB_WASM_GZIP_BYTES: usize = 2 * 1024 * 1024;

/// Builds the release WebAssembly web bundle and verifies its compressed size budget.
pub fn run() -> Result<(), String> {
    let root = workspace_root()?;
    let status = Command::new("cargo")
        .current_dir(&root)
        .args([
            "build",
            "-p",
            "yunta-web",
            "--target",
            "wasm32-unknown-unknown",
            "--release",
            "--locked",
        ])
        .status()
        .map_err(|err| format!("cannot run cargo build for yunta-web: {err}"))?;
    if !status.success() {
        return Err(format!("yunta-web wasm32 release build failed ({status})"));
    }

    let wasm_path = root.join("target/wasm32-unknown-unknown/release/yunta_web.wasm");
    let out_dir = root.join("target/web-dist");
    let report = build_bundle(&WebBuild {
        wasm_path,
        out_dir,
        title: "Yunta".to_string(),
        module_stem: "yunta_web".to_string(),
    })?;

    let gzip_kib = report.gzip_bytes as f64 / 1024.0;
    let raw_kib = report.wasm_bytes as f64 / 1024.0;
    println!(
        "web: built {} (raw {raw_kib:.1} KiB, gzip {gzip_kib:.1} KiB, {} wasm imports)",
        report.out_dir.display(),
        report.imports.len()
    );
    if report.gzip_bytes > MAX_WEB_WASM_GZIP_BYTES {
        return Err(format!(
            "web wasm bundle gzip size ({} bytes) exceeded 2 MiB budget ({MAX_WEB_WASM_GZIP_BYTES} bytes)",
            report.gzip_bytes
        ));
    }
    Ok(())
}
