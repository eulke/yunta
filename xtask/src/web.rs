//! `cargo xtask web`: builds `yunta-web` (WebAssembly browser bundle)
//! and `yunta-domain-wasm` (lazy workflow checker/editor WASM module), verifying
//! compressed size ceilings (`<= 2 MiB` for `yunta-web`, `<= 350 KiB` for `domain-wasm`).

use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::process::Command;

use flate2::write::GzEncoder;
use flate2::Compression;
use surco_web::{build_bundle, WebBuild};
use wasm_bindgen_cli_support::Bindgen;

use crate::workspace_root;

/// Maximum compressed `yunta-web` `.wasm` download budget in bytes (2 MiB).
const MAX_WEB_WASM_GZIP_BYTES: usize = 2 * 1024 * 1024;

/// Maximum compressed lazy `domain-wasm` download budget in bytes (350 KiB).
const MAX_DOMAIN_WASM_GZIP_BYTES: usize = 350 * 1024;

/// Builds both the release WebAssembly bundle (`target/web-dist`) and the
/// lazy `yunta-domain-wasm` bindings (`web/src/wasm`), enforcing both gzip ceilings.
pub fn run() -> Result<(), String> {
    let root = workspace_root()?;
    build_wasm_web(&root)?;
    build_domain_wasm(&root)?;
    Ok(())
}

/// Builds only `crates/domain-wasm` under `[profile.wasm-release]`, generates ESM
/// web bindings via pinned `wasm-bindgen-cli-support`, runs `wasm-opt -Oz` when
/// installed, and enforces the `<= 350 KiB` gzipped ceiling.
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
            "domain-wasm gzip size ({gzip_bytes} bytes, {gzip_kib:.1} KiB) exceeded 350 KiB budget ({MAX_DOMAIN_WASM_GZIP_BYTES} bytes)"
        ));
    }
    Ok(())
}

fn build_wasm_web(root: &Path) -> Result<(), String> {
    let status = Command::new("cargo")
        .current_dir(root)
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
