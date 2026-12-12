//! Embedded (`rust-embed`) and on-disk WebAssembly workspace asset loader,
//! MIME detection (`mime_guess`), and HTML5 Content-Security-Policy rewriting (`lol_html`)
//! for local and remote web hosts.

use std::path::{Path, PathBuf};

use lol_html::{element, rewrite_str, RewriteStrSettings};
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "$YUNTA_EMBED_WEB_DIR"]
struct EmbeddedWebDist;

/// Static asset resolved for an HTTP GET request.
pub struct ResolvedWebAsset {
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// Builds the strict Content-Security-Policy directive string for a page served
/// on `host` (`127.0.0.1:<port>` or remote host), explicitly naming the exact
/// WebSocket origin so browsers never rely on ambiguous `'self'` WS matching.
#[must_use]
pub fn build_web_csp(host: Option<&str>, tls: bool) -> String {
    let ws_scheme = if tls { "wss" } else { "ws" };
    match host.map(str::trim).filter(|h| !h.is_empty()) {
        Some(h) => {
            let safe_host: String = h
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-' | '[' | ']'))
                .collect();
            if safe_host.is_empty() {
                "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; connect-src 'self'".to_string()
            } else {
                format!(
                    "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; connect-src 'self' {ws_scheme}://{safe_host}"
                )
            }
        }
        None => "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; connect-src 'self'".to_string(),
    }
}

/// Resolves the root HTML page (`index.html`), rewriting relative asset links to
/// root-relative paths (`/surco.css`, `/boot.js`) and injecting `csp` into any
/// `<meta http-equiv="Content-Security-Policy">` tag via `lol_html` so deep routes reload cleanly.
#[must_use]
pub fn load_index_html(csp: &str) -> Vec<u8> {
    let raw = load_raw_asset("index.html");
    match raw {
        Some(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let rewritten = rewrite_index_html(&text, csp);
            rewritten.into_bytes()
        }
        None => format!(
            "<!doctype html>\n<html lang=\"en\">\n<head><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"{csp}\"><title>Yunta</title></head>\n<body><div id=\"surco-root\">Yunta web workspace ready. Run <code>cargo xtask web</code> to build the WebAssembly bundle.</div></body>\n</html>\n"
        )
        .into_bytes(),
    }
}

/// Resolves a static asset path (`/boot.js`, `/surco.css`, `/pkg/yunta_web.js`,
/// `/pkg/yunta_web_bg.wasm`) from the embedded bundle or on-disk `target/web-dist/`.
#[must_use]
pub fn load_static_asset(clean_path: &str) -> Option<ResolvedWebAsset> {
    let rel = match clean_path {
        "/boot.js" => "boot.js",
        "/surco.css" => "surco.css",
        "/pkg/yunta_web.js" => "pkg/yunta_web.js",
        "/pkg/yunta_web_bg.wasm" => "pkg/yunta_web_bg.wasm",
        _ => return None,
    };
    let mut bytes = load_raw_asset(rel)?;
    if clean_path == "/boot.js" {
        let text = String::from_utf8_lossy(&bytes);
        bytes = text.replace("./pkg/", "/pkg/").into_bytes();
    }
    Some(ResolvedWebAsset {
        content_type: content_type_for_path(rel),
        bytes,
    })
}

/// Returns `true` when `clean_path` is a known client-side SPA destination route
/// that should serve `index.html` on browser navigation or reload.
#[must_use]
pub fn is_spa_route(clean_path: &str) -> bool {
    matches!(
        clean_path,
        "/" | "/index.html"
            | "/today"
            | "/work"
            | "/health"
            | "/knowledge"
            | "/settings"
            | "/editor"
            | "/daemon"
            | "/runs"
            | "/decisions"
    ) || clean_path.starts_with("/runs/")
        || clean_path.starts_with("/decisions/")
}

/// Sanitizes an optional post-login redirect target (`next` query parameter),
/// rejecting external URLs, scheme-relative URLs (`//...`), and control characters.
#[must_use]
pub fn sanitize_next_path(raw: Option<&str>) -> String {
    let Some(candidate) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return "/today".to_string();
    };
    if !candidate.starts_with('/')
        || candidate.starts_with("//")
        || candidate.contains('\\')
        || candidate.chars().any(char::is_control)
    {
        return "/today".to_string();
    }
    candidate.to_string()
}

fn content_type_for_path(rel: &str) -> String {
    let mime = mime_guess::from_path(rel).first_or_octet_stream();
    let essence = mime.essence_str();
    if essence.starts_with("text/") || essence == "application/javascript" {
        format!("{essence}; charset=utf-8")
    } else {
        essence.to_string()
    }
}

