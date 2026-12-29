//! `cargo xtask tokens [--check]`: deterministic Surco design-token exporter for `web/src/tokens/`.
//!
//! Emits CSS Custom Properties with Tailwind CSS `@theme inline` mappings (`surco.css`),
//! strict TypeScript token constants (`surco.ts`), and W3C DTCG JSON (`surco.tokens.json`)
//! directly from `surco-tokens` so every surface shares one authoritative palette and scale.

use std::fs;
use std::path::Path;

use surco_tokens::export::{
    export_default_css_bundle, export_default_dtcg_json, export_default_ts_tokens, CssExportOptions,
};
use yunta_domain::breakdown::counted;

use crate::{workspace_root, Mode};

const TOKENS_DIR: &str = "web/src/tokens";

struct GeneratedTokenFile {
    filename: &'static str,
    contents: String,
}

/// Generates or checks committed Surco design-token bundles under `web/src/tokens/`.
pub fn run(mode: Mode) -> Result<(), String> {
    let root = workspace_root()?;
    let files = render_token_files();
    let out_dir = root.join(TOKENS_DIR);

    match mode {
        Mode::Write => {
            fs::create_dir_all(&out_dir)
                .map_err(|err| format!("cannot create {}: {err}", out_dir.display()))?;
            for file in &files {
                let path = out_dir.join(file.filename);
                fs::write(&path, &file.contents)
                    .map_err(|err| format!("cannot write {}: {err}", path.display()))?;
                println!("wrote {}", path.display());
            }
            Ok(())
        }
        Mode::Check => check_dir(&out_dir, &files),
    }
}

fn render_token_files() -> Vec<GeneratedTokenFile> {
    let css = export_default_css_bundle(&CssExportOptions {
        include_tailwind_theme: true,
        ..CssExportOptions::default()
    });
    let ts = export_default_ts_tokens();
    let dtcg = export_default_dtcg_json();
    vec![
        GeneratedTokenFile {
            filename: "surco.css",
            contents: css,
        },
        GeneratedTokenFile {
            filename: "surco.ts",
            contents: ts,
        },
        GeneratedTokenFile {
            filename: "surco.tokens.json",
            contents: dtcg,
        },
    ]
}

fn check_dir(out_dir: &Path, expected: &[GeneratedTokenFile]) -> Result<(), String> {
    for file in expected {
        let path = out_dir.join(file.filename);
        let existing = fs::read_to_string(&path).map_err(|err| {
            format!(
                "tokens drift: cannot read {} ({err}); run `cargo xtask tokens`",
                path.display()
            )
        })?;
        if existing != file.contents {
            return Err(format!(
                "tokens drift: {} is out of date; run `cargo xtask tokens`",
                path.display()
            ));
        }
    }
    println!(
        "tokens: {TOKENS_DIR} matches surco-tokens ({})",
        counted(expected.len(), "file", "files")
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exported_tokens_include_tailwind_theme_ts_and_valid_dtcg_json() {
        let files = render_token_files();
        assert_eq!(files.len(), 3);
        assert!(files[0].contents.contains("@theme inline"));
        assert!(files[0].contents.contains("--s-"));
        assert!(files[1].contents.contains("export "));
        let parsed: serde_json::Value =
            serde_json::from_str(&files[2].contents).expect("valid DTCG JSON");
        assert!(parsed.is_object());
    }
}
