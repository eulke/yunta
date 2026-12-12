//! Unified URL route parser and matcher built on `matchit`, `url`, and `percent-encoding`.
//!
//! Normalizes trailing slashes, parses query parameters (`/work?filter=...`,
//! `/settings?scope=...`, `/knowledge?q=...`), ignores fragments, and percent-decodes
//! dynamic path segments (`/runs/{id}`, `/decisions/{id}`).

use std::sync::OnceLock;

use matchit::Router;
use percent_encoding::percent_decode_str;
use url::Url;

use crate::workspace_views::SettingsScope;

/// Canonical parsed destination for browser and desktop URL navigation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppRoute {
    Today,
    Work { filter: Option<String> },
    Health,
    Knowledge { query: Option<String> },
    Settings { scope: Option<SettingsScope> },
    Editor,
    Daemon,
    Runs,
    Run(String),
    Decision(Option<String>),
}

impl AppRoute {
    /// Returns the canonical root-relative path representing this destination.
    #[must_use]
    pub fn canonical_path(&self) -> String {
        match self {
            Self::Today => "/today".to_string(),
            Self::Work { .. } => "/work".to_string(),
            Self::Health => "/health".to_string(),
            Self::Knowledge { .. } => "/knowledge".to_string(),
            Self::Settings { .. } => "/settings".to_string(),
            Self::Editor => "/editor".to_string(),
            Self::Daemon => "/daemon".to_string(),
            Self::Runs => "/runs".to_string(),
            Self::Run(id) => format!("/runs/{id}"),
            Self::Decision(Some(id)) => format!("/decisions/{id}"),
            Self::Decision(None) => "/decisions".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RouteKind {
    Today,
    Work,
    Health,
    Knowledge,
    Settings,
    Editor,
    Daemon,
    Runs,
    RunById,
    Decisions,
    DecisionById,
}

fn route_table() -> &'static Router<RouteKind> {
    static ROUTER: OnceLock<Router<RouteKind>> = OnceLock::new();
    ROUTER.get_or_init(|| {
        let mut r = Router::new();
        let entries: &[(&str, RouteKind)] = &[
            ("/", RouteKind::Today),
            ("/index.html", RouteKind::Today),
            ("/today", RouteKind::Today),
            ("/work", RouteKind::Work),
            ("/health", RouteKind::Health),
            ("/knowledge", RouteKind::Knowledge),
            ("/settings", RouteKind::Settings),
            ("/editor", RouteKind::Editor),
            ("/daemon", RouteKind::Daemon),
            ("/runs", RouteKind::Runs),
            ("/runs/{id}", RouteKind::RunById),
            ("/decisions", RouteKind::Decisions),
            ("/decisions/{id}", RouteKind::DecisionById),
        ];
        for &(pattern, kind) in entries {
            // best-effort: static route table patterns above are compile-time unique.
            let _ = r.insert(pattern, kind);
        }
        r
    })
}

/// Parses a raw browser/desktop route path (which may contain trailing slashes,
/// query parameters, fragments, or percent-encoded path segments) into [`AppRoute`].
#[must_use]
pub fn parse_app_route(raw: &str) -> AppRoute {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return AppRoute::Today;
    }

    // Collapse leading slashes so scheme-relative inputs (`//work`) stay local paths
    // rather than being interpreted as an authority host by `Url::join`.
    let candidate = format!("/{}", trimmed.trim_start_matches('/'));

    let base = Url::parse("https://yunta.local");
    let parsed = base.ok().and_then(|b| b.join(&candidate).ok());

    let (raw_path, query_pairs): (String, Vec<(String, String)>) = match parsed {
        Some(url) => (
            url.path().to_string(),
            url.query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect(),
        ),
        None => {
            let no_frag = candidate.split('#').next().unwrap_or("/");
            let (p, q) = no_frag.split_once('?').unwrap_or((no_frag, ""));
            let pairs = url::form_urlencoded::parse(q.as_bytes())
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            (p.to_string(), pairs)
        }
    };

    let norm_path = if raw_path.len() > 1 {
        raw_path.trim_end_matches('/')
    } else {
        raw_path.as_str()
    };
    let norm_path = if norm_path.is_empty() { "/" } else { norm_path };

    let Ok(matched) = route_table().at(norm_path) else {
        return AppRoute::Runs;
    };

    match *matched.value {
        RouteKind::Today => AppRoute::Today,
        RouteKind::Work => {
            let filter = query_pairs
                .iter()
                .find(|(k, _)| k == "filter" || k == "q")
                .map(|(_, v)| v.clone());
            AppRoute::Work { filter }
        }
        RouteKind::Health => AppRoute::Health,
        RouteKind::Knowledge => {
            let query = query_pairs
                .iter()
                .find(|(k, _)| k == "q" || k == "query")
                .map(|(_, v)| v.clone());
            AppRoute::Knowledge { query }
        }
        RouteKind::Settings => {
            let scope = query_pairs
                .iter()
                .find(|(k, _)| k == "scope")
                .and_then(|(_, v)| match v.trim().to_ascii_lowercase().as_str() {
                    "person" => Some(SettingsScope::Person),
                    "project" => Some(SettingsScope::Project),
                    "organization" | "org" => Some(SettingsScope::Organization),
                    _ => None,
                });
            AppRoute::Settings { scope }
        }
        RouteKind::Editor => AppRoute::Editor,
        RouteKind::Daemon => AppRoute::Daemon,
        RouteKind::Runs => AppRoute::Runs,
        RouteKind::RunById => {
            let decoded = matched
                .params
                .get("id")
                .map(|raw_id| percent_decode_str(raw_id).decode_utf8_lossy().into_owned())
                .unwrap_or_default();
            if decoded.is_empty() {
                AppRoute::Runs
            } else {
                AppRoute::Run(decoded)
            }
        }
        RouteKind::Decisions => AppRoute::Decision(None),
        RouteKind::DecisionById => {
            let decoded = matched
                .params
                .get("id")
                .map(|raw_id| percent_decode_str(raw_id).decode_utf8_lossy().into_owned())
                .filter(|s| !s.is_empty());
            AppRoute::Decision(decoded)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_canonical_trailing_slash_query_fragment_and_percent_encoded_routes() {
        assert_eq!(parse_app_route(""), AppRoute::Today);
        assert_eq!(parse_app_route("/"), AppRoute::Today);
        assert_eq!(parse_app_route("/today/#section"), AppRoute::Today);
        assert_eq!(
            parse_app_route("/work/?filter=payments+api#top"),
            AppRoute::Work {
                filter: Some("payments api".to_string())
            }
        );
        assert_eq!(
            parse_app_route("/settings?scope=project"),
            AppRoute::Settings {
                scope: Some(SettingsScope::Project)
            }
        );
        assert_eq!(
            parse_app_route("/settings?scope=organization"),
            AppRoute::Settings {
                scope: Some(SettingsScope::Organization)
            }
        );
        assert_eq!(
            parse_app_route("/knowledge?q=auth%20tokens"),
            AppRoute::Knowledge {
                query: Some("auth tokens".to_string())
            }
        );
        assert_eq!(
            parse_app_route("/runs/run%5F01/?tab=map"),
            AppRoute::Run("run_01".to_string())
        );
        assert_eq!(
            parse_app_route("/decisions/dec%2D42/"),
            AppRoute::Decision(Some("dec-42".to_string()))
        );
        assert_eq!(parse_app_route("/decisions"), AppRoute::Decision(None));
        assert_eq!(parse_app_route("//work"), AppRoute::Work { filter: None });
        assert_eq!(parse_app_route("/unknown/path"), AppRoute::Runs);
    }
}
