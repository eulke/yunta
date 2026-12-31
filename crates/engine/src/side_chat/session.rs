//! One question, one session, one turn: opened for the question and closed with its answer.
//!
//! The session is none of the run's. It has no tool server, no row among the run's sessions and
//! no turn in its log, so nothing the run does can wait for it. It ends when the turn does, when
//! the person stops it, when it reaches what their day allows, when the time for an answer is
//! over, or when the exchange is no longer open in the store. The last one is how a stop reaches
//! a session that runs in another daemon.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;
use yunta_domain::id::RunId;
use yunta_domain::launch::{CredentialSource, LaunchIssue};
use yunta_domain::model::ExactModel;
use yunta_domain::session_model::{RelayCause, SessionModel};
use yunta_domain::spend::Used;
use yunta_providers::launch::{derive_launch, write_launch_files, LaunchSite, RunToken};
use yunta_providers::port::{
    DefaultPolicyBroker, ModelReport, PolicyBroker, ProviderError, Session, SessionEnd,
    SessionEvent, SessionFailureCause, SessionSpec, StopReason, ToolDetails, ToolPhase, Turn,
    WhenFlagged,
};
use yunta_sandbox::env::{SecretRedactor, StreamingRedactor};
use yunta_sandbox::process::ProcessMark;

use super::answerer::{project_of, Answerer};
use super::brief::{shortened, Brief, DeskFile};
use super::exchange::{End, Failure};
use super::files::{file_named_by, Files};
use super::places::Places;
use super::prompt::ANSWERING;
use super::references::Answer;
use super::scratch::{BoxNeeds, Scratch, STEP};
use super::{Person, LOST_AFTER_MS};
use crate::engine::{Engine, GatewayTokenRequest};
use crate::exec_loop::confinement::{bind_provider_network, resolve_provider_secrets};
use crate::exec_loop::gateway::resolve_keeping_gateway_source;
use crate::exec_loop::session_policy::SessionPolicy;
use crate::model_views::{asked_model, UNSAID};
use crate::prices::Pricing;
use crate::quotas::Payer;
use crate::refusal::LaunchFailure;
use crate::tools::SessionGate;
use crate::turn_spend::TurnSpend;

/// 300 ms between two writes of a growing answer: it reads as typing, and a long one is a few
/// dozen writes.
const GROWS_EVERY: Duration = Duration::from_millis(300);

/// 1 s: a person who stops an answer from another daemon waits at most this for it to end.
const LOOKS_EVERY: Duration = Duration::from_secs(1);

/// 3 s for an interrupted turn to say what it cost, and as much again for its CLI to close.
const WINDS_DOWN: Duration = Duration::from_secs(3);

pub(super) struct Ask {
    pub(super) run: RunId,
    pub(super) answerer: Answerer,
    pub(super) brief: Brief,
    pub(super) message: String,
    /// The directories of this machine the page and the message were written without. The answer
    /// is too.
    pub(super) places: Places,
    /// The id Yunta's gateway counts this question under.
    pub(super) ledger: RunId,
    /// The most tokens its credential for Yunta's gateway may use: what the person's day has left.
    pub(super) tokens_left: Option<u64>,
    /// Whom the gateway names as the one who spends.
    pub(super) person: Person,
    pub(super) remote: bool,
    /// The turn is over by then, closed or not.
    pub(super) until: Instant,
}

pub(super) trait Listener: Send {
    /// Returns whether anybody still waits for the rest.
    fn hears(&mut self, said: &Answer, reading: Option<&str>) -> bool;

    /// Charges the question what it used so far. Returns why it may use no more.
    fn charges(&mut self, used: &Used) -> Option<Failure>;
}

pub(super) struct Told {
    /// `None` when whoever closed the exchange already wrote its end.
    pub(super) end: Option<End>,
    pub(super) said: Answer,
    /// What its CLI said it used. Nothing when it said nothing.
    pub(super) used: Used,
}

impl Told {
    pub(super) fn unsent(failure: Failure) -> Self {
        Self {
            end: Some(End::Failed(failure)),
            said: Answer::default(),
            used: Used::default(),
        }
    }

    /// Somebody closed the exchange before the question was sent.
    pub(super) fn closed() -> Self {
        Self {
            end: None,
            said: Answer::default(),
            used: Used::default(),
        }
    }
}

