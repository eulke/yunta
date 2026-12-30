//! A webhook and a poll both request the same read. A readable condition never
//! overrides a terminal state or a deadline. Only the revision that asked the
//! question can commit its evidence and answer together.

use std::collections::BTreeSet;
use std::sync::Arc;

use yunta_domain::event::{
    Actor, DecisionKind, DecisionResolutionHow, Event, EventBody, RoutingDecision, RunStatus,
};
use yunta_domain::fold::{OpenDecision, RunState};
use yunta_domain::id::{Digest, OptionId, RunId, Timestamp};
use yunta_domain::pull_request::{PullRequestFacts, PullRequestSignal, ReviewState};
use yunta_domain::workflow::{GateNode, NodeKind};
use yunta_forge::port::{
    PullRequestNeeds, PullRequestObservation, PullRequestState, PullRequestTarget,
};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_store::traits::StoreError;

use super::{deadline_passed, forge_error_to_protocol, store_err, Engine, Written};

struct Waiting<'a> {
    open: &'a OpenDecision,
    gate: GateNode,
    since: Timestamp,
}

impl Waiting<'_> {
    fn ask(&self, needs: &mut PullRequestNeeds) {
        use PullRequestSignal::*;
        let signals = self
            .gate
            .options
            .iter()
            .filter(|option| self.offers(&option.id))
            .flat_map(|option| option.pull_request_signals())
            .flat_map(PullRequestSignal::conditions);
        for signal in signals {
            match signal {
                CiPassed | CiFailed | CiPending => needs.ci = true,
                Approved | ChangesRequested => needs.reviews = true,
                ThreadsResolved | ThreadsOpen => needs.threads = true,
                Mergeable | Conflicts | UpToDate | Behind => needs.mergeability = true,
                AutoMerge | AutoMergeOff => needs.auto_merge = true,
                Queued | NotQueued => needs.queue = true,
                Draft | NotDraft | Wip | NotWip | Ready => {}
                NewComment => {
                    needs.comments_since = Some(
                        needs
                            .comments_since
                            .map_or(self.since, |at| at.min(self.since)),
                    )
                }
            }
        }
    }

    fn offers(&self, id: &OptionId) -> bool {
        self.open
            .menu
            .iter()
            .any(|entry| entry.offered && entry.id == *id)
    }

    fn answer(&self, state: PullRequestState, facts: &PullRequestFacts) -> Option<&OptionId> {
        let terminal = matches!(state, PullRequestState::Closed | PullRequestState::Merged);
        let conditions = self.gate.observes_pull_request() && !terminal;
        self.gate.options.iter().find_map(|option| {
            let satisfied = if conditions {
                let signals = option.pull_request_signals();
                !signals.is_empty() && signals.iter().all(|&signal| facts.matches(signal))
            } else {
                state.gate_option_name() == Some(option.id.as_str())
            };
            (satisfied && self.offers(&option.id)).then_some(&option.id)
        })
    }

    fn expiry(&self, engine: &Engine, run: &RunId, state: &RunState) -> Option<OptionId> {
        if !deadline_passed(state, self.open, engine.now().as_millis()) {
            return None;
        }
        let plan = engine.checked_workflow_of(run, state, &self.open.node)?;
        yunta_domain::scheduler::expiry_option(self.open, &plan).cloned()
    }
}

impl Engine {
    /// A branch must not leave the checkout when no connector can publish it.
    pub fn check_forge_publication(&self) -> Result<(), ProtocolError> {
        self.forge.check_publication().map_err(|_| {
            ProtocolError::refused(
                "forge_unconfigured",
                "Select a pull request connector in trusted configuration and link this repository in Settings before publishing.",
            )
        })
    }

