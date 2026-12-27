//! Canonical event-log comparison for cross-surface parity tests.
//!
//! Normalizes local repository digests and run identifiers (`RunId`, `DecisionId`, `SessionId`,
//! `LeaseId`, git commit SHAs, worktree prefixes, log-hash receipts, and
//! judgment timings) using consistent first-appearance placeholders
//! (`<RUN_1>`, `<DEC_1>`, `<COMMIT_1>`, `<WORKTREE_1>`, ...), while keeping
//! every semantic field (event sequence, node visits, document digests, note
//! parts/passages/text digests, decision menus/resolutions, findings, and
//! outcomes) intact for byte-for-byte comparison.
//!
//! A surface that answers before the run goes on is compared once the run settled: [`until`] waits
//! for it.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::Value;
use yunta_domain::event::{Event, Surface};

/// How long [`until`] lets go of the thread between two looks: short enough that a test waits for
/// nothing but the run.
const BETWEEN_LOOKS: Duration = Duration::from_millis(25);

/// How long [`until`] waits: a run of these tests settles in well under a second, a loaded machine
/// takes many times that, and only what never comes takes it whole.
const GIVES_UP_AFTER: Duration = Duration::from_secs(60);

/// Waits for `holds` to be true of a run that goes on by itself after its daemon answered.
///
/// The run goes on in the thread that looks at it, so the pause is counted from the end of each
/// look. Looks at a fixed rate would follow one another once each takes longer than the rate, and
/// the run would never have its turn.
///
/// # Panics
///
/// When `what` did not happen in time.
pub async fn until(what: &str, mut holds: impl FnMut() -> bool) {
    let waits = async {
        while !holds() {
            tokio::time::sleep(BETWEEN_LOOKS).await;
        }
    };
    let waited = tokio::time::timeout(GIVES_UP_AFTER, waits).await;
    assert!(
        waited.is_ok(),
        "{what} did not happen within {GIVES_UP_AFTER:?}"
    );
}

/// Controls how [`canonicalize_event_log`] handles timestamps and bridge relay metadata.
#[derive(Debug, Clone, Copy, Default)]
pub struct CanonicalizeOptions {
    /// Replace event timestamps with the constant placeholder (`<TS>`) when runs
    /// execute against live wall-clock daemons.
    pub normalize_timestamps: bool,
    /// Clear `actor.relayed_by` to `null` when comparing a direct actor against a
    /// delegated bridge relay acting on behalf of the exact same `actor.kind` and
    /// `actor.id` (callers still assert `relayed_by` and `actor.via` explicitly).
    pub normalize_relayed_by: bool,
}

/// Canonicalized JSON byte representation of a run's [`Event`] log alongside
/// its extracted per-sequence `actor.via` surfaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalEventLog {
    /// Deterministic pretty-printed JSON bytes with `<SURFACE>` substituted
    /// for `actor.via`.
    pub canonical_bytes: Vec<u8>,
    /// Per-event `(seq, actor.via)` surface trace extracted before substitution.
    pub surfaces: Vec<(u64, Surface)>,
}

impl CanonicalEventLog {
    /// Returns every `(seq, via)` pair where `actor.via != Surface::Engine`.
    #[must_use]
    pub fn non_engine_surfaces(&self) -> Vec<(u64, Surface)> {
        self.surfaces
            .iter()
            .copied()
            .filter(|(_, via)| *via != Surface::Engine)
            .collect()
    }

    /// Returns the canonical JSON as UTF-8 for readable assertion diffs.
    #[must_use]
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.canonical_bytes).unwrap_or("")
    }
}

struct PlaceholderTable {
    prefix: &'static str,
    seen: BTreeMap<String, String>,
}

impl PlaceholderTable {
    fn new(prefix: &'static str) -> Self {
        Self {
            prefix,
            seen: BTreeMap::new(),
        }
    }

    fn map(&mut self, raw: &str) -> String {
        if let Some(existing) = self.seen.get(raw) {
            return existing.clone();
        }
        let next = format!("<{}_{}>", self.prefix, self.seen.len() + 1);
        self.seen.insert(raw.to_string(), next.clone());
        next
    }
}

struct Canonicalizer {
    opts: CanonicalizeOptions,
    runs: PlaceholderTable,
    repositories: PlaceholderTable,
    decisions: PlaceholderTable,
    sessions: PlaceholderTable,
    leases: PlaceholderTable,
    steps: PlaceholderTable,
    commits: PlaceholderTable,
    worktrees: PlaceholderTable,
    receipts: PlaceholderTable,
    raw_run_ids: Vec<(String, String)>,
}