impl Engine {
    pub(super) async fn side_session(
        &self,
        ask: &Ask,
        stop: &mut tokio::sync::watch::Receiver<bool>,
        listener: &mut dyn Listener,
    ) -> Told {
        let open = tokio::time::timeout_at(ask.until, self.open_side_session(ask));
        let opened = tokio::select! {
            opened = open => opened,
            () = stopped(stop) => return Told::closed(),
        };
        let opened = match opened {
            Ok(Ok(opened)) => opened,
            Ok(Err(failure)) => return Told::unsent(failure),
            Err(_) => return Told::unsent(too_slow()),
        };
        let Opened {
            mut session,
            network,
            files,
            scratch,
            tree,
            redactor,
            author,
            payer,
        } = opened;
        let words = Words::new(ask, &scratch, tree, redactor, author);
        let bill = Bill {
            engine: self,
            pricing: self.pricing(),
            payer,
            turn: TurnSpend::default(),
        };
        let told = converse(ask, &mut session, words, bill, stop, listener).await;
        // best-effort: the CLI goes with its box, closed or killed.
        let _ = tokio::time::timeout(WINDS_DOWN, session.control.close()).await;
        network.close().await;
        drop(files);
        // best-effort: a directory that stays is removed when the next daemon starts to answer.
        let _ = tokio::task::spawn_blocking(move || drop(scratch)).await;
        told
    }

