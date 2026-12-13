//! Build script that resolves the compiled browser workspace directory for
//! `rust-embed` (`YUNTA_WEB_DIST` when set and complete, else `target/web-dist/`,
//! else an empty fallback directory so dev builds compile without a web bundle).
//!
//! Supports both the WebAssembly layout (`boot.js`, `surco.css`, `pkg/*`)
//! and the Vite SPA layout (`index.html` + non-empty `assets/` directory).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const WASM_REQUIRED_ASSETS: &[&str] = &[
    "index.html",
    "boot.js",
    "surco.css",
    "pkg/yunta_web.js",
    "pkg/yunta_web_bg.wasm",
];

fn main() -> Result<(), std::io::Error> {
    let manifest_dir = env::var("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."));
    let workspace_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| manifest_dir.clone());
    let dist_dir = env::var("YUNTA_WEB_DIST")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .map(|p| {
            if p.is_relative() {
                workspace_root.join(p)
            } else {
                p
            }
        })
        .unwrap_or_else(|| workspace_root.join("target").join("web-dist"));

    println!("cargo:rerun-if-env-changed=YUNTA_WEB_DIST");
    println!("cargo:rerun-if-changed={}", dist_dir.display());
    for rel in WASM_REQUIRED_ASSETS {
        let path = dist_dir.join(rel);
        if path.exists() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    let pkg_dir = dist_dir.join("pkg");
    if pkg_dir.is_dir() {
        println!("cargo:rerun-if-changed={}", pkg_dir.display());
    }
    let assets_dir = dist_dir.join("assets");
    let vite_has_assets = if assets_dir.is_dir() {
        println!("cargo:rerun-if-changed={}", assets_dir.display());
        emit_rerun_recursive(&assets_dir)?
    } else {
        false
    };

    let has_wasm_bundle = WASM_REQUIRED_ASSETS
        .iter()
        .all(|rel| dist_dir.join(rel).is_file());
    let has_vite_bundle = dist_dir.join("index.html").is_file() && vite_has_assets;

    let embed_dir = if has_vite_bundle || has_wasm_bundle {
        canonical_literal(&dist_dir)
    } else {
        let out_dir = env::var("OUT_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."));
        let empty_dir = out_dir.join("empty-web-dist");
        fs::create_dir_all(&empty_dir)?;
        canonical_literal(&empty_dir)
    };

    println!("cargo:rustc-env=YUNTA_EMBED_WEB_DIR={embed_dir}");
    Ok(())
}

/// Recursively emits `cargo:rerun-if-changed` for every directory and file inside `dir`
/// and returns `true` when at least one regular file exists.
fn emit_rerun_recursive(dir: &Path) -> Result<bool, std::io::Error> {
    if !dir.is_dir() {
        return Ok(false);
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .collect();
    entries.sort();
    let mut found_file = false;
    for path in entries {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        println!("cargo:rerun-if-changed={}", path.display());
        if meta.is_dir() {
            if emit_rerun_recursive(&path)? {
                found_file = true;
            }
        } else if meta.is_file() {
            found_file = true;
        }
    }
    Ok(found_file)
}

fn canonical_literal(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}
