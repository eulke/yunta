//! `cargo xtask web`: verifies schemas, TypeScript SDK, and Surco tokens, builds
//! the lazy `yunta-domain-wasm` module (`<= 364 KiB` gz), runs TypeScript typechecking,
//! Biome linting, Vitest unit tests, and Vite production bundling into `target/web-dist/`,
//! and enforces the `<= 250 KiB` gzipped initial route bundle budget.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::process::Command;

use flate2::write::GzEncoder;
use flate2::Compression;
use regex::Regex;
use wasm_bindgen_cli_support::Bindgen;

use crate::{schema, sdk, tokens, workspace_root, Mode};

/// Maximum compressed lazy `domain-wasm` download budget in bytes (364 KiB): the module weighs
/// about 358 KiB built without `wasm-opt`, as CI builds it, and the rest is room for the
/// messages of the domain's next rules. A dependency that does not belong in the browser costs
/// far more than that room, which is what the budget catches.
const MAX_DOMAIN_WASM_GZIP_BYTES: usize = 364 * 1024;

/// Maximum compressed initial entry route (JS + CSS) budget in bytes (250 KiB).
const MAX_INITIAL_BUNDLE_GZIP_BYTES: usize = 250 * 1024;

/// Runs the full browser workspace verification and production build pipeline.
pub fn run() -> Result<(), String> {
    let root = workspace_root()?;
    schema::run(Mode::Check)?;
    sdk::run(Mode::Check)?;
    tokens::run(Mode::Check)?;
    build_domain_wasm(&root)?;
    build_vite_web(&root)?;
    Ok(())
}

/// Builds `crates/domain-wasm` under `[profile.wasm-release]`, generates ESM web
/// bindings via pinned `wasm-bindgen-cli-support`, runs `wasm-opt -Oz` when
/// installed, and enforces the [`MAX_DOMAIN_WASM_GZIP_BYTES`] gzipped ceiling.
pub fn build_domain_wasm(root: &Path) -> Result<(), String> {
    verify_wasm_bindgen_lock_match(root)?;
    let status = Command::new("cargo")
        .current_dir(root)
        .args([
            "build",
            "-p",
            "yunta-domain-wasm",
            "--target",
            "wasm32-unknown-unknown",
            "--profile",
            "wasm-release",
            "--locked",
        ])
        .status()
        .map_err(|err| format!("cannot run cargo build for yunta-domain-wasm: {err}"))?;
    if !status.success() {
        return Err(format!(
            "yunta-domain-wasm wasm-release build failed ({status})"
        ));
    }

    let raw_wasm = root.join("target/wasm32-unknown-unknown/wasm-release/yunta_domain_wasm.wasm");
    let out_dir = root.join("web/src/wasm");
    fs::create_dir_all(&out_dir)
        .map_err(|err| format!("cannot create {}: {err}", out_dir.display()))?;

    let mut bindgen = Bindgen::new();
    bindgen
        .input_path(&raw_wasm)
        .out_name("yunta_domain_wasm")
        .web(true)
        .map_err(|err| format!("wasm-bindgen web target config failed: {err}"))?
        .typescript(true)
        .remove_name_section(true)
        .remove_producers_section(true)
        .generate(&out_dir)
        .map_err(|err| format!("wasm-bindgen generation failed: {err}"))?;

    let bg_wasm = out_dir.join("yunta_domain_wasm_bg.wasm");
    if which::which("wasm-opt").is_ok() {
        let opt_status = Command::new("wasm-opt")
            .args(["-Oz", "--strip-debug", "--strip-producers"])
            .arg(&bg_wasm)
            .arg("-o")
            .arg(&bg_wasm)
            .status()
            .map_err(|err| format!("cannot run wasm-opt: {err}"))?;
        if !opt_status.success() {
            return Err(format!("wasm-opt -Oz failed with status {opt_status}"));
        }
    }

    let wasm_bytes =
        fs::read(&bg_wasm).map_err(|err| format!("cannot read {}: {err}", bg_wasm.display()))?;
    let gzip_bytes = gzip_len(&wasm_bytes)?;
    let raw_kib = wasm_bytes.len() as f64 / 1024.0;
    let gzip_kib = gzip_bytes as f64 / 1024.0;
    println!(
        "domain-wasm: built {} (raw {raw_kib:.1} KiB, gzip {gzip_kib:.1} KiB)",
        bg_wasm.display()
    );
    if gzip_bytes > MAX_DOMAIN_WASM_GZIP_BYTES {
        return Err(format!(
            "domain-wasm gzip size ({gzip_bytes} bytes, {gzip_kib:.1} KiB) exceeded its budget ({MAX_DOMAIN_WASM_GZIP_BYTES} bytes)"
        ));
    }
    Ok(())
}

fn build_vite_web(root: &Path) -> Result<(), String> {
    let web_dir = root.join("web");
    let npm = which::which("npm")
        .map_err(|_| "npm not found in PATH; install Node.js 24+ to build `web/`".to_string())?;

    let in_ci = std::env::var_os("CI").is_some();
    if in_ci || !web_dir.join("node_modules").is_dir() {
        run_npm(&npm, &web_dir, &["ci"], "npm ci")?;
    }
    run_npm(&npm, &web_dir, &["run", "typecheck"], "npm run typecheck")?;
    run_npm(&npm, &web_dir, &["run", "lint"], "npm run lint")?;
    run_npm(&npm, &web_dir, &["run", "test"], "npm run test")?;
    run_npm(&npm, &web_dir, &["run", "build"], "npm run build")?;

    let dist_dir = root.join("target/web-dist");
    verify_initial_bundle_budget(&dist_dir)?;
    Ok(())
}