    async fn open_side_session(&self, ask: &Ask) -> Result<Opened, Failure> {
        let remote = ask.remote;
        let refused = |issue: LaunchIssue| {
            Failure::new(issue.message(remote), issue.fix_for_a_question(remote))
        };
        let broken = |what: &str| {
            Failure::new(
                format!("{what} could not be prepared."),
                "Ask it again. If it repeats, run `yunta doctor`.",
            )
        };
        let launch_failed = |failure: LaunchFailure| match failure {
            LaunchFailure::Refused(issue) => refused(issue),
            LaunchFailure::Engine(_) => broken("Its sandbox"),
        };
        let Answerer {
            agent_profile,
            config,
            policy,
            ..
        } = &ask.answerer;

        let denied_loopback_ports = self.all_denied_loopback_ports();
        let builtin_gateway = self.builtin_gateway();
        let request = self.side_request(
            &ask.answerer,
            &denied_loopback_ports,
            builtin_gateway.as_ref(),
            remote,
        );
        let (resolved, _) = resolve_keeping_gateway_source(&request)
            .await
            .map_err(|issues| {
                let first = issues.into_iter().next();
                first.map_or_else(|| broken("Its CLI"), |issue| refused(issue.into()))
            })?;
        let secrets = resolve_provider_secrets(config, self.host_paths(), &resolved.secrets)
            .map_err(|issue| refused(issue.into()))?;
        self.remember_redaction_secrets(secrets.values().cloned());

        let state = self
            .fold_run_state(&ask.run)
            .map_err(|_| broken("What it reads"))?;
        let token = (resolved.credential == CredentialSource::RunToken)
            .then(|| {
                self.mint_gateway_session_token(&GatewayTokenRequest {
                    run: &ask.ledger,
                    provider: &agent_profile.provider_id,
                    cli: agent_profile.declaration.builtin,
                    project: project_of(&state),
                    actor: ask.person.name(),
                    max_tokens: ask.tokens_left,
                    ttl_ms: LOST_AFTER_MS,
                })
            })
            .flatten()
            .map(|(_, header, token)| RunToken { header, token });

        let mut hidden = self.collect_redaction_secrets();
        hidden.extend(secrets.values().cloned());
        hidden.extend(token.iter().map(|token| token.token.clone()));

        let data_dir = self.data_dir().to_path_buf();
        let desk: Vec<DeskFile> = ask.brief.desk.clone();
        let scratch = tokio::task::spawn_blocking(move || Scratch::with(&data_dir, &desk))
            .await
            .map_err(|_| broken("Its directory"))?
            .map_err(|_| broken("Its directory"))?;
        let network = bind_provider_network(
            &scratch.session(),
            &resolved.network(),
            None,
            config,
            &[],
            false,
            policy.as_ref(),
        )
        .await
        .map_err(launch_failed)?;
        let proxy = network.proxy.as_ref().map(|proxy| proxy.endpoint().clone());
        hidden.extend(
            network
                .proxy
                .iter()
                .flat_map(|proxy| proxy.redaction_values()),
        );
        let patterns = policy
            .as_ref()
            .map_or_else(Vec::new, |policy| policy.redaction_patterns.clone());
        let redactor = SecretRedactor::with_patterns(hidden, &patterns);

        let tree = self.run_worktree_path(&ask.run);
        let process_mark = ProcessMark::new(
            self.data_dir(),
            &format!("{STEP}-{}", ask.ledger.short_id()),
        );
        let mut confinement = scratch
            .confine(
                self,
                &BoxNeeds {
                    config,
                    provider_env: &resolved.env,
                    secrets: &secrets,
                    process_mark: &process_mark,
                    proxy: proxy.as_ref(),
                    program: &resolved.binary,
                    run_tree: tree.as_deref(),
                },
            )
            .map_err(|_| broken("Its sandbox"))?;
        confinement
            .pinned_loopback
            .clone_from(&network.pinned_loopback);
        resolved
            .ca_bundle
            .stage(&scratch.session(), &mut confinement)
            .await
            .map_err(|issue| refused(issue.into()))?;
        let launch = derive_launch(
            &resolved,
            LaunchSite {
                confinement,
                conversation_dir: scratch.root(),
                run_token: token.as_ref(),
            },
        )
        .map_err(|issue| refused(issue.into()))?;
        let files = write_launch_files(&launch.files)
            .await
            .map_err(|_| broken("Its CLI"))?;
        let desk = scratch.desk();
        let gate = SessionGate::default();
        let files_to_read = Files::of(
            desk.clone(),
            &ask.brief.desk,
            tree.clone(),
            self.workspace().git().clone(),
            gate.clone(),
        );
        // The second barrier: it lets no edit and no command through, keeps the CLI's login from
        // the model that asks to read it, and asks nobody.
        let broker = DefaultPolicyBroker::new(desk.clone(), &[], Vec::new(), false)
            .with_reads_only_in(std::iter::once(desk.clone()).chain(tree.clone()));
        let asked = asked_model(
            &agent_profile.provider_id,
            agent_profile.declaration.builtin,
            agent_profile.model.as_deref().unwrap_or(UNSAID),
            self.name_of_asked_model(config, agent_profile).as_deref(),
            agent_profile.effort.clone(),
        );
        // Nobody comes next in a side chat, so its CLI chooses who goes on with a flagged
        // question, among the models the organization allows.
        let when_flagged = WhenFlagged::CliChooses;
        let offered = self.offered_models(config);
        let policy = Arc::new(SessionPolicy::new(
            Arc::new(broker),
            gate,
            asked.clone(),
            offered.of(&config.host, &agent_profile.provider_id),
            self.runtime_handle().active_policy,
            when_flagged,
        ));
        let payer = self.payer_of(&config.host, &resolved);
        let session = (self.provider_factory())(agent_profile.kind)
            .open(SessionSpec {
                when_flagged,
                process_mark,
                step_id: Some(STEP.to_string()),
                provider: resolved,
                launch,
                model: agent_profile.model.clone(),
                effort: agent_profile.effort.clone(),
                system_prompt: Some(ANSWERING.to_string()),
                tree: desk,
                session_dir: scratch.session(),
                mcp_socket: None,
                yunta_binary: None,
                skills: Vec::new(),
                reading_tools: files_to_read.tools(),
                resume_handle: None,
                already_counted: Vec::new(),
                policy: Arc::clone(&policy) as Arc<dyn PolicyBroker>,
                redactor: redactor.clone(),
            })
            .await
            .map_err(|err| match err {
                ProviderError::Unsupported(why) => {
                    Failure::new(why, "Update the CLI, then ask it again.")
                }
                err => cli_failed(&redactor.redact(&err.to_string()), remote),
            })?;
        Ok(Opened {
            session,
            network,
            files,
            scratch,
            tree,
            redactor,
            author: Author::asked(asked, policy),
            payer,
        })
    }
}

/// A session with everything that has to outlive it.
struct Opened {
    session: Session,
    network: crate::exec_loop::confinement::ProviderNetwork,
    files: yunta_providers::launch::PrivateFiles,
    scratch: Scratch,
    tree: Option<PathBuf>,
    redactor: SecretRedactor,
    author: Author,
    payer: Payer,
}

/// What the turn used so far, by what its CLI says.
struct Bill<'a> {
    engine: &'a Engine,
    pricing: Pricing,
    payer: Payer,
    turn: TurnSpend,
}

