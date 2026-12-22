//! One projection of the current daemon snapshot drives navigation, counts and alerts.
//! A decision remains addressable even after another client answers it. The run owns
//! its receipt and the latest stop, so neither needs a separate local queue.

use std::collections::BTreeMap;
use std::time::Instant;

use yunta_domain::event::{DecisionKind, RunStatus, StopReason};
use yunta_domain::id::{DecisionId, Digest, RunId};
use yunta_domain::workspaces::Access;
use yunta_protocol::methods::Method;
use yunta_protocol::views::{DecisionSummaryView, RunView, VerifyReport};

use crate::workspace::{
    ConnectionState, DesktopStore, FactorySection, TabKind, OVERVIEW_SESSION_ID,
};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum InboxTarget {
    Decision(RunId, DecisionId),
    Run(RunId),
}

impl InboxTarget {
    pub fn run(&self) -> &RunId {
        match self {
            Self::Decision(run, _) | Self::Run(run) => run,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiptCheck {
    Checking,
    Verified,
    /// No verdict for the receipt on screen. The request fails or the reply names a different receipt.
    Unavailable(String),
    /// The daemon checks this exact receipt and reports a mismatch.
    Failed(String),
}

#[derive(Debug, Default)]
pub struct Inbox {
    pub selection: Option<InboxTarget>,
    pub last_sync: Option<Instant>,
    pub notice: Option<InboxTarget>,
    pub alert_error: bool,
    pub practice_open: bool,
    pub return_to: Option<(String, String)>,
    checks: BTreeMap<RunId, (Digest, ReceiptCheck)>,
}

impl Inbox {
    pub fn forget_run(&mut self, id: &RunId) {
        self.checks.remove(id);
        if self
            .return_to
            .as_ref()
            .is_some_and(|(session, _)| session == id.as_str())
        {
            self.return_to = None;
        }
        self.notice.take_if(|target| target.run() == id);
        self.selection.take_if(|target| target.run() == id);
    }

    pub fn check(&self, run: &RunView) -> Option<&ReceiptCheck> {
        let (digest, status) = self.checks.get(&run.id)?;
        (run.receipt.as_ref() == Some(digest)).then_some(status)
    }

    pub fn begin_check(&mut self, id: RunId, digest: Digest) {
        self.checks.insert(id, (digest, ReceiptCheck::Checking));
    }

    pub fn finish_check(
        &mut self,
        id: &RunId,
        digest: &Digest,
        result: Result<VerifyReport, String>,
    ) {
        let Some((current, state)) = self.checks.get_mut(id) else {
            return;
        };
        if current != digest || *state != ReceiptCheck::Checking {
            return;
        }
        *state = match result {
            Ok(report)
                if report.run_id != *id || report.receipt_digest.as_ref() != Some(digest) =>
            {
                ReceiptCheck::Unavailable("The response does not match the current receipt.".into())
            }
            Ok(report) if report.ok => ReceiptCheck::Verified,
            Ok(report) => ReceiptCheck::Failed(report.reasons.join(" · ")),
            Err(message) => ReceiptCheck::Unavailable(message),
        };
    }
}

impl DesktopStore {
    pub fn online(&self) -> bool {
        matches!(
            self.connection_state,
            ConnectionState::Connected | ConnectionState::Preview
        ) && self.maintenance_reason.is_none()
    }

    pub fn can_answer(&self) -> bool {
        !self.is_read_only()
            && self
                .connected_role
                .is_some_and(|role| role.can_invoke(Method::DecisionResolve))
    }

    pub fn can_answer_decision(&self, id: &DecisionId) -> bool {
        self.can_answer()
            && self.open_decisions.iter().all(|(run, decisions)| {
                decisions.iter().filter(|d| &d.id == id).all(|summary| {
                    summary.can_resolve != Some(false) && self.project_allows(run, Access::Approve)
                })
            })
    }

    pub(crate) fn review_editable(&self, id: &DecisionId) -> bool {
        self.online()
            && self.can_answer_decision(id)
            && !self.stale_decisions.contains(id)
            && self
                .loaded_decisions
                .get(id)
                .is_some_and(|decision| decision.open)
    }

    /// The last-known count remains visible while disconnected. Actions require a live read.
    pub fn attention(&self) -> Vec<InboxTarget> {
        let mut targets = Vec::new();
        if self.can_answer() {
            for (run, summary) in self.all_open_decisions() {
                if summary.can_resolve == Some(false)
                    || !self.project_allows(&run, Access::Approve)
                    || self
                        .loaded_decisions
                        .get(&summary.id)
                        .is_some_and(|decision| {
                            !self.stale_decisions.contains(&summary.id)
                                && (!decision.open
                                    || !decision.menu.iter().any(|entry| entry.offered))
                        })
                {
                    continue;
                }
                targets.push(InboxTarget::Decision(run, summary.id));
            }
        }
        for run in &self.runs {
            if run.status == RunStatus::Stopped
                && !matches!(run.stop_reason, None | Some(StopReason::Person))
                && !self.open_decisions.contains_key(&run.id)
                && self.can_control_run(&run.id)
            {
                targets.push(InboxTarget::Run(run.id.clone()));
            }
        }
        targets
    }

    /// Retain one return address across a review, its repeat and the resulting receipt.
    pub fn open_inbox(&mut self) {
        if self.inbox.return_to.is_none() {
            self.inbox.return_to = self.active_session().and_then(|s| {
                let tab = s.active_tab()?;
                (!matches!(
                    tab.kind,
                    TabKind::FactoryView {
                        section: FactorySection::Inbox
                    }
                ))
                .then(|| (s.session_id.clone(), tab.id.clone()))
            });
        }
        self.active_session_id = OVERVIEW_SESSION_ID.to_owned();
        self.active_session_mut()
            .open_or_focus_tab(crate::workspace::EditorTab::factory_view(
                FactorySection::Inbox,
            ));
        self.daemon_popover_open = false;
        self.inbox.notice = None;
    }

    pub fn return_from_inbox(&mut self) -> bool {
        let Some((session, tab)) = self.inbox.return_to.take() else {
            return false;
        };
        if !self
            .sessions
            .get_mut(&session)
            .is_some_and(|s| s.select_tab_by_id(&tab))
        {
            return false;
        }
        self.switch_session(&session);
        true
    }
}

/// Reading order is also the keyboard order. Deadlines break ties within a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Group {
    Intervention,
    Review,
    ReadOnly,
    Stopped,
    Progress,
    History,
}

pub(crate) struct Case<'a> {
    pub target: InboxTarget,
    pub run: &'a RunView,
    pub decision: Option<&'a DecisionSummaryView>,
    pub group: Group,
}

impl Case<'_> {
    pub(crate) fn priority_review(&self) -> bool {
        matches!(self.group, Group::Review | Group::ReadOnly)
            && self
                .decision
                .is_some_and(|d| !matches!(d.kind, DecisionKind::Failure | DecisionKind::Cap))
    }
}

