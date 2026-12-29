//! Links from a tool to the pages of Yunta.
//!
//! They carry no token: a link in an item is read by many people, and each one signs in as
//! themselves.

use url::Url;
use yunta_domain::document::Part;
use yunta_domain::id::{DecisionId, RunId};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::views::DecisionView;

/// Where the review of a decision opens.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Anchor {
    /// The place, as the review names it.
    pub place: Option<String>,
    /// Lines of a file, `12-24`.
    pub lines: Option<String>,
}

impl Anchor {
    /// What a person looks at first in `decision`: the last note, then what was found, then the
    /// plan, the first changed file or the questions.
    #[must_use]
    pub fn of(decision: &DecisionView) -> Self {
        let at = |place: String, lines| Self {
            place: Some(place),
            lines,
        };
        if let Some(note) = decision.notes.last() {
            let lines = note.passage.map(|p| format!("{}-{}", p.start, p.end));
            return at(place_of(&note.part), lines);
        }
        let open = decision.findings.iter().filter(|finding| !finding.settled);
        let located = open.filter_map(|finding| finding.location.as_deref());
        let mut located = located
            .map(str::trim)
            .filter(|location| !location.is_empty());
        if let Some(location) = located.next() {
            let (path, lines) = match location.rsplit_once(':') {
                Some((path, lines)) if !path.is_empty() && is_range(lines) => {
                    (path, Some(lines.to_owned()))
                }
                _ => (location, None),
            };
            let is_changed = decision.diff_files.contains_key(path);
            let place = is_changed.then(|| format!("file:{path}"));
            return at(place.unwrap_or_else(|| "findings".into()), lines);
        }
        if !decision.findings.is_empty() {
            return at("findings".into(), None);
        }
        if decision.plan.is_some() {
            return at("overview".into(), None);
        }
        if let Some(path) = decision.diff_files.keys().next() {
            return at(format!("file:{path}"), None);
        }
        if decision.questions.is_some() {
            return at("questions".into(), None);
        }
        Self::default()
    }
}

fn is_range(lines: &str) -> bool {
    !lines.is_empty() && lines.chars().all(|c| c.is_ascii_digit() || c == '-')
}

/// The place of the review that shows `part`, as the web page names it. What somebody opened there
/// is told with the same names.
#[must_use]
pub fn place_of(part: &Part) -> String {
    match part {
        Part::Decision
        | Part::Plan
        | Part::Claim
        | Part::Why
        | Part::Picture
        | Part::LookFirst
        | Part::Outcomes
        | Part::How
        | Part::Money
        | Part::Shape { .. }
        | Part::Same
        | Part::Unchecked
        | Part::Shown { .. } => "overview".into(),
        Part::Step { step }
        | Part::Change { step, .. }
        | Part::Proof { step }
        | Part::ProofFile { step, .. } => format!("step:{step}"),
        Part::ChangedFile { path } => format!("file:{path}"),
        Part::Choices | Part::Choice { .. } => "choices".into(),
        Part::LeftOut => "left_out".into(),
        Part::Risks => "risks".into(),
        Part::Findings | Part::Finding { .. } => "findings".into(),
        Part::QualifiedShown { inner, .. } => place_of(inner),
    }
}

/// The page of `run` in the Yunta at `public_url`.
pub fn run(public_url: &str, run: &RunId) -> Result<String, ProtocolError> {
    page(public_url, &format!("/runs/{run}")).map(String::from)
}

/// The receipt of `run`.
pub fn receipt(public_url: &str, run: &RunId) -> Result<String, ProtocolError> {
    let mut url = page(public_url, &format!("/runs/{run}"))?;
    url.set_query(Some("record=receipt"));
    Ok(url.into())
}

/// The page of `run` with the window that raises its limit, where the person signs it.
pub fn raise_limit(public_url: &str, run: &RunId) -> Result<String, ProtocolError> {
    let mut url = page(public_url, &format!("/runs/{run}"))?;
    url.set_query(Some("raise=limit"));
    Ok(url.into())
}

/// The review of `decision`, open at `anchor`.
pub fn decision(
    public_url: &str,
    run: &RunId,
    decision: &DecisionId,
    anchor: &Anchor,
) -> Result<String, ProtocolError> {
    let mut url = page(public_url, &format!("/runs/{run}/decisions/{decision}"))?;
    for (name, value) in [("place", &anchor.place), ("lines", &anchor.lines)] {
        let value = value.as_deref().map(str::trim);
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            url.query_pairs_mut().append_pair(name, value);
        }
    }
    Ok(url.into())
}

/// `path` at `public_url`, with nothing else of it: what a person pasted can hold a token.
fn page(public_url: &str, path: &str) -> Result<Url, ProtocolError> {
    let refused = |fix: &str| {
        ProtocolError::invalid("invalid_public_url", "The bridge public URL is invalid.")
            .with_fix(fix)
    };
    let mut url = Url::parse(public_url.trim())
        .map_err(|_| refused("Set an HTTP or HTTPS public URL for the bridge."))?;
    let has_credentials = !url.username().is_empty() || url.password().is_some();
    if !matches!(url.scheme(), "https" | "http") || has_credentials {
        return Err(refused(
            "Use an HTTP or HTTPS public URL without credentials.",
        ));
    }
    url.set_path(path);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Shared messages carry no credentials, and nothing of the address they are built from but
    /// where it is.
    /// Reached by: `crates/bridge-github/src/update.rs`, `crates/bridge-jira/src/update.rs`, `crates/bridge-slack/src/lib.rs`
    #[test]
    fn a_link_keeps_only_the_place_it_opens() {
        let (at, of) = (RunId::example(), DecisionId::example());
        let base = "https://review.example/entry?t=temporary#temporary";
        let page = format!("https://review.example/runs/{at}");
        assert_eq!(run(base, &at).unwrap(), page);
        assert_eq!(
            receipt(base, &at).unwrap(),
            format!("{page}?record=receipt")
        );
        assert_eq!(
            raise_limit(base, &at).unwrap(),
            format!("{page}?raise=limit")
        );
        let review = format!("{page}/decisions/{of}");
        let nowhere = Anchor::default();
        assert_eq!(decision(base, &at, &of, &nowhere).unwrap(), review);
        let anchor = Anchor {
            place: Some("step:auth".into()),
            lines: Some("12-24".into()),
        };
        assert_eq!(
            decision(base, &at, &of, &anchor).unwrap(),
            format!("{review}?place=step%3Aauth&lines=12-24")
        );
        for base in ["file:///home/reviewer", "https://user:key@review.example"] {
            assert!(run(base, &at).is_err());
            assert!(decision(base, &at, &of, &anchor).is_err());
        }
    }
}