impl Bill<'_> {
    /// Adds what `event` says was used. `runs` is the model that writes.
    fn hears(&mut self, event: &SessionEvent, runs: Option<&str>) {
        self.payer.hears(self.engine, event);
        if let SessionEvent::Usage(request) = event {
            self.turn.hears(request.clone(), runs, &self.pricing);
        }
        if let SessionEvent::TurnEnded {
            usage: Some(usage), ..
        } = event
        {
            self.turn.ends(usage.clone(), runs, &self.pricing);
        }
    }

    fn used(&self) -> Used {
        self.turn.spent().used()
    }
}

/// The model that writes the answer.
struct Author {
    model: SessionModel,
    policy: Arc<SessionPolicy>,
}

impl Author {
    fn asked(asked: ExactModel, policy: Arc<SessionPolicy>) -> Self {
        Self {
            model: SessionModel::asked(asked),
            policy,
        }
    }

    /// The ID of the model that writes, for what its CLI counts and gives to no model.
    fn runs(&self) -> Option<&str> {
        let id = self.model.now().id.as_str();
        (id != UNSAID).then_some(id)
    }

    /// Takes what the CLI said of its model. Returns whether another one writes from here on, or
    /// why it may not.
    fn hears(&mut self, report: ModelReport) -> Result<bool, Failure> {
        let wrote = self.model.now().id.clone();
        let said = self.policy.said_of(self.model.own(), report);
        // What is written so far is not of a model that is turned down.
        if let Some(turned_down) = self.policy.turned_down() {
            return Err(Failure::new(turned_down.words, ANOTHER_MODEL));
        }
        self.model.hears(&said);
        Ok(self.model.now().id != wrote)
    }
}

async fn stopped(stop: &mut tokio::sync::watch::Receiver<bool>) {
    if stop.wait_for(|stop| *stop).await.is_err() {
        // Nobody is left who could.
        std::future::pending::<()>().await;
    }
}

async fn converse(
    ask: &Ask,
    session: &mut Session,
    mut words: Words<'_>,
    mut bill: Bill<'_>,
    stop: &mut tokio::sync::watch::Receiver<bool>,
    listener: &mut dyn Listener,
) -> Told {
    let control = Arc::clone(&session.control);
    let turn = Turn {
        id: "question".to_string(),
        prompt: ask.message.clone(),
    };
    match tokio::time::timeout_at(ask.until, control.send(turn)).await {
        Ok(Ok(())) => {}
        Ok(Err(ProviderError::NotSent(why))) => {
            return Told::unsent(cli_failed(&words.clean(&why), ask.remote));
        }
        Ok(Err(err)) => {
            return Told::unsent(cli_failed(&words.clean(&err.to_string()), ask.remote));
        }
        Err(_) => return Told::unsent(too_slow()),
    }

    let mut looked = Instant::now();
    let mut told = None;
    let mut has_no_room = false;
    // How the turn ends when nothing else says so: `None` for an exchange somebody else closed.
    let mut end: Option<End> = loop {
        let due = if words.fresh {
            GROWS_EVERY
        } else {
            LOOKS_EVERY
        };
        let event = tokio::select! {
            event = session.events.recv() => event,
            () = stopped(stop) => break None,
            () = tokio::time::sleep_until(looked + due) => {
                looked = Instant::now();
                if !listener.hears(&words.said(), words.reading.as_deref()) {
                    break None;
                }
                words.fresh = false;
                continue;
            }
            () = tokio::time::sleep_until(ask.until) => break Some(End::Failed(too_slow())),
        };
        if let Some(event) = &event {
            bill.hears(event, words.author.runs());
        }
        // What it used is of the model that wrote until here.
        if let Some(Err(failure)) = event.as_ref().map(|event| words.takes(event)) {
            break Some(End::Failed(failure));
        }
        match event {
            Some(SessionEvent::Usage(_)) => {
                if let Some(failure) = listener.charges(&bill.used()) {
                    has_no_room = true;
                    break Some(End::Failed(failure));
                }
            }
            Some(SessionEvent::TurnEnded {
                stop_reason,
                response_text,
                ..
            }) => {
                told = Some(response_text);
                break Some(match stop_reason {
                    StopReason::EndTurn => End::Answered,
                    StopReason::Interrupted => End::Failed(Failure::new(
                        "The CLI ended the answer before it was whole.",
                        "Ask it again.",
                    )),
                    StopReason::MaxTokens => End::Failed(too_much()),
                    StopReason::Failed(cause) => {
                        End::Failed(failed_with(&cause, &words, ask.remote))
                    }
                });
            }
            Some(SessionEvent::Ended(ended)) => {
                break Some(End::Failed(ended_early(&ended, &words, ask.remote)));
            }
            Some(_) => {}
            None => {
                break Some(End::Failed(ended_early(
                    &SessionEnd::Clean,
                    &words,
                    ask.remote,
                )))
            }
        }
    };
    if told.is_none() {
        let whole = winds_down(session, &mut bill, &mut words).await;
        // The last request of an answer is often the one that leaves the day with no room.
        if let Some(response) = whole.filter(|_| has_no_room) {
            told = Some(response);
            end = Some(End::Answered);
        }
    }
    let said = match (&end, told) {
        (Some(End::Answered), Some(response)) => words.whole(&response),
        (_, response) => words.cut(&response.unwrap_or_default()),
    };
    Told {
        end,
        said,
        used: bill.used(),
    }
}

