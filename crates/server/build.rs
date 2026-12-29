//! Build script that resolves the compiled browser workspace directory for
//! `rust-embed` (`YUNTA_WEB_DIST` when set and complete, else `target/web-dist/`,
//! else an empty fallback directory so dev builds compile without a web bundle).
//!
//! Expects a complete Vite SPA bundle (`index.html` + non-empty `assets/` directory).
//! Only the descriptions shipped beside bridge binaries supply installable programs.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn main() -> Result<(), std::io::Error> {
    let manifest_dir = env::var("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."));
    let workspace_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| manifest_dir.clone());
    bundle_connectors(&workspace_root)?;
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
    let index_html = dist_dir.join("index.html");
    if index_html.exists() {
        println!("cargo:rerun-if-changed={}", index_html.display());
    }
    let assets_dir = dist_dir.join("assets");
    let vite_has_assets = if assets_dir.is_dir() {
        println!("cargo:rerun-if-changed={}", assets_dir.display());
        emit_rerun_recursive(&assets_dir)?
    } else {
        false
    };

    let has_vite_bundle = index_html.is_file() && vite_has_assets;

    let embed_dir = if has_vite_bundle {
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

fn bundle_connectors(root: &Path) -> std::io::Result<()> {
    println!(
        "cargo:rerun-if-changed={}",
        root.join("Cargo.toml").display()
    );
    let mut descriptions = Vec::new();
    for entry in fs::read_dir(root.join("crates"))? {
        let entry = entry?;
        let path = entry.path().join("connector.json");
        if entry.file_name().to_string_lossy().starts_with("bridge-") && path.is_file() {
            println!("cargo:rerun-if-changed={}", path.display());
            descriptions.push(path);
        }
    }
    descriptions.sort();
    let descriptions = descriptions
        .into_iter()
        .map(fs::read_to_string)
        .collect::<Result<Vec<_>, _>>()?;
    let out = env::var_os("OUT_DIR").ok_or_else(|| std::io::Error::other("missing OUT_DIR"))?;
    fs::write(
        PathBuf::from(out).join("connectors.json"),
        format!("[{}]", descriptions.join(",")),
    )
}

fn canonical_literal(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}
