//! Embedded (`rust-embed`) and on-disk web workspace asset loader, MIME detection
//! (`mime_guess`), and W3C CSP3 HTML5/header Content-Security-Policy rewriting (`lol_html`)
//! for local and remote web hosts.

use std::io::Read;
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
    /// `true` for content-hashed Vite `/assets/*` files safe for `immutable` caching.
    pub immutable: bool,
}

/// Builds the W3C CSP3 `<meta http-equiv="Content-Security-Policy">` directive string
/// (explicitly omitting `frame-ancestors`, which the Content Security Policy specification restricts to HTTP headers).
#[must_use]
pub fn build_web_csp_meta(host: Option<&str>, tls: bool) -> String {
    let connect_src = match host.map(str::trim).filter(|h| !h.is_empty()) {
        Some(h) => {
            let safe_host: String = h
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-' | '[' | ']'))
                .collect();
            if safe_host.is_empty() {
                "connect-src 'self'".to_string()
            } else if tls {
                format!("connect-src 'self' wss://{safe_host}")
            } else {
                // Allow both ws:// (direct loopback/HTTP) and wss:// (TLS-terminating reverse proxy).
                format!("connect-src 'self' ws://{safe_host} wss://{safe_host}")
            }
        }
        None => "connect-src 'self'".to_string(),
    };
    format!(
        "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; {connect_src}; base-uri 'none'; object-src 'none'; form-action 'self'"
    )
}

/// Builds the HTTP `Content-Security-Policy` response header, extending
/// [`build_web_csp_meta`] with `frame-ancestors 'none'`.
#[must_use]
pub fn build_web_csp_header(host: Option<&str>, tls: bool) -> String {
    format!("{}; frame-ancestors 'none'", build_web_csp_meta(host, tls))
}

/// Resolves the root HTML page (`index.html`), rewriting relative asset links to
/// root-relative paths and injecting `meta_csp` into any `<meta http-equiv="Content-Security-Policy">`
/// tag via `lol_html` so deep routes reload cleanly.
#[must_use]
pub fn load_index_html(meta_csp: &str) -> Vec<u8> {
    load_index_html_from(None, meta_csp)
}