impl DesktopStore {
    /// Keep one entry per decision, or one per run without a decision.
    pub(crate) fn inbox_cases(&self) -> Vec<Case<'_>> {
        let actions: std::collections::BTreeSet<_> = self.attention().into_iter().collect();
        let mut cases = Vec::new();
        for run in &self.runs {
            if let Some(decisions) = self
                .open_decisions
                .get(&run.id)
                .filter(|list| list.iter().any(|d| d.open))
            {
                for decision in decisions.iter().filter(|d| d.open) {
                    let target = InboxTarget::Decision(run.id.clone(), decision.id.clone());
                    let group = if !actions.contains(&target) {
                        Group::ReadOnly
                    } else if matches!(decision.kind, DecisionKind::Failure | DecisionKind::Cap) {
                        Group::Intervention
                    } else {
                        Group::Review
                    };
                    cases.push(Case {
                        target,
                        run,
                        decision: Some(decision),
                        group,
                    });
                }
            } else {
                let target = InboxTarget::Run(run.id.clone());
                let group = match run.status {
                    RunStatus::Stopped if actions.contains(&target) => Group::Intervention,
                    RunStatus::Stopped => Group::Stopped,
                    RunStatus::Finished | RunStatus::Closed => Group::History,
                    _ => Group::Progress,
                };
                cases.push(Case {
                    target,
                    run,
                    decision: None,
                    group,
                });
            }
        }
        cases.sort_by(|a, b| {
            a.group
                .cmp(&b.group)
                .then_with(|| match (a.decision, b.decision) {
                    (Some(a), Some(b)) => (a.expires_at.is_none(), a.expires_at, &a.id).cmp(&(
                        b.expires_at.is_none(),
                        b.expires_at,
                        &b.id,
                    )),
                    _ => a.decision.is_some().cmp(&b.decision.is_some()),
                })
        });
        cases
    }

    /// Navigation keeps every permitted decision, even for viewers with no badge.
    pub fn inbox_targets(&self) -> Vec<InboxTarget> {
        self.inbox_cases()
            .into_iter()
            .map(|case| case.target)
            .collect()
    }

    pub(crate) fn priority_review(&self) -> Option<InboxTarget> {
        self.inbox_cases()
            .into_iter()
            .find(Case::priority_review)
            .map(|case| case.target)
    }

    pub fn open_case(&mut self, target: &InboxTarget) {
        self.inbox.selection = Some(target.clone());
        if let InboxTarget::Decision(run, id) = target {
            if self
                .open_decisions
                .get(run)
                .is_some_and(|open| open.iter().any(|d| d.id == *id))
            {
                self.open_decision_tab(run, id);
                return;
            }
        }
        if let Some(run) = self.runs.iter().find(|r| r.id == *target.run()) {
            let tab = crate::workspace::EditorTab::session(run);
            self.switch_session(target.run().as_str());
            self.active_session_mut().open_or_focus_tab(tab);
        } else {
            self.open_inbox();
        }
    }
}