    /// A PR number only identifies a change within the repository selected at run start.
    pub(crate) fn check_run_forge(&self, state: &RunState) -> Result<(), ProtocolError> {
        if let Some((provider, repo)) = self.forge.connector() {
            let recorded = state
                .target
                .as_ref()
                .and_then(|target| target.repository.as_deref());
            if state.config.forge.connector.as_ref() != Some(provider) || recorded != Some(repo) {
                return Err(ProtocolError::refused(
                    "forge_binding_changed",
                    "Restore the connector and repository this run started with before accessing its pull request.",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn check_queue_forge(&self, parent: &str) -> Result<(), ProtocolError> {
        if self.forge.connector().is_none() {
            return Ok(());
        }
        let run = RunId::parse(parent).map_err(|_| {
            ProtocolError::refused(
                "forge_binding_changed",
                "The queue entry does not identify a run with a repository.",
            )
        })?;
        self.check_run_forge(&self.fold_run_state(&run)?)
    }

    pub(super) fn observed_gate(
        &self,
        run: &RunId,
        events: &[Event],
        open: &OpenDecision,
    ) -> Option<GateNode> {
        if !matches!(open.kind, DecisionKind::Gate | DecisionKind::PullRequest) {
            return None;
        }
        let workflow = self.workflow_for_node_path(run, events, &open.node)?;
        match &workflow.nodes.get(&open.node.leaf())?.kind {
            NodeKind::Gate(gate) if gate.external.is_some() => Some(gate.clone()),
            _ => None,
        }
    }

    /// Returns whether the caller should drive the run. Recording a change in what
    /// a gate waits for updates readers without starting work.
    pub async fn hear_from_the_forge(&self, run: &RunId) -> Result<bool, ProtocolError> {
        let Some(number) = self.existing_pr_for_run(run) else {
            return Ok(false);
        };
        let (events, state) = self.existing_run(run)?;
        let mut waiting = state
            .open_decisions
            .values()
            .filter_map(|open| {
                let gate = self.observed_gate(run, &events, open)?;
                let since = events
                    .iter()
                    .rev()
                    .find(|e| e.seq == open.opened_at_seq)?
                    .at;
                Some(Waiting { open, gate, since })
            })
            .collect::<Vec<_>>();
        if waiting.is_empty() && !state.status.is_final() {
            return Ok(false);
        }
        waiting.sort_by_key(|gate| gate.open.turn());
        let detailed = waiting.iter().any(|gate| gate.gate.observes_pull_request());
        let due = waiting
            .iter()
            .any(|gate| gate.expiry(self, run, &state).is_some());
        let answer = if due {
            None
        } else {
            self.check_run_forge(&state)?;
            let mut needs = PullRequestNeeds::default();
            for gate in &waiting {
                gate.ask(&mut needs);
            }
            Some(self.read_pull_request(number, needs, detailed).await?)
        };
        self.until_written(run, || {
            let result = self.write_forge_answer(run, &waiting, events.len(), answer.as_ref())?;
            Ok(match result {
                Written::Yes => Some(true),
                Written::Nothing => Some(false),
                Written::Overtaken => None,
            })
        })
    }

    async fn read_pull_request(
        &self,
        number: u64,
        needs: PullRequestNeeds,
        detailed: bool,
    ) -> Result<PullRequestObservation, ProtocolError> {
        let forge = Arc::clone(&self.forge);
        let mut observation = tokio::task::spawn_blocking(move || {
            if detailed {
                forge.observe_pull_request(number, needs)
            } else {
                forge
                    .get_pull_request(number)
                    .map(|record| PullRequestObservation {
                        record,
                        facts: PullRequestFacts::default(),
                    })
            }
        })
        .await
        .map_err(|_| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("forge_sync_failed"),
                format!("Could not check pull request #{number}."),
            )
        })?
        .map_err(forge_error_to_protocol)?;
        if detailed {
            self.clean_pull_request_facts(&mut observation.facts);
        }
        Ok(observation)
    }

    /// Reconsider the same read after an unrelated append. An intervening publication
    /// or observation supersedes it, even if the same gate is still open.
    fn write_forge_answer(
        &self,
        run: &RunId,
        asked: &[Waiting<'_>],
        before: usize,
        observation: Option<&PullRequestObservation>,
    ) -> Result<Written, ProtocolError> {
        let (events, state) = self.existing_run(run)?;
        if events.iter().skip(before).any(|event| {
            matches!(
                event.body,
                EventBody::PullRequestOpened { .. }
                    | EventBody::PullRequestObserved { .. }
                    | EventBody::PullRequestChanged { .. }
                    | EventBody::BranchRebound { .. }
                    | EventBody::CommitRecorded { .. }
            )
        }) {
            return Ok(Written::Nothing);
        }
        if state.status.is_final() {
            if let Some(answer) = observation {
                self.keep_forge_answer(run, &answer.record)?;
            }
            return Ok(Written::Nothing);
        }
        let waiting = asked
            .iter()
            .filter(|gate| state.open_decisions.get(&gate.open.decision) == Some(gate.open))
            .collect::<Vec<_>>();
        for gate in &waiting {
            if let Some(option) = gate.expiry(self, run, &state) {
                if state.status == RunStatus::Stopped {
                    return Ok(Written::Nothing);
                }
                return self.commit_expiry(run, &state, gate.open, Some(&option));
            }
        }
        let Some(observation) = observation else {
            return Ok(Written::Nothing);
        };
        let pr = &observation.record;
        let number = pr.number;
        let detailed = waiting.iter().any(|gate| gate.gate.observes_pull_request());
        if detailed {
            let published = state.pull_request.as_deref().ok_or_else(|| {
                ProtocolError::invalid(
                    "unpublished_revision",
                    "Publish this branch before checking the pull request.",
                )
            })?;
            if PullRequestTarget::from(published).check(pr).is_err()
                || published.head_sha != state.head_commit
                || observation.facts.head_sha != published.head_sha
            {
                return Err(ProtocolError::conflict("pull_request_revision_changed", serde_json::json!({"number":number}),
                    "The pull request no longer matches the published branch and commit. Publish the current revision before continuing."));
            }
        }
        let seen = if !observation.facts.comments.is_empty() {
            comments_seen(&events, number)
        } else {
            BTreeSet::new()
        };
        let mut pending = None;
        for gate in &waiting {
            let open = gate.open;
            let mut facts = observation.facts.clone();
            let wants_comments = gate
                .gate
                .options
                .iter()
                .any(|o| o.on.contains(&PullRequestSignal::NewComment));
            facts.comments.retain(|c| {
                wants_comments && c.created_at >= gate.since && !seen.contains(c.id.as_str())
            });
            let changed = gate.gate.observes_pull_request()
                && state.pull_request.as_ref().is_some_and(|published| {
                    published.observed_for.as_ref() != Some(&open.decision)
                        || published.facts.as_deref() != Some(&facts)
                });
            let evidence = || {
                (
                    Actor::engine(),
                    EventBody::PullRequestObserved {
                        number,
                        decision: Some(open.decision.clone()),
                        facts: Box::new(facts.clone()),
                    },
                )
            };
            let Some(option) = gate.answer(pr.state, &facts) else {
                if changed
                    && pending.is_none()
                    && waiting
                        .first()
                        .is_some_and(|first| first.open.decision == open.decision)
                {
                    pending = Some(evidence());
                }
                continue;
            };
            self.validate_run_continuation_policy(run, &state)?;
            self.validate_launches_to_come(run, &state)?;
            let mut batch = Vec::new();
            if changed {
                batch.push(evidence());
            }
            if pr.state != PullRequestState::Open {
                batch.push((
                    Actor::engine(),
                    EventBody::PullRequestChanged {
                        number,
                        state: pr.state.name().to_owned(),
                        receipt: None,
                        reviewer: None,
                    },
                ));
            }
            batch.push((
                Actor::engine(),
                EventBody::DecisionResolved {
                    decision: open.decision.clone(),
                    option: option.clone(),
                    text: None,
                    checked_revision: None,
                    how: DecisionResolutionHow::Forge,
                    outside_plan: None,
                },
            ));
            batch.extend(Self::gate_completion(
                &state,
                open,
                option,
                RoutingDecision::Gate,
            ));
            return self.commit_automatic_decision(run, &state, batch);
        }
        if let Some(evidence) = pending {
            match self
                .store
                .append_checked_batch(run, state.last_seq, self.now(), vec![evidence])
            {
                Ok(Some(_)) => self.emit_run_event(run),
                Err(StoreError::SequenceMismatch { .. }) => return Ok(Written::Overtaken),
                Err(StoreError::RunFinalized { .. }) | Ok(None) => {}
                Err(err) => return Err(store_err(err)),
            }
        }
        Ok(Written::Nothing)
    }

    pub(crate) fn clean_pull_request_facts(&self, facts: &mut PullRequestFacts) {
        /// A gate needs a recent sample of feedback, even on very long discussions.
        const MAX_COMMENTS: usize = 32;
        /// Bound the log to an excerpt per comment, keeping the link to the whole discussion.
        const COMMENT_CHARS: usize = 2_048;
        /// Keep individual check details small even for large matrices.
        const MAX_CHECKS: usize = 100;
        let redactor = self.active_redactor();
        let excerpt =
            |value: &str, max| redactor.redact(value).chars().take(max).collect::<String>();
        let public_link = |raw: &str| {
            let mut url = url::Url::parse(raw).ok()?;
            if !matches!(url.scheme(), "https" | "http")
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return None;
            }
            url.set_query(None);
            (url.as_str().len() <= COMMENT_CHARS).then(|| redactor.redact(url.as_str()))
        };
        if let Some(ReviewState::Approved { by, .. }) = &mut facts.review {
            *by = excerpt(by, 128);
        }
        if let Some(ci) = &mut facts.ci {
            ci.checks
                .sort_by_key(|c| c.state == yunta_domain::pull_request::CiState::Passed);
            ci.checks.truncate(MAX_CHECKS);
            for check in &mut ci.checks {
                check.name = excerpt(&check.name, 256);
                check.url = check.url.as_deref().and_then(public_link);
            }
        }
        facts
            .comments
            .retain(|c| !c.id.trim().is_empty() && c.id.len() <= 512 && !c.body.trim().is_empty());
        facts
            .comments
            .sort_by(|a, b| (b.created_at, &b.id).cmp(&(a.created_at, &a.id)));
        let mut seen = BTreeSet::new();
        facts.comments.retain(|c| seen.insert(c.id.clone()));
        facts.comments.truncate(MAX_COMMENTS);
        for comment in &mut facts.comments {
            comment.id = Digest::of_bytes(comment.id.as_bytes()).to_string();
            comment.author = excerpt(&comment.author, 128);
            comment.body = excerpt(&comment.body, COMMENT_CHARS);
            comment.url = comment.url.as_deref().and_then(public_link);
        }
    }
}

/// Only a decision that already took the feedback consumes it. An unchanged
/// comment can keep satisfying one part of a conjunction while CI is pending.
fn comments_seen(events: &[Event], number: u64) -> BTreeSet<&str> {
    let mut answered = BTreeSet::new();
    let mut seen = BTreeSet::new();
    for event in events.iter().rev() {
        match &event.body {
            EventBody::DecisionResolved {
                decision,
                how: DecisionResolutionHow::Forge,
                ..
            } => {
                answered.insert(decision);
            }
            EventBody::PullRequestObserved {
                number: n,
                decision: Some(id),
                facts,
            } if *n == number && answered.remove(id) => {
                seen.extend(facts.comments.iter().map(|c| c.id.as_str()));
            }
            _ => {}
        }
    }
    seen
}