/// Variant of [`load_index_html`] preferring an explicit bundle directory `dist_dir`
/// when provided before falling back to `YUNTA_WEB_DIST` and embedded assets.
#[must_use]
pub fn load_index_html_from(dist_dir: Option<&Path>, meta_csp: &str) -> Vec<u8> {
    let raw = load_raw_asset(dist_dir, "index.html");
    match raw {
        Some(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let rewritten = rewrite_index_html(&text, meta_csp);
            rewritten.into_bytes()
        }
        None => format!(
            "<!doctype html>\n<html lang=\"en\">\n<head><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"{meta_csp}\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>Yunta Web UI Unavailable</title><style>body{{font-family:system-ui,-apple-system,sans-serif;margin:3rem auto;max-width:36rem;padding:0 1.25rem;line-height:1.5;color:#111}}h1{{font-size:1.25rem;margin-bottom:.5rem}}code{{background:#f3f4f6;padding:.15rem .35rem;border-radius:4px}}</style></head>\n<body><main id=\"root\"><h1>Web UI unavailable</h1><p>This daemon does not have the web workspace bundle installed.</p><p>Use the CLI (<code>yunta</code>) or terminal interface (<code>yunta tui</code>), or contact your operator to enable the web UI bundle.</p></main></body>\n</html>\n"
        )
        .into_bytes(),
    }
}

/// Resolves a content-hashed static asset path under `/assets/*` from
/// `YUNTA_WEB_DIST`, the embedded bundle, or on-disk `target/web-dist/`.
#[must_use]
pub fn load_static_asset(clean_path: &str) -> Option<ResolvedWebAsset> {
    load_static_asset_from(None, clean_path)
}

/// Variant of [`load_static_asset`] preferring an explicit bundle directory `dist_dir`
/// when provided before falling back to `YUNTA_WEB_DIST` and embedded assets.
#[must_use]
pub fn load_static_asset_from(
    dist_dir: Option<&Path>,
    clean_path: &str,
) -> Option<ResolvedWebAsset> {
    let rel = normalize_asset_rel_path(clean_path)?;
    if !rel.starts_with("assets/") {
        return None;
    }
    let bytes = load_raw_asset(dist_dir, &rel)?;
    Some(ResolvedWebAsset {
        content_type: content_type_for_path(&rel),
        bytes,
        immutable: true,
    })
}

/// Safely normalizes a request path into a relative asset path, rejecting empty paths,
/// backslashes, null bytes, `..` traversal, and hidden dot-segments.
#[must_use]
pub(crate) fn normalize_asset_rel_path(clean_path: &str) -> Option<String> {
    let stripped = clean_path.trim_start_matches('/');
    if stripped.is_empty() || stripped.contains('\\') || stripped.contains('\0') {
        return None;
    }
    let mut parts = Vec::new();
    for seg in stripped.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.starts_with('.') {
            return None;
        }
        parts.push(seg);
    }
    Some(parts.join("/"))
}

/// Returns `true` when `clean_path` is a known client-side SPA destination route
/// that should serve `index.html` on browser navigation or reload.
///
/// Never intercepts `/rpc`, `/ws`, `/assets/*`, `/healthz`, `/metrics`, `/.well-known/*`,
/// `/blobs/*`, or paths ending with static asset extensions.
#[must_use]
pub fn is_spa_route(clean_path: &str) -> bool {
    if matches!(
        clean_path,
        "/" | "/index.html"
            | "/inbox"
            | "/today"
            | "/work"
            | "/workspace"
            | "/new"
            | "/runs"
            | "/health"
            | "/knowledge"
            | "/editor"
            | "/settings"
            | "/packs"
            | "/providers"
            | "/queue"
            | "/initiatives"
            | "/daemon"
    ) {
        return true;
    }
    let matches_prefix = clean_path.starts_with("/runs/")
        || clean_path.starts_with("/editor/")
        || clean_path.starts_with("/settings/");
    if !matches_prefix || clean_path.contains("..") {
        return false;
    }
    !has_static_extension(clean_path)
}

fn has_static_extension(path: &str) -> bool {
    let Some(last) = path.rsplit('/').next() else {
        return false;
    };
    let Some((_, ext)) = last.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "js" | "mjs"
            | "css"
            | "wasm"
            | "map"
            | "svg"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "ico"
            | "woff"
            | "woff2"
            | "ttf"
            | "json"
            | "txt"
            | "xml"
    )
}

/// Sanitizes an optional post-login redirect target (`next` query parameter),
/// rejecting external URLs, scheme-relative URLs (`//...`), and control characters.
#[must_use]
pub fn sanitize_next_path(raw: Option<&str>) -> String {
    let Some(candidate) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return "/inbox".to_string();
    };
    if !candidate.starts_with('/')
        || candidate.starts_with("//")
        || candidate.contains('\\')
        || candidate.chars().any(char::is_control)
    {
        return "/inbox".to_string();
    }
    candidate.to_string()
}

fn content_type_for_path(rel: &str) -> String {
    let lower = rel.to_ascii_lowercase();
    if lower.ends_with(".wasm") {
        return "application/wasm".to_string();
    }
    if lower.ends_with(".js") || lower.ends_with(".mjs") {
        return "application/javascript; charset=utf-8".to_string();
    }
    if lower.ends_with(".svg") {
        return "image/svg+xml; charset=utf-8".to_string();
    }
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

/// Returns `true` when `dir` contains both `index.html` and at least one regular file
/// inside `assets/` (descending recursively while skipping symlinks to avoid cycles).
#[must_use]
pub fn is_complete_web_bundle_dir(dir: &Path) -> bool {
    dir.join("index.html").is_file() && dir_has_any_file(&dir.join("assets"))
}

fn dir_has_any_file(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() {
            return true;
        }
        if meta.is_dir() && dir_has_any_file(&path) {
            return true;
        }
    }
    false
}

