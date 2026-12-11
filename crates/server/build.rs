//! Build script that embeds the compiled `target/web-dist/` browser bundle into
//! `yunta-server` when present, while allowing development builds without it to
//! serve an instructional fallback page.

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
    let dist_dir = workspace_root.join("target").join("web-dist");

    println!("cargo:rerun-if-env-changed=YUNTA_WEB_DIST");
    println!("cargo:rerun-if-changed={}", dist_dir.display());
    for rel in REQUIRED_ASSETS {
        println!("cargo:rerun-if-changed={}", dist_dir.join(rel).display());
    }

    let all_present = REQUIRED_ASSETS
        .iter()
        .all(|rel| dist_dir.join(rel).is_file());

    let out_dir = env::var("OUT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."));
    let dest = out_dir.join("embedded_web_assets.rs");

    let generated = if all_present {
        let index = canonical_literal(&dist_dir.join("index.html"));
        let boot = canonical_literal(&dist_dir.join("boot.js"));
        let css = canonical_literal(&dist_dir.join("surco.css"));
        let pkg_js = canonical_literal(&dist_dir.join("pkg/yunta_web.js"));
        let pkg_wasm = canonical_literal(&dist_dir.join("pkg/yunta_web_bg.wasm"));
        format!(
            "pub const EMBEDDED_WEB_ASSETS: Option<EmbeddedWebBundle> = Some(EmbeddedWebBundle {{\n\
             \x20\x20\x20\x20index_html: include_bytes!({index:?}),\n\
             \x20\x20\x20\x20boot_js: include_bytes!({boot:?}),\n\
             \x20\x20\x20\x20surco_css: include_bytes!({css:?}),\n\
             \x20\x20\x20\x20pkg_js: include_bytes!({pkg_js:?}),\n\
             \x20\x20\x20\x20pkg_wasm: include_bytes!({pkg_wasm:?}),\n\
             }});\n"
        )
    } else {
        "pub const EMBEDDED_WEB_ASSETS: Option<EmbeddedWebBundle> = None;\n".to_string()
    };

    fs::write(&dest, generated)
}

fn canonical_literal(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}