fn rewrite_index_html(html: &str, csp: &str) -> String {
    let settings = RewriteStrSettings::new()
        .append_element_content_handler(element!("link[href]", |el| {
            if let Some(href) = el.get_attribute("href") {
                if let Some(rest) = href.strip_prefix("./") {
                    el.set_attribute("href", &format!("/{rest}"))?;
                }
            }
            Ok(())
        }))
        .append_element_content_handler(element!("script[src]", |el| {
            if let Some(src) = el.get_attribute("src") {
                if let Some(rest) = src.strip_prefix("./") {
                    el.set_attribute("src", &format!("/{rest}"))?;
                }
            }
            Ok(())
        }))
        .append_element_content_handler(element!("meta[http-equiv]", |el| {
            if el
                .get_attribute("http-equiv")
                .is_some_and(|v| v.eq_ignore_ascii_case("content-security-policy"))
            {
                el.set_attribute("content", csp)?;
            }
            Ok(())
        }));
    rewrite_str(html, settings).unwrap_or_else(|_| html.to_string())
}

fn load_raw_asset(rel: &str) -> Option<Vec<u8>> {
    // Precedence: explicit `YUNTA_WEB_DIST` env override -> compile-time `rust-embed` bundle -> on-disk `target/web-dist` dev fallback.
    if let Ok(override_dir) = std::env::var("YUNTA_WEB_DIST") {
        let p = Path::new(&override_dir).join(rel);
        if let Ok(bytes) = std::fs::read(&p) {
            return Some(bytes);
        }
    }
    if let Some(embedded) = EmbeddedWebDist::get(rel) {
        return Some(embedded.data.into_owned());
    }
    // Development fallback: check `<cwd>/target/web-dist` or `<exe-grandparent>/web-dist`.
    for candidate in dev_dist_candidates() {
        let p = candidate.join(rel);
        if let Ok(bytes) = std::fs::read(&p) {
            return Some(bytes);
        }
    }
    None
}

fn dev_dist_candidates() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd.join("target").join("web-dist"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(target_dir) = exe.parent().and_then(Path::parent) {
            dirs.push(target_dir.join("web-dist"));
        }
    }
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_web_csp_includes_explicit_websocket_origin() {
        let csp = build_web_csp(Some("127.0.0.1:51234"), false);
        assert!(csp.contains("default-src 'none'"));
        assert!(csp.contains("script-src 'self' 'wasm-unsafe-eval'"));
        assert!(csp.contains("connect-src 'self' ws://127.0.0.1:51234"));

        let tls_csp = build_web_csp(Some("yunta.example:443"), true);
        assert!(tls_csp.contains("connect-src 'self' wss://yunta.example:443"));
    }

    #[test]
    fn sanitize_next_path_blocks_open_redirects() {
        assert_eq!(sanitize_next_path(None), "/today");
        assert_eq!(sanitize_next_path(Some("/runs/run-1")), "/runs/run-1");
        assert_eq!(sanitize_next_path(Some("https://evil.example")), "/today");
        assert_eq!(sanitize_next_path(Some("//evil.example")), "/today");
        assert_eq!(sanitize_next_path(Some("/today\r\nX-Inject: 1")), "/today");
    }

    #[test]
    fn rewrite_index_html_updates_csp_and_root_relative_assets() {
        let raw = "<meta content=\"default-src 'none'\" http-equiv='content-security-policy'><link rel=\"stylesheet\" href=\"./surco.css\"><script type=\"module\" src='./boot.js'></script>";
        let csp = build_web_csp(Some("127.0.0.1:9999"), false);
        let rewritten = rewrite_index_html(raw, &csp);
        assert!(rewritten.contains("connect-src 'self' ws://127.0.0.1:9999"));
        assert!(rewritten.contains("href=\"/surco.css\""));
        assert!(rewritten.contains("src=\"/boot.js\""));
    }

    #[test]
    fn content_type_for_path_uses_mime_guess_with_utf8_for_text_and_js() {
        assert!(content_type_for_path("boot.js").contains("javascript"));
        assert!(content_type_for_path("boot.js").ends_with("charset=utf-8"));
        assert_eq!(
            content_type_for_path("surco.css"),
            "text/css; charset=utf-8"
        );
        assert_eq!(
            content_type_for_path("pkg/yunta_web_bg.wasm"),
            "application/wasm"
        );
    }
}
