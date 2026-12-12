//! Build script that resolves the compiled browser workspace directory for
//! `rust-embed` (`YUNTA_WEB_DIST` when set and complete, else `target/web-dist/`,
//! else an empty fallback directory so dev builds compile without a web bundle).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const REQUIRED_ASSETS: &[&str] = &[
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
        .unwrap_or_else(|| workspace_root.join("target").join("web-dist"));

    println!("cargo:rerun-if-env-changed=YUNTA_WEB_DIST");
    println!("cargo:rerun-if-changed={}", dist_dir.display());
    for rel in REQUIRED_ASSETS {
        println!("cargo:rerun-if-changed={}", dist_dir.join(rel).display());
    }

    let all_present = REQUIRED_ASSETS
        .iter()
        .all(|rel| dist_dir.join(rel).is_file());

    let embed_dir = if all_present {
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

fn canonical_literal(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}