/// Interrupts the turn, and hears what it used and said until then. Returns the text of a turn
/// that had ended by itself.
async fn winds_down(
    session: &mut Session,
    bill: &mut Bill<'_>,
    words: &mut Words<'_>,
) -> Option<String> {
    // best-effort: a CLI that does not take it is closed right after.
    let _ = tokio::time::timeout(WINDS_DOWN, session.control.interrupt()).await;
    let last_words = async {
        while let Some(event) = session.events.recv().await {
            bill.hears(&event, words.author.runs());
            words.takes(&event).ok()?;
            match event {
                SessionEvent::TurnEnded {
                    stop_reason: StopReason::EndTurn,
                    response_text,
                    ..
                } => return Some(response_text),
                SessionEvent::TurnEnded { .. } | SessionEvent::Ended(_) => return None,
                _ => {}
            }
        }
        None
    };
    // A turn that never says it is charged for what it said before.
    let ended = tokio::time::timeout(WINDS_DOWN, last_words).await;
    ended.ok().flatten()
}

/// What the CLI says, read as an answer. Words before its last look at a file tell what it is
/// about to do, not the answer, so they give their place to the words after it.
struct Words<'a> {
    ask: &'a Ask,
    /// What it says since its last look, with nothing secret in it.
    raw: String,
    /// What it had said before that look, for a CLI that answers and then looks at one file
    /// more.
    before: String,
    /// Another model spoke before the one that writes, so the text of the whole turn is not of one.
    follows_another: bool,
    secrets: StreamingRedactor,
    redactor: SecretRedactor,
    reading: Option<String>,
    /// Something changed since the listener last heard.
    fresh: bool,
    /// The run's own tree, and every directory the CLI could name.
    tree: Places,
    places: Places,
    author: Author,
}

impl<'a> Words<'a> {
    fn new(
        ask: &'a Ask,
        scratch: &Scratch,
        tree: Option<PathBuf>,
        redactor: SecretRedactor,
        author: Author,
    ) -> Self {
        let desk = scratch.desk();
        let places = ask.places.and([desk.as_path(), scratch.root()]);
        let tree = Places::of(tree.as_deref());
        Self {
            ask,
            raw: String::new(),
            before: String::new(),
            follows_another: false,
            secrets: redactor.streaming(),
            redactor,
            reading: None,
            fresh: true,
            tree,
            places,
            author,
        }
    }

    /// Takes what `event` says of the answer, or why its model may not write it.
    fn takes(&mut self, event: &SessionEvent) -> Result<(), Failure> {
        match event {
            SessionEvent::Voice { delta } => self.hears(delta),
            SessionEvent::Model { report, .. } => self.moves_to(report.clone())?,
            SessionEvent::ToolActivity {
                phase: ToolPhase::Started,
                details,
                ..
            } => self.reads(details),
            _ => {}
        }
        Ok(())
    }

    fn hears(&mut self, delta: &str) {
        let safe = self.secrets.push(delta);
        self.raw.push_str(&safe);
        self.reading = None;
        self.fresh = true;
    }

    /// The CLI says which model writes. An answer has one author, so another one begins it again.
    fn moves_to(&mut self, report: ModelReport) -> Result<(), Failure> {
        if self.author.hears(report)? {
            let held = self.secrets.finish();
            let said = [&self.before, &self.raw, &held];
            self.follows_another |= said.iter().any(|words| !words.trim().is_empty());
            self.raw.clear();
            self.before.clear();
            self.fresh = true;
        }
        Ok(())
    }

