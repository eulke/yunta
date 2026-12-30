//! Embed the browser workspace as independent deflate streams. Only the requested
//! file expands at runtime. A missing bundle leaves an empty development build.
//!
//! Expects a complete Vite SPA bundle (`index.html` + non-empty `assets/` directory).
//! Only the descriptions shipped beside bridge binaries supply installable programs.

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use flate2::{write::DeflateEncoder, Compression};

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
    let out = env::var_os("OUT_DIR").ok_or_else(|| io::Error::other("missing OUT_DIR"))?;
    let embedded = PathBuf::from(out).join("web-deflate");
    if embedded.exists() {
        fs::remove_dir_all(&embedded)?;
    }
    fs::create_dir(&embedded)?;
    let assets = dist_dir.join("assets");
    if dist_dir.join("index.html").is_file()
        && assets.is_dir()
        && fs::read_dir(assets)?.next().is_some()
    {
        compress_tree(&dist_dir, &embedded)?;
    }
    println!("cargo:rustc-env=YUNTA_EMBED_WEB_DIR={}", embedded.display());
    Ok(())
}

fn compress_tree(dir: &Path, out: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = out.join(entry.file_name());
        if kind.is_dir() {
            fs::create_dir(&target)?;
            compress_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            let mut encoder =
                DeflateEncoder::new(fs::File::create(target)?, Compression::default());
            io::copy(&mut fs::File::open(entry.path())?, &mut encoder)?;
            encoder.finish()?;
        }
    }
    Ok(())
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