impl Canonicalizer {
    fn new(opts: CanonicalizeOptions) -> Self {
        Self {
            opts,
            runs: PlaceholderTable::new("RUN"),
            repositories: PlaceholderTable::new("REPO"),
            decisions: PlaceholderTable::new("DEC"),
            sessions: PlaceholderTable::new("SESS"),
            leases: PlaceholderTable::new("LEASE"),
            steps: PlaceholderTable::new("STEP"),
            commits: PlaceholderTable::new("COMMIT"),
            worktrees: PlaceholderTable::new("WORKTREE"),
            receipts: PlaceholderTable::new("RECEIPT"),
            raw_run_ids: Vec::new(),
        }
    }

    fn map_run_id(&mut self, raw: &str) -> String {
        let placeholder = self.runs.map(raw);
        if !self.raw_run_ids.iter().any(|(r, _)| r == raw) {
            self.raw_run_ids
                .push((raw.to_string(), placeholder.clone()));
        }
        placeholder
    }

    fn scrub_embedded_run_ids(&self, s: &str) -> String {
        let mut out = s.to_string();
        for (raw, placeholder) in &self.raw_run_ids {
            out = out.replace(raw, placeholder);
            if raw.len() >= 6 {
                let short = &raw[raw.len() - 6..];
                let short_lower = short.to_ascii_lowercase();
                out = out.replace(short, placeholder);
                out = out.replace(&short_lower, placeholder);
            }
        }
        out
    }

    fn canonicalize_worktree(&mut self, raw_path: &str) -> String {
        let scrubbed = self.scrub_embedded_run_ids(raw_path);
        let base = std::path::Path::new(&scrubbed)
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or("tree");
        let slot = self.worktrees.map(&scrubbed);
        format!("{slot}:{base}")
    }