/// Returns `true` when a built web bundle is available from explicit `dist_dir`, `YUNTA_WEB_DIST`,
/// the compile-time embedded bundle, or on-disk `target/web-dist` development candidates.
#[must_use]
pub fn has_web_bundle(dist_dir: Option<&Path>) -> bool {
    if let Some(dir) = dist_dir {
        if is_complete_web_bundle_dir(dir) {
            return true;
        }
    }
    if let Ok(override_dir) = std::env::var("YUNTA_WEB_DIST") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() && is_complete_web_bundle_dir(Path::new(trimmed)) {
            return true;
        }
    }
    if EmbeddedWebDist::get("index.html").is_some() {
        return true;
    }
    dev_dist_candidates()
        .iter()
        .any(|candidate| is_complete_web_bundle_dir(candidate))
}

fn load_raw_asset(dist_dir: Option<&Path>, rel: &str) -> Option<Vec<u8>> {
    // Precedence: explicit per-server `dist_dir` -> `YUNTA_WEB_DIST` env override -> compile-time `rust-embed` bundle -> on-disk `target/web-dist` dev fallback.
    if let Some(dir) = dist_dir {
        let p = dir.join(rel);
        if let Ok(bytes) = std::fs::read(&p) {
            return Some(bytes);
        }
    }
    if let Ok(override_dir) = std::env::var("YUNTA_WEB_DIST") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            let p = Path::new(trimmed).join(rel);
            if let Ok(bytes) = std::fs::read(&p) {
                return Some(bytes);
            }
        }
    }
    if let Some(embedded) = EmbeddedWebDist::get(rel) {
        let mut data = Vec::new();
        flate2::read::DeflateDecoder::new(embedded.data.as_ref())
            .read_to_end(&mut data)
            .ok()?;
        return Some(data);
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
    fn split_csp_meta_and_header_obey_csp3_rules() {
        let meta = build_web_csp_meta(Some("127.0.0.1:51234"), false);
        assert!(meta.contains("default-src 'none'"));
        assert!(meta.contains("script-src 'self' 'wasm-unsafe-eval'"));
        assert!(meta.contains("style-src 'self' 'unsafe-inline'"));
        assert!(meta.contains("img-src 'self' data:"));
        assert!(meta.contains("font-src 'self'"));
        assert!(meta.contains("connect-src 'self' ws://127.0.0.1:51234 wss://127.0.0.1:51234"));
        assert!(meta.contains("base-uri 'none'"));
        assert!(meta.contains("object-src 'none'"));
        assert!(meta.contains("form-action 'self'"));
        assert!(!meta.contains("'unsafe-eval'"));
        assert!(
            !meta.contains("frame-ancestors"),
            "CSP3 forbids frame-ancestors in <meta>"
        );

        let header = build_web_csp_header(Some("yunta.example:443"), true);
        assert!(header.contains("connect-src 'self' wss://yunta.example:443"));
        assert!(!header.contains("ws://yunta.example:443"));
        assert!(header.ends_with("; frame-ancestors 'none'"));
    }

    #[test]
    fn normalize_asset_rel_path_blocks_traversal_and_hidden_segments() {
        assert_eq!(
            normalize_asset_rel_path("/assets/index-Abc123.js").as_deref(),
            Some("assets/index-Abc123.js")
        );
        assert_eq!(
            normalize_asset_rel_path("/assets/chunks/editor.wasm").as_deref(),
            Some("assets/chunks/editor.wasm")
        );
        assert!(normalize_asset_rel_path("").is_none());
        assert!(normalize_asset_rel_path("/").is_none());
        assert!(normalize_asset_rel_path("/assets/../secret.txt").is_none());
        assert!(normalize_asset_rel_path("/assets/..\\secret.txt").is_none());
        assert!(normalize_asset_rel_path("/assets/.env").is_none());
        assert!(normalize_asset_rel_path("/assets/.hidden/a.js").is_none());
        assert!(normalize_asset_rel_path("/assets/a\0.js").is_none());
        assert!(normalize_asset_rel_path("/assets//double.js").is_none());
    }

    /// An address the app has and the daemon does not know opens from a link inside the app, and
    /// answers `not found` when somebody reloads it.
    ///
    /// Reached by: `web/src/routes/router.tsx`
    #[test]
    fn is_spa_route_covers_all_web_views_without_intercepting_api_or_assets() {
        let router = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../web/src/routes/router.tsx"
        );
        let router = std::fs::read_to_string(router).unwrap();
        let paths = router.lines().filter_map(|line| {
            let path = line.trim().strip_prefix("path: \"")?;
            path.strip_suffix("\",")
        });
        let routes: Vec<String> = paths.map(|path| path.replace('$', "")).collect();
        assert!(routes.contains(&"/new".to_owned()), "{routes:?}");
        for route in routes.iter().map(String::as_str).chain(["/index.html"]) {
            assert!(is_spa_route(route), "expected SPA route: {route}");
        }
        for non_spa in [
            "/rpc",
            "/ws",
            "/assets/index-abc.js",
            "/healthz",
            "/metrics",
            "/.well-known/jwks.json",
            "/blobs/sha256:abc",
            "/decisions",
            "/decisions/01ARZ3NDEKTSV4RRFFQ69G5FB2",
            "/initiatives/release-q1",
            "/workspace/unknown",
            "/runs/missing.js",
            "/editor/foo.wasm",
            "/runs/../etc/passwd",
        ] {
            assert!(
                !is_spa_route(non_spa),
                "must not match SPA route: {non_spa}"
            );
        }
    }

    #[test]
    fn sanitize_next_path_blocks_open_redirects() {
        assert_eq!(sanitize_next_path(None), "/inbox");
        assert_eq!(
            sanitize_next_path(Some("/runs/r1/decisions/d1?place=step:auth&lines=12-24")),
            "/runs/r1/decisions/d1?place=step:auth&lines=12-24"
        );
        assert_eq!(sanitize_next_path(Some("https://evil.example")), "/inbox");
        assert_eq!(sanitize_next_path(Some("//evil.example")), "/inbox");
        assert_eq!(sanitize_next_path(Some("/today\r\nX-Inject: 1")), "/inbox");
    }

    #[test]
    fn rewrite_index_html_updates_csp_and_root_relative_assets() {
        let raw = "<meta content=\"default-src 'none'\" http-equiv='content-security-policy'><link rel=\"stylesheet\" href=\"./assets/index-abc.css\"><script type=\"module\" src='./assets/index-abc.js'></script>";
        let csp = build_web_csp_meta(Some("127.0.0.1:9999"), false);
        let rewritten = rewrite_index_html(raw, &csp);
        assert!(rewritten.contains("connect-src 'self' ws://127.0.0.1:9999 wss://127.0.0.1:9999"));
        assert!(!rewritten.contains("frame-ancestors"));
        assert!(rewritten.contains("href=\"/assets/index-abc.css\""));
        assert!(rewritten.contains("src=\"/assets/index-abc.js\""));
    }

    #[test]
    fn content_type_for_path_uses_utf8_for_text_js_svg_and_wasm() {
        assert_eq!(
            content_type_for_path("assets/app-123.js"),
            "application/javascript; charset=utf-8"
        );
        assert_eq!(
            content_type_for_path("assets/style-123.css"),
            "text/css; charset=utf-8"
        );
        assert_eq!(
            content_type_for_path("assets/logo.svg"),
            "image/svg+xml; charset=utf-8"
        );
        assert_eq!(
            content_type_for_path("assets/domain_wasm_bg.wasm"),
            "application/wasm"
        );
    }

    #[test]
    fn is_complete_web_bundle_dir_requires_index_and_nested_asset_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let empty = tmp.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(!is_complete_web_bundle_dir(&empty));

        let index_only = tmp.path().join("index-only");
        std::fs::create_dir_all(index_only.join("assets")).unwrap();
        std::fs::write(index_only.join("index.html"), "<html></html>").unwrap();
        assert!(
            !is_complete_web_bundle_dir(&index_only),
            "empty assets/ directory must not count as a complete web bundle"
        );

        let nested = tmp.path().join("complete-nested");
        std::fs::create_dir_all(nested.join("assets/chunks")).unwrap();
        std::fs::write(nested.join("index.html"), "<html></html>").unwrap();
        std::fs::write(nested.join("assets/chunks/app.js"), "console.log(1);").unwrap();
        assert!(is_complete_web_bundle_dir(&nested));
    }
}
