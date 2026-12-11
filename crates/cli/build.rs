//! Embeds a deterministic compile-time `YUNTA_BUILD_ID` fingerprint into the
//! `yunta` binary so local clients can detect stale running daemons across rebuilds.

use std::fs;
use std::path::{Path, PathBuf};

/// FNV-1a 64-bit offset basis for deterministic workspace source fingerprinting.
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

/// FNV-1a 64-bit prime multiplier.
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn main() {
    println!("cargo:rerun-if-env-changed=YUNTA_BUILD_ID");
    if let Ok(explicit) = std::env::var("YUNTA_BUILD_ID") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            println!("cargo:rustc-env=YUNTA_BUILD_ID={trimmed}");
            return;
        }
    }

    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."));
    let workspace_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| manifest_dir.clone());

    let mut files = Vec::new();
    for top in ["Cargo.toml", "Cargo.lock"] {
        let p = workspace_root.join(top);
        if p.is_file() {
            files.push(p);
        }
    }
    collect_source_files(&workspace_root.join("crates"), &mut files);
    collect_pack_files(&workspace_root.join("packs"), &mut files);
    files.sort();

    let mut hash = FNV_OFFSET_BASIS;
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());
    let profile = std::env::var("PROFILE").unwrap_or_else(|_| "dev".to_string());
    mix_bytes(&mut hash, version.as_bytes());
    mix_bytes(&mut hash, b":");
    mix_bytes(&mut hash, profile.as_bytes());
    mix_bytes(&mut hash, b"\n");

    for path in &files {
        println!("cargo:rerun-if-changed={}", path.display());
        if let Ok(rel) = path.strip_prefix(&workspace_root) {
            mix_bytes(&mut hash, rel.to_string_lossy().as_bytes());
            mix_bytes(&mut hash, b"\0");
        }
        if let Ok(bytes) = fs::read(path) {
            mix_bytes(&mut hash, &bytes);
            mix_bytes(&mut hash, b"\0");
        }
    }

    println!("cargo:rustc-env=YUNTA_BUILD_ID={version}-{profile}-{hash:016x}");
}

fn collect_source_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if path.is_dir() {
            if matches!(
                name,
                "target" | "tests" | "benches" | "examples" | "node_modules"
            ) {
                continue;
            }
            collect_source_files(&path, out);
        } else if name == "Cargo.toml" || name == "build.rs" || name.ends_with(".rs") {
            out.push(path);
        }
    }
}

fn collect_pack_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            collect_pack_files(&path, out);
        } else if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            if matches!(ext, "yaml" | "yml" | "md") {
                out.push(path);
            }
        }
    }
}

fn mix_bytes(state: &mut u64, bytes: &[u8]) {
    for b in bytes {
        *state ^= u64::from(*b);
        *state = state.wrapping_mul(FNV_PRIME);
    }
}