fn run_npm(npm: &Path, web_dir: &Path, args: &[&str], label: &str) -> Result<(), String> {
    let status = Command::new(npm)
        .current_dir(web_dir)
        .args(args)
        .status()
        .map_err(|err| format!("cannot run `{label}`: {err}"))?;
    if !status.success() {
        return Err(format!("`{label}` failed with status {status}"));
    }
    Ok(())
}

fn verify_initial_bundle_budget(dist_dir: &Path) -> Result<(), String> {
    let index_path = dist_dir.join("index.html");
    let index_html = fs::read_to_string(&index_path)
        .map_err(|err| format!("missing built {}: {err}", index_path.display()))?;

    let asset_refs = extract_initial_asset_refs(&index_html)?;
    if asset_refs.is_empty() {
        return Err(format!(
            "{} referenced no initial `/assets/*` JS or CSS files",
            index_path.display()
        ));
    }

    let mut total_raw = 0usize;
    let mut total_gz = 0usize;
    for rel in &asset_refs {
        if rel.ends_with(".wasm") {
            return Err(format!(
                "initial route HTML must not preload WebAssembly (`{rel}`)"
            ));
        }
        let path = dist_dir.join(rel);
        let bytes = fs::read(&path)
            .map_err(|err| format!("cannot read initial asset {}: {err}", path.display()))?;
        total_raw += bytes.len();
        total_gz += gzip_len(&bytes)?;
    }

    let raw_kib = total_raw as f64 / 1024.0;
    let gz_kib = total_gz as f64 / 1024.0;
    println!(
        "web: built {} ({} initial entry files, raw {raw_kib:.1} KiB, gzip {gz_kib:.1} KiB)",
        dist_dir.display(),
        asset_refs.len()
    );
    if total_gz > MAX_INITIAL_BUNDLE_GZIP_BYTES {
        return Err(format!(
            "initial web bundle gzip size ({total_gz} bytes, {gz_kib:.1} KiB) exceeded 250 KiB budget ({MAX_INITIAL_BUNDLE_GZIP_BYTES} bytes)"
        ));
    }
    Ok(())
}

fn extract_initial_asset_refs(index_html: &str) -> Result<Vec<String>, String> {
    let rx = Regex::new(r#"(?:src|href)=["']/?(assets/[^"']+)["']"#)
        .map_err(|err| format!("invalid asset regex: {err}"))?;
    let mut refs = BTreeSet::new();
    for cap in rx.captures_iter(index_html) {
        if let Some(m) = cap.get(1) {
            refs.insert(m.as_str().to_string());
        }
    }
    Ok(refs.into_iter().collect())
}

fn verify_wasm_bindgen_lock_match(root: &Path) -> Result<(), String> {
    let lock_text = fs::read_to_string(root.join("Cargo.lock"))
        .map_err(|err| format!("cannot read Cargo.lock: {err}"))?;
    let lock: toml::Value =
        toml::from_str(&lock_text).map_err(|err| format!("invalid Cargo.lock: {err}"))?;
    let pkgs = lock
        .get("package")
        .and_then(toml::Value::as_array)
        .ok_or_else(|| "Cargo.lock missing [[package]] entries".to_string())?;
    let find_ver = |name: &str| -> Option<String> {
        pkgs.iter().find_map(|p| {
            (p.get("name").and_then(toml::Value::as_str) == Some(name))
                .then(|| {
                    p.get("version")
                        .and_then(toml::Value::as_str)
                        .map(String::from)
                })
                .flatten()
        })
    };
    let runtime_ver = find_ver("wasm-bindgen");
    let cli_ver = find_ver("wasm-bindgen-cli-support");
    if runtime_ver.is_none() || runtime_ver != cli_ver {
        return Err(format!(
            "wasm-bindgen version mismatch in Cargo.lock: wasm-bindgen={}, wasm-bindgen-cli-support={}",
            runtime_ver.as_deref().unwrap_or("missing"),
            cli_ver.as_deref().unwrap_or("missing")
        ));
    }
    Ok(())
}

fn gzip_len(bytes: &[u8]) -> Result<usize, String> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::best());
    enc.write_all(bytes)
        .map_err(|err| format!("gzip write failed: {err}"))?;
    let compressed = enc
        .finish()
        .map_err(|err| format!("gzip finish failed: {err}"))?;
    Ok(compressed.len())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn extract_initial_asset_refs_finds_entry_js_and_css_without_duplicates() {
        let html = r#"<!doctype html><html><head>
<script type="module" crossorigin src="/assets/index-Abc123.js"></script>
<link rel="stylesheet" crossorigin href="/assets/index-Def456.css">
<link rel="modulepreload" href="/assets/index-Abc123.js">
</head></html>"#;
        let refs = extract_initial_asset_refs(html).unwrap();
        assert_eq!(
            refs,
            vec!["assets/index-Abc123.js", "assets/index-Def456.css"]
        );
    }
}