pub fn attempt_summary(failure: &yunta_protocol::views::NodeFailureView) -> String {
    let mut text = format!(
        "{} · {} failed on attempt {}",
        failure.node,
        failure.kind.as_str(),
        failure.visit
    );
    if let Some(code) = failure.exit_code {
        text.push_str(&format!(" · Exit {code}"));
    }
    text
}

pub fn stop_summary(reason: Option<&StopReason>) -> String {
    match reason {
        Some(StopReason::Person) => "Stopped by request".into(),
        Some(StopReason::ProviderLimit { .. }) => {
            "Provider limit reached. Wait for capacity before resuming.".into()
        }
        Some(StopReason::EngineFault { fault_id }) => {
            format!("Engine fault {fault_id}. Check the daemon before resuming.")
        }
        Some(StopReason::Cap { cap }) => {
            use yunta_domain::event::CapKind;
            let limit = match cap {
                CapKind::Tokens => "tokens",
                CapKind::SessionTokens => "session tokens",
                CapKind::WallTime => "elapsed time",
                CapKind::Visits => "node visits",
                CapKind::Memory => "memory",
                CapKind::Processes => "processes",
                CapKind::Disk => "disk space",
            };
            format!("Limit reached for {limit}. Review the allowance before resuming.")
        }
        None => "Stopped · Reason unavailable".into(),
    }
}

pub fn consequence(decision: &yunta_protocol::views::DecisionView, option: &str) -> Option<String> {
    use yunta_domain::event::DecisionKind;
    match (decision.kind,option) {
        (DecisionKind::Failure,"retry") => Some(format!("Retry runs “{}” on the same commit. To change the files, commit the fix and start another run.",decision.node)),
        (DecisionKind::Failure,"stop") => Some("Stop ends this attempt. The failed check stays in run history.".into()),
        (DecisionKind::Cap,"grant") => Some("Grant increases the run allowance. The run stays stopped until you resume it.".into()),
        (_, "repeat") => decision.menu.iter().find(|choice|choice.option.as_str()==option)?.to_node.as_ref().map(|node|format!("Repeat runs “{node}” again.")),
        _ => None
    }
}