    fn reads(&mut self, details: &ToolDetails) {
        let held = self.secrets.finish();
        self.raw.push_str(&held);
        if !self.raw.trim().is_empty() {
            self.before = std::mem::take(&mut self.raw);
        }
        self.reading = Some(self.name_of(details));
        self.fresh = true;
    }

    fn said(&self) -> Answer {
        let settled = self.places.settled(&self.raw);
        self.signed(Answer::so_far(
            &self.places.left_out(settled),
            &self.ask.brief.references,
        ))
    }

    fn signed(&self, answer: Answer) -> Answer {
        let model = &self.author.model;
        Answer {
            model_name: Some(model.own().name.clone()),
            by: model.stand_in_view(),
            ..answer
        }
    }

    /// The answer the CLI ended by itself. `response` is the whole turn as it tells it, for one
    /// that said nothing while it worked.
    fn whole(mut self, response: &str) -> Answer {
        let held = self.secrets.finish();
        self.raw.push_str(&held);
        self.falls_back_on(response);
        self.signed(Answer::whole(
            &self.places.left_out(&self.raw),
            &self.ask.brief.references,
        ))
    }

    /// The answer as far as it got. Its end may be half a secret, half a directory or half a
    /// marker, so whatever could be one is left out.
    fn cut(mut self, response: &str) -> Answer {
        self.falls_back_on(response);
        self.said()
    }

    fn falls_back_on(&mut self, response: &str) {
        if self.raw.trim().is_empty() {
            self.raw = if self.follows_another || response.trim().is_empty() {
                std::mem::take(&mut self.before)
            } else {
                self.redactor.redact(response)
            };
        }
    }

    fn clean(&self, text: &str) -> String {
        self.redactor.redact(&self.places.left_out(text))
    }

    fn name_of(&self, details: &ToolDetails) -> String {
        let asked = [&details.command, &details.arguments]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" ");
        if let Some(file) = self
            .ask
            .brief
            .desk
            .iter()
            .find(|file| asked.contains(&file.name))
        {
            return file.called.clone();
        }
        self.tree
            .first_in(&asked)
            .map(str::to_string)
            .or_else(|| file_named_by(details.arguments.as_deref()?))
            .unwrap_or_else(|| "the code".to_string())
    }
}

fn too_slow() -> Failure {
    Failure::new(
        "It took longer than an answer may take.",
        "Ask it again, or ask about one part of it.",
    )
}

fn too_much() -> Failure {
    Failure::new(
        "It read more than one question may cost.",
        "Ask about one part of it.",
    )
}

/// What to do when no model may answer a question, though the agent profile of the side chat works: the
/// next question can go well, and another model can take this one.
const ANOTHER_MODEL: &str =
    "Ask it another way, or name an agent profile on another model in `side_chat.agent_profile`.";

/// The CLI had no other model to answer with.
fn flagged() -> Failure {
    Failure::new(
        format!("The model that answers {}.", RelayCause::Flagged.words()),
        ANOTHER_MODEL,
    )
}

/// 300 characters hold the error of a CLI. What it prints around it, help included, is for the
/// probe that the fix names.
const OWN_WORDS: usize = 300;

/// `why` holds the CLI's own words, which name accounts and hosts of the daemon's machine.
fn cli_failed(why: &str, remote: bool) -> Failure {
    let why = shortened(why, OWN_WORDS);
    let reason = if remote || why.is_empty() {
        "The CLI that answers failed.".to_string()
    } else {
        format!("The CLI that answers failed: {why}")
    };
    Failure::new(
        reason,
        "Ask it again. If it repeats, probe the provider with `yunta provider probe`.",
    )
}

fn ended_early(end: &SessionEnd, words: &Words<'_>, remote: bool) -> Failure {
    match end {
        SessionEnd::Clean => cli_failed("it closed before it answered", remote),
        SessionEnd::Failed(cause) => failed_with(cause, words, remote),
    }
}

fn failed_with(cause: &SessionFailureCause, words: &Words<'_>, remote: bool) -> Failure {
    let why = match cause {
        SessionFailureCause::CapExceeded(_) => return too_slow(),
        SessionFailureCause::FlaggedRequest { .. } => return flagged(),
        SessionFailureCause::Died { stderr_tail, .. } => {
            format!("it exited before it answered. {stderr_tail}")
        }
        SessionFailureCause::Silent => "it went silent".to_string(),
        said => said.message().to_string(),
    };
    cli_failed(&words.clean(&why), remote)
}
