//! [`RunCtx`] — everything node execution borrows once, and the small
//! helpers (`emit`, `load_events`, `export_events_jsonl`, `engine_finding`)
//! that give every event its timestamp from the one injected clock and its
//! seq from storage.

mod observers;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use yunta_core::events::{
    ConfinementRecord, Escalation, EventPayload, Finding, FindingCause, FindingEvent,
    FindingPostedPayload, FindingSays, FindingSeverity, HumanChoice, StoredEvent,
};
use yunta_core::fence::Coverage;
use yunta_core::port::{Forge, HumanInteraction, ProviderRuntime, RunObserver};
use yunta_core::protected::Protected;
use yunta_core::{AdapterId, Clock, FindingId, IdSource, Location, Manifest, NodeId, RunId, Seq};
use yunta_storage::AsyncStorage;

use crate::run_log::RunLog;
use crate::run_log::RunView;
use crate::task_cycle::Memo;

use super::RunError;

/// Everything node execution needs, borrowed once. Also owns the small
/// emit helper so every event gets its timestamp from the same injected
/// clock and its seq from storage.
pub(crate) struct RunCtx<'a> {
    pub run_id: &'a RunId,
    pub manifest: &'a Manifest,
    pub run_dir: &'a Path,
    pub worktree: &'a Path,
    pub adapters: &'a HashMap<AdapterId, Arc<dyn ProviderRuntime>>,
    pub storage: &'a AsyncStorage,
    pub clock: Arc<dyn Clock>,
    pub ids: &'a dyn IdSource,
    /// Criteria memoization — one cache per `execute_run` call, seeded
    /// at a wake with what the log says earlier invocations answered.
    pub memo: Arc<Memo>,
    /// The checkouts the run's units work in, reused from one unit to
    /// the next.
    pub pool: Arc<crate::worktree::CheckoutPool>,
    /// The one surface every escalation goes through:
    /// exhausted reroutes and scope-expansion `ask` alike — on the ctx
    /// so the deep execution paths (loop_exec) reach it without threading
    /// one more parameter through every layer.
    pub human_interaction: &'a dyn HumanInteraction,
    /// A human's `continue` past the token cap, held for
    /// this invocation only — in memory, never derived from the log, so
    /// every resume asks again before spending new money. Atomic because
    /// concurrent batch members read it while the scheduler loop writes.
    pub budget_lifted: Arc<std::sync::atomic::AtomicBool>,
    /// `run.dir/scratch/engine.json`, so a separate process can
    /// find this run's live process tree. `None` when the file could not
    /// be written — the run proceeds, degraded loudly (an external
    /// cancellation loses its map to this run's processes; internal
    /// paths never needed it).
    pub process_registry: Option<Arc<crate::process_registry::ProcessRegistry>>,
    /// The invocation's root cancellation (Ctrl-C, `yunta
    /// cancel`). Execution paths consult it to tell a user cancellation
    /// (leave the node orphaned — resume re-treats it per
    /// `on_interrupt`) apart from a `join: any` sibling race
    /// (record the loss as failed so the group can close).
    pub root_cancel: CancellationToken,
    /// The rail hook this invocation was given, handed to every
    /// session the run opens.
    pub rail_command: Option<yunta_core::rail::RailCommand>,
    /// The forge this invocation was given — on the ctx so a
    /// `kind: workflow` node can hand it down to its child run (whose
    /// own gates are as real as the parent's).
    pub forge: Option<&'a dyn Forge>,
    /// How many `kind: workflow` levels above this run (0 = the
    /// root invocation) — compared against
    /// `limits.max_workflow_depth` before a child is born.
    pub depth: u32,
    /// The per-run MCP host every session listener of this run
    /// shares — it holds its own handle on the log, since listeners
    /// outlive any borrow of ours.
    pub run_tools_host: Arc<crate::run_tools::RunToolsHost>,
    /// The ambient environment this run executes in, injected by the
    /// caller: the user state root the user knowledge layer resolves
    /// against, and the variables a caller layers onto every subprocess.
    pub ambient: Option<&'a yunta_core::Env>,
    /// Every variable layered onto a subprocess of this run: the
    /// ambient ones, then each shared directory under its variable.
    pub(crate) subprocess_vars: Arc<[(String, String)]>,
    /// Where a declared secret's value comes from. A run declaring none
    /// holds a source that binds nothing.
    pub secrets: Arc<dyn yunta_core::SecretSource>,
    /// What those secrets' values are, for taking them back out of
    /// every event this run appends.
    pub redactor: yunta_core::Redactor,
    /// The invocation's display surface, fed by every append this
    /// context makes as the event lands — on the ctx so a `kind:
    /// workflow` node hands the same one down to its child run, whose
    /// frames then carry the child's own `run_id`. Owned rather than
    /// borrowed: the run-tools host keeps a clone of it and outlives
    /// every borrow of ours.
    pub observer: Option<Arc<dyn RunObserver>>,
    /// What this run's sessions said lately, held for whoever listens. One
    /// for the invocation, shared by every context of the run.
    pub(crate) voices: Arc<crate::said::Voices>,
    /// The checkout this node was given of its own, and the tree its
    /// work lands in once that work passes its audit. `None` for a node
    /// working in the run's own tree, whose work is committed there when
    /// it closes.
    pub(crate) unit: Option<NodeUnit<'a>>,
    /// Held while one unit replays its work onto the run's tree and
    /// moves that tree onto it.
    ///
    /// The replay reads where the tree stands and the move asserts it
    /// has not moved since, so the two are one step. Two units landing
    /// at once would each replay onto what the other is about to
    /// replace, and the second move would be a merge — the one thing it
    /// refuses. Landing is therefore serial, in whatever order the units
    /// finish, exactly as a loop's own integration already is.
    pub(crate) landing: Arc<tokio::sync::Mutex<()>>,
    /// The last reading of the run's clock, shared by every append this
    /// invocation makes, so a suspension of the host is recorded once,
    /// before whatever comes after it.
    pub(crate) awake: Arc<crate::wakefulness::Wakefulness>,
    /// What no session of this run may write, as the last wake or spec
    /// acceptance read it. One cell for every context of the run, so each
    /// reads the set the latest read stored.
    pub(crate) protected: Arc<std::sync::RwLock<Arc<Protected>>>,
}