    fn canonicalize_body(&mut self, body: &mut Value) {
        let Some(obj) = body.as_object_mut() else {
            return;
        };
        let kind = obj
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        if kind == "run_created"
            && obj
                .get("target")
                .is_some_and(|target| target.get("repository").is_none())
        {
            if let Some(Value::String(id)) = obj.get_mut("project") {
                *id = self.repositories.map(id);
            }
            if let Some(Value::String(id)) = obj
                .get_mut("target")
                .and_then(|t| t.get_mut("repository_id"))
            {
                *id = self.repositories.map(id);
            }
        }
        if let Some(val) = obj.get_mut("decision") {
            if let Some(raw) = val.as_str() {
                *val = Value::String(self.decisions.map(raw));
            }
        }
        for key in ["session", "parked_session"] {
            if let Some(val) = obj.get_mut(key) {
                if let Some(raw) = val.as_str() {
                    *val = Value::String(self.sessions.map(raw));
                }
            }
        }
        if let Some(val) = obj.get_mut("lease_id") {
            if let Some(raw) = val.as_str() {
                *val = Value::String(self.leases.map(raw));
            }
        }
        if let Some(val) = obj.get_mut("step") {
            if let Some(raw) = val.as_str() {
                *val = Value::String(self.steps.map(raw));
            }
        }
        for key in ["base_sha", "base_commit", "commit", "sha"] {
            if let Some(val) = obj.get_mut(key) {
                if let Some(raw) = val.as_str() {
                    if !raw.is_empty() {
                        *val = Value::String(self.commits.map(raw));
                    }
                }
            }
        }
        if let Some(val) = obj.get_mut("tree") {
            if let Some(raw) = val.as_str() {
                *val = Value::String(self.canonicalize_worktree(raw));
            }
        }
        for key in ["branch_name", "old_branch", "new_branch"] {
            if let Some(val) = obj.get_mut(key) {
                if let Some(raw) = val.as_str() {
                    *val = Value::String(self.scrub_embedded_run_ids(raw));
                }
            }
        }
        if let Some(val) = obj.get_mut("receipt") {
            if let Some(raw) = val.as_str() {
                *val = Value::String(self.receipts.map(raw));
            }
        }
        if self.opts.normalize_timestamps {
            for key in ["expires_at", "retry_at", "from", "until"] {
                if let Some(val) = obj.get_mut(key) {
                    if !val.is_null() {
                        *val = Value::String("<TS>".to_string());
                    }
                }
            }
        }
        if matches!(kind.as_str(), "criteria_judged" | "delivery_judged") {
            if let Some(results) = obj.get_mut("results").and_then(Value::as_array_mut) {
                for item in results {
                    if let Some(item_obj) = item.as_object_mut() {
                        if item_obj.contains_key("duration_ms") {
                            item_obj.insert("duration_ms".to_string(), Value::from(0));
                        }
                    }
                }
            }
        }
        if kind == "note_answered" {
            if let Some(note_obj) = obj.get_mut("note").and_then(Value::as_object_mut) {
                if let Some(val) = note_obj.get_mut("decision") {
                    if let Some(raw) = val.as_str() {
                        *val = Value::String(self.decisions.map(raw));
                    }
                }
            }
        }
        if kind == "node_failed" {
            if let Some(fail_obj) = obj.get_mut("failure").and_then(Value::as_object_mut) {
                if let Some(val) = fail_obj.get_mut("step") {
                    if let Some(raw) = val.as_str() {
                        *val = Value::String(self.steps.map(raw));
                    }
                }
                if let Some(val) = fail_obj.get_mut("decision") {
                    if let Some(raw) = val.as_str() {
                        *val = Value::String(self.decisions.map(raw));
                    }
                }
                if let Some(unanswered) =
                    fail_obj.get_mut("unanswered").and_then(Value::as_array_mut)
                {
                    for item in unanswered {
                        if let Some(item_obj) = item.as_object_mut() {
                            if let Some(val) = item_obj.get_mut("decision") {
                                if let Some(raw) = val.as_str() {
                                    *val = Value::String(self.decisions.map(raw));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Canonicalizes a sequence of [`Event`]s into deterministic JSON bytes plus
/// their extracted `actor.via` surfaces.
///
/// # Panics
///
/// Panics only if `serde_json` fails to serialize a valid [`Event`] struct.
#[must_use]
pub fn canonicalize_event_log(events: &[Event], opts: CanonicalizeOptions) -> CanonicalEventLog {
    let mut canon = Canonicalizer::new(opts);
    let mut surfaces = Vec::with_capacity(events.len());
    let mut out_events = Vec::with_capacity(events.len());

    for ev in events {
        surfaces.push((ev.seq.get(), ev.actor.via));
        let mut val = serde_json::to_value(ev)
            .unwrap_or_else(|e| unreachable!("domain Event serialization cannot fail: {e}"));
        if let Some(obj) = val.as_object_mut() {
            let run_placeholder = canon.map_run_id(ev.run.as_str());
            obj.insert("run".to_string(), Value::String(run_placeholder));

            if opts.normalize_timestamps && obj.contains_key("at") {
                obj.insert("at".to_string(), Value::String("<TS>".to_string()));
            }

            if let Some(actor) = obj.get_mut("actor").and_then(Value::as_object_mut) {
                actor.insert("via".to_string(), Value::String("<SURFACE>".to_string()));
                if opts.normalize_relayed_by && ev.actor.via != Surface::Engine {
                    actor.insert("relayed_by".to_string(), Value::Null);
                }
            }

            if let Some(body) = obj.get_mut("body") {
                canon.canonicalize_body(body);
            }
        }
        out_events.push(val);
    }

    let canonical_bytes = serde_json::to_vec_pretty(&out_events)
        .unwrap_or_else(|e| unreachable!("canonical JSON serialization cannot fail: {e}"));
    CanonicalEventLog {
        canonical_bytes,
        surfaces,
    }
}

/// Asserts that two event logs produce byte-identical canonical JSON and that
/// non-engine events on `left` and `right` originated from `expected_left` and
/// `expected_right` respectively.
///
/// # Panics
///
/// Panics with a readable diff if canonical bytes differ or if `actor.via`
/// does not match the expected surfaces.
pub fn assert_canonical_event_logs_match(
    left_label: &str,
    left_events: &[Event],
    expected_left: Surface,
    right_label: &str,
    right_events: &[Event],
    expected_right: Surface,
    opts: CanonicalizeOptions,
) {
    let left = canonicalize_event_log(left_events, opts);
    let right = canonicalize_event_log(right_events, opts);

    assert_eq!(
        left.canonical_bytes,
        right.canonical_bytes,
        "canonicalized EventLogs diverged between `{left_label}` and `{right_label}`:\n--- {left_label} ---\n{}\n--- {right_label} ---\n{}",
        left.as_str(),
        right.as_str(),
    );

    let left_user = left.non_engine_surfaces();
    let right_user = right.non_engine_surfaces();
    assert!(
        !left_user.is_empty(),
        "`{left_label}` produced zero non-engine events"
    );
    assert_eq!(
        left_user.len(),
        right_user.len(),
        "non-engine event count mismatch between `{left_label}` and `{right_label}`"
    );
    for ((seq_l, via_l), (seq_r, via_r)) in left_user.iter().zip(right_user.iter()) {
        assert_eq!(seq_l, seq_r);
        assert_eq!(
            *via_l, expected_left,
            "`{left_label}` seq {seq_l} expected surface {expected_left:?}, got {via_l:?}"
        );
        assert_eq!(
            *via_r, expected_right,
            "`{right_label}` seq {seq_r} expected surface {expected_right:?}, got {via_r:?}"
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Instant;

    use yunta_domain::document::Part;
    use yunta_domain::event::{Actor, EventBody};
    use yunta_domain::id::{DecisionId, Digest, RunId, Seq, Timestamp};

    use super::*;

    fn sample_note_event(run: RunId, dec: DecisionId, via: Surface, text: &str) -> Event {
        Event {
            run,
            seq: Seq::new(3).unwrap(),
            at: Timestamp::from_millis(1_700_000_000_000),
            actor: Actor::person("alice", via),
            body: EventBody::DecisionNoted {
                decision: dec,
                part: Part::Plan,
                passage: None,
                text: Some(Digest::of_bytes(text.as_bytes())),
            },
        }
    }

    /// A run has its turn between two looks, however long each of them takes.
    #[tokio::test]
    async fn a_look_that_takes_long_leaves_the_run_its_turn() {
        let turns = 5;
        let taken = Arc::new(AtomicUsize::new(0));
        let run = Arc::clone(&taken);
        tokio::spawn(async move {
            for _ in 0..turns {
                tokio::task::yield_now().await;
                run.fetch_add(1, Ordering::Relaxed);
            }
        });
        let mut looks = 0;
        until("the run ending", || {
            looks += 1;
            let began = Instant::now();
            while began.elapsed() < BETWEEN_LOOKS * 2 {
                std::hint::spin_loop();
            }
            taken.load(Ordering::Relaxed) == turns
        })
        .await;
        // Two looks, and one more for each turn at which the machine holds this thread for a pause.
        assert!(
            looks <= turns + 2,
            "{looks} looks in {turns} turns of a run"
        );
    }

    #[test]
    fn local_repository_placeholders_preserve_registration_and_identity_mismatches() {
        let mut canon = Canonicalizer::new(CanonicalizeOptions::default());
        let mut body = serde_json::json!({
            "kind": "run_created",
            "project": "first",
            "target": {"repository_id": "second", "project_id": "api"}
        });
        canon.canonicalize_body(&mut body);
        assert_eq!(
            body,
            serde_json::json!({
                "kind": "run_created",
                "project": "<REPO_1>",
                "target": {"repository_id": "<REPO_2>", "project_id": "api"}
            })
        );
    }

    #[test]
    fn canonicalize_matches_across_surfaces_and_detects_semantic_drift() {
        let run_a = RunId::from_parts(1_700_000_000_000, 1);
        let run_b = RunId::from_parts(1_700_000_000_000, 2);
        let dec_a = DecisionId::from_parts(1_700_000_000_000, 10);
        let dec_b = DecisionId::from_parts(1_700_000_000_000, 20);

        let ev_cli = vec![sample_note_event(run_a, dec_a, Surface::Cli, "Looks sharp")];
        let ev_web = vec![sample_note_event(
            run_b.clone(),
            dec_b.clone(),
            Surface::Web,
            "Looks sharp",
        )];
        assert_canonical_event_logs_match(
            "cli",
            &ev_cli,
            Surface::Cli,
            "web",
            &ev_web,
            Surface::Web,
            CanonicalizeOptions::default(),
        );

        let ev_drift = vec![sample_note_event(
            run_b,
            dec_b,
            Surface::Web,
            "Different note",
        )];
        let left = canonicalize_event_log(&ev_cli, CanonicalizeOptions::default());
        let right = canonicalize_event_log(&ev_drift, CanonicalizeOptions::default());
        assert_ne!(
            left.canonical_bytes, right.canonical_bytes,
            "different note text digests must produce distinct canonical bytes"
        );
    }
}