/// A node's own checkout, and the tree its work lands in.
#[derive(Clone, Copy)]
pub(crate) struct NodeUnit<'a> {
    pub(crate) unit: &'a crate::worktree::Unit,
    pub(crate) into: &'a Path,
    /// Whether `into` is the run's own tree rather than a checkout a
    /// group opened.
    pub(crate) into_the_runs_tree: bool,
    /// The session this node's attempt picks back up in the unit, with
    /// the answer it is told; `None` for an attempt that opens fresh.
    pub(crate) continues: Option<&'a crate::task_cycle::Continuing>,
}

impl<'a> RunCtx<'a> {
    /// This same run, as a node working in `unit` sees it.
    ///
    /// Everything a run holds once — its log, its budget, its process
    /// registry, its criteria cache — is shared with the context it came
    /// from, not copied: a unit is a tree of its own and nothing else.
    /// What changes is the checkout every command, session, hook and
    /// audit of that node reaches, which is the whole of what working in
    /// a unit means; the tree this context points at now becomes the one
    /// the unit lands in.
    ///
    /// `continues` is the session an attempt picks back up in the unit
    /// that session saw, when it does.
    pub(crate) fn in_unit<'b>(
        &'b self,
        unit: &'b crate::worktree::Unit,
        continues: Option<&'b crate::task_cycle::Continuing>,
    ) -> RunCtx<'b>
    where
        'a: 'b,
    {
        RunCtx {
            run_id: self.run_id,
            manifest: self.manifest,
            run_dir: self.run_dir,
            worktree: &unit.worktree,
            adapters: self.adapters,
            storage: self.storage,
            clock: self.clock.clone(),
            ids: self.ids,
            memo: self.memo.clone(),
            pool: self.pool.clone(),
            human_interaction: self.human_interaction,
            budget_lifted: self.budget_lifted.clone(),
            process_registry: self.process_registry.clone(),
            root_cancel: self.root_cancel.clone(),
            rail_command: self.rail_command.clone(),
            forge: self.forge,
            depth: self.depth,
            run_tools_host: self.run_tools_host.clone(),
            ambient: self.ambient,
            subprocess_vars: self.subprocess_vars.clone(),
            secrets: self.secrets.clone(),
            redactor: self.redactor.clone(),
            observer: self.observer.clone(),
            voices: self.voices.clone(),
            landing: self.landing.clone(),
            awake: self.awake.clone(),
            protected: self.protected.clone(),
            unit: Some(NodeUnit {
                unit,
                into: self.worktree,
                into_the_runs_tree: self.unit.is_none(),
                continues,
            }),
        }
    }

    /// This same run once it moved into `checkout`: what the invocation
    /// holds — its log, its budget, its process tree, what it answered —
    /// carries over, and the run works there, reaching its pool from
    /// there.
    pub(crate) fn moved_to<'b>(&'b self, checkout: &'b Path) -> RunCtx<'b>
    where
        'a: 'b,
    {
        let pool = self.pool.reached_from(checkout);
        let host = self.run_tools_host.moved_to(checkout, pool.clone());
        RunCtx {
            run_id: self.run_id,
            manifest: self.manifest,
            run_dir: self.run_dir,
            worktree: checkout,
            adapters: self.adapters,
            storage: self.storage,
            clock: self.clock.clone(),
            ids: self.ids,
            memo: self.memo.clone(),
            pool,
            human_interaction: self.human_interaction,
            budget_lifted: self.budget_lifted.clone(),
            process_registry: self.process_registry.clone(),
            root_cancel: self.root_cancel.clone(),
            rail_command: self.rail_command.clone(),
            forge: self.forge,
            depth: self.depth,
            run_tools_host: Arc::new(host),
            ambient: self.ambient,
            subprocess_vars: self.subprocess_vars.clone(),
            secrets: self.secrets.clone(),
            redactor: self.redactor.clone(),
            observer: self.observer.clone(),
            voices: self.voices.clone(),
            landing: self.landing.clone(),
            awake: self.awake.clone(),
            protected: self.protected.clone(),
            unit: None,
        }
    }

    /// Where a program this run starts by its name is found: its ambient
    /// `PATH`, the one a session's CLI inherits. Empty in a harness with no
    /// ambient environment.
    pub(crate) fn search_path(&self) -> &yunta_core::process::SearchPath {
        self.ambient
            .map_or(&crate::process::UNSUPPLIED, |env| &env.path)
    }

    /// The supervision every subprocess of this run gets: its registry,
    /// and `cancel` — a node's own token, or the run's root token.
    pub(crate) fn supervision<'s>(
        &'s self,
        cancel: &'s CancellationToken,
    ) -> crate::process::Supervision<'s> {
        crate::process::Supervision {
            registry: self.process_registry.as_deref(),
            cancel,
            env: &self.subprocess_vars,
            path: self.search_path(),
            clock: self.clock.as_ref(),
        }
    }

    /// The supervision for a subprocess the run owns but no single node
    /// does — a worktree it prepares, a commit it makes at the end. The
    /// run's own token governs it, so Ctrl-C reaches it like anything
    /// else the run started.
    pub(crate) fn root_supervision(&self) -> crate::process::Supervision<'_> {
        self.supervision(&self.root_cancel)
    }

    /// This run's log: its storage handle, its identity, its clock and
    /// the invocation's observer, for the sites that append through
    /// [`RunLog`] rather than through [`RunCtx::emit`].
    ///
    /// Every append this run makes reaches the observer because every
    /// append goes through here — which is what lets a site that records
    /// something hand over a payload and nothing else, and still feed a
    /// live view.
    pub(crate) fn log(&self) -> RunLog<'_> {
        RunLog::new(
            self.storage,
            self.run_id,
            self.clock.as_ref(),
            &self.redactor,
        )
        .observed_by(self.observer.as_deref())
        .awake(Some(&self.awake))
    }

    /// Appends one event and returns the seq storage assigned to it.
    pub(crate) async fn emit(
        &self,
        node_id: Option<&NodeId>,
        payload: EventPayload,
    ) -> Result<Seq, RunError> {
        Ok(self.log().record(node_id, payload).await?)
    }

    /// Records `question` and the `choice` that answered it as one commit,
    /// and returns the answer's seq ([`RunLog::record_decided`]).
    pub(crate) async fn emit_decided(
        &self,
        node_id: Option<&NodeId>,
        question: Escalation,
        choice: HumanChoice,
    ) -> Result<Seq, RunError> {
        Ok(self.log().record_decided(node_id, question, choice).await?)
    }

    /// This run's whole log, read through [`RunLog`] like every other
    /// read of it.
    pub(crate) async fn load_events(&self) -> Result<Vec<StoredEvent>, RunError> {
        Ok(self.log().events().await?)
    }

    /// The run's log read and its state derived, together — the pairing
    /// every site that needs the current state goes through, so the load
    /// and the replay live in one place rather than at each call.
    pub(crate) async fn run_view(&self) -> Result<RunView, RunError> {
        Ok(RunView::of(self.load_events().await?))
    }

    /// Exports the run's whole log to `run.dir/events.jsonl` — called
    /// at every terminal close (`Finish` and `Pause`; see this module's
    /// own doc comment on the trigger decision). Re-exports
    /// in full each time, regenerated from the log — a run that pauses,
    /// resumes, and later finishes just gets the file rewritten with the
    /// fuller log, never appended to.
    pub(crate) async fn export_events_jsonl(&self) -> Result<(), RunError> {
        self.export(&self.load_events().await?)
    }

    /// Writes `events`, the run's whole log as just read, to
    /// `run.dir/events.jsonl`.
    pub(crate) fn export(&self, events: &[StoredEvent]) -> Result<(), RunError> {
        // blocking: `write_jsonl` replaces the whole file on this thread;
        // `tokio::fs` would run the same write and rename on a pool thread.
        Ok(crate::events_export::write_jsonl(self.run_dir, events)?)
    }

    /// Records an engine-authored degradation as a `finding_posted`:
    /// something the engine itself could not do (a git step, a cleanup,
    /// its own bookkeeping file), on the run's log in the same
    /// vocabulary an agent's findings use — never a `tracing` warning
    /// that leaves the log silent. `node` is the node it concerns, or
    /// `None` for a run-level degradation. The finding keeps what the
    /// engine found as data; its words are written where it is read.
    pub(crate) async fn engine_finding(
        &self,
        node: Option<&NodeId>,
        id: &str,
        severity: FindingSeverity,
        location: Location,
        cause: FindingCause,
    ) -> Result<(), RunError> {
        self.emit(
            node,
            EventPayload::Findings(FindingEvent::Posted(FindingPostedPayload {
                finding: Finding {
                    id: FindingId::try_from(id.to_string())?,
                    severity,
                    says: FindingSays::Found { cause },
                    location,
                    proposed_criterion: None,
                },
            })),
        )
        .await?;
        Ok(())
    }

    /// The coverage and the confinement record of the node's last session,
    /// as the log holds them: what a post-check diff is read against.
    pub(crate) async fn last_fence(
        &self,
        node: &NodeId,
    ) -> Result<(Option<Coverage>, Option<ConfinementRecord>), RunError> {
        let view = self.run_view().await?;
        let last = view.state.nodes.get(node).and_then(|n| n.sessions.last());
        Ok((
            last.and_then(|session| session.fence.clone()),
            last.and_then(|session| session.confinement.clone()),
        ))
    }

    /// The adapter this node's runner resolved to; `None` before it
    /// resolved one.
    pub(crate) async fn resolved_adapter(
        &self,
        node: &NodeId,
    ) -> Result<Option<AdapterId>, RunError> {
        Ok(self
            .run_view()
            .await?
            .state
            .nodes
            .get(node)
            .and_then(|record| record.runner.as_ref())
            .map(|resolved| resolved.chosen.adapter.clone()))
    }

    /// Records a write the fence should have stopped, filed against the
    /// adapter the node resolved to. A breach is the adapter's to answer
    /// for, so it is filed beside the failure the violation causes, never
    /// instead of it. A node that resolved no adapter files nothing.
    pub(crate) async fn record_breach(
        &self,
        node: &NodeId,
        breach: &crate::scope::Breach,
    ) -> Result<(), RunError> {
        let Some(adapter) = self.resolved_adapter(node).await? else {
            return Ok(());
        };
        self.engine_finding(
            Some(node),
            crate::scope::Breach::ID,
            FindingSeverity::Major,
            breach.location(),
            breach.cause(&adapter),
        )
        .await
    }

    /// The opaque `adapter_settings` the config declares for `adapter`
    /// — passed through to the request untouched.
    pub(crate) fn adapter_settings(
        &self,
        adapter: &AdapterId,
    ) -> serde_json::Map<String, serde_json::Value> {
        self.manifest
            .config
            .adapters
            .as_ref()
            .and_then(|adapters| adapters.get(adapter))
            .and_then(|settings| settings.adapter_settings.clone())
            .unwrap_or_default()
    }

    /// Records `runs` as the log keeps them, what each printed kept with
    /// the run's objects.
    pub(crate) async fn recorded(
        &self,
        runs: &[crate::task_cycle::CriterionRun],
    ) -> std::io::Result<Vec<yunta_core::events::CriterionResult>> {
        crate::task_cycle::recorded(runs, self).await
    }
}
