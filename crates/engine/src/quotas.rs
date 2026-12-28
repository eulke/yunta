//! What is left of the plan a person has with each provider, as its CLI last said it, and who
//! pays for the turns of a session.
//!
//! Every session says something of its plan while it works ([`Payer::hears`]). A CLI is also
//! asked, without a turn, when a view that shows plans opens and what is kept is old
//! ([`Engine::provider_quotas`], [`Engine::ask_for_quotas_of`]). Nothing that starts a run waits
//! for either: it reads what is kept ([`Engine::low_quotas`]) and warns.
//!
//! A plan is an account's, whatever a session loads, so what is kept belongs to a launch without
//! its `loads:` and the sessions of a step that loads something else feed it too. A session can
//! name some windows and leave the others out, so what it says never counts as a whole reading:
//! only an answer to the question does, and its age is what asks again. A window that started
//! again since it was read says nothing, and nobody reads it.
//!
//! Who pays is known by the key first. A launch that brings one, or goes through a gateway, is on
//! that key whatever windows its CLI names; Codex names the ones of a login beside it. A CLI that
//! signs in by itself can be on a key too: Claude Code and Codex say so in the session, and
//! nobody knows for the others.

use std::collections::BTreeMap;
use std::sync::Arc;

use futures_util::FutureExt as _;
use serde::{Deserialize, Serialize};
use yunta_domain::config::{provider_name, Config, HostConfig};
use yunta_domain::id::Timestamp;
use yunta_domain::quota::{QuotaReading, QuotaWindow};
use yunta_domain::spend::Billing;
use yunta_protocol::methods::Refresh;
use yunta_protocol::usage::{LowQuotaView, ProviderQuotaView, ProviderQuotasView};
use yunta_protocol::views::ExecutionPlan;
use yunta_providers::launch::{BuiltinGateway, ResolvedProvider};
use yunta_providers::port::SessionEvent;
use yunta_providers::quota::{read_quota, NoAnswer, SignIn, QUOTA_TIMEOUT};

use crate::cli_answers::{
    is_within, launch_key, Answer, Answers, LaunchKey, NoLaunch, Reader, FRESH_MS,
};
use crate::engine::{provider_bindings, Engine, ProviderBinding};

/// What is kept of one plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct KeptPlan {
    windows: Vec<QuotaWindow>,
    /// When its CLI last said something of it.
    read_at: Timestamp,
    /// When it last named every window. Absent while only sessions spoke of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    whole_at: Option<Timestamp>,
}

impl Answer for KeptPlan {
    const FILE: &'static str = "plan-quotas.json";

    fn answered_at(&self) -> Timestamp {
        self.read_at
    }
}

impl KeptPlan {
    /// What is known at `now`, when `reading` is said after what `before` has.
    fn after(before: Option<Self>, reading: QuotaReading, now: Timestamp) -> Self {
        let whole_at = if reading.complete {
            Some(now)
        } else {
            before.as_ref().and_then(|before| before.whole_at)
        };
        let known = QuotaReading {
            windows: before.map_or_else(Vec::new, |before| before.windows),
            complete: true,
        };
        let mut windows = known.then(reading).windows;
        windows.retain(|window| window.holds_at(now));
        Self {
            windows,
            read_at: now,
            whole_at,
        }
    }

    fn windows_at(self, now: Timestamp) -> Vec<QuotaWindow> {
        let holding = self.windows.into_iter();
        holding.filter(|window| window.holds_at(now)).collect()
    }

    /// Whether its CLI named every window a moment ago and none has started again since.
    fn is_fresh(&self, now: Timestamp) -> bool {
        (self.whole_at).is_some_and(|whole_at| is_within(now, whole_at, FRESH_MS))
            && self.windows.iter().all(|window| window.holds_at(now))
    }
}

/// What is kept of each plan, shared by the engines of a daemon.
pub(crate) type Quotas = Answers<KeptPlan, NoAnswer>;

/// Why there is no newer reading, for whoever reads the plan of `provider`, and whether they see
/// the `last` one. A remote reader learns what happened and nothing in the words of this machine,
/// which can name its paths.
fn unread(why: &NoAnswer, provider: &str, last: &[QuotaWindow], is_remote: bool) -> String {
    let why = match why {
        NoAnswer::TooSlow => format!("{provider} did not answer in time."),
        NoAnswer::Failed(_) if is_remote => format!(
            "{provider} did not say what is left of the plan on the machine that runs Yunta."
        ),
        NoAnswer::Failed(why) => format!(
            "{provider} did not say what is left of the plan: {}.",
            why.trim_end_matches('.')
        ),
    };
    if last.is_empty() {
        return why;
    }
    format!("{why} This is its last answer.")
}

/// Whose plan or key pays for the turns of one session.
#[derive(Debug, Clone)]
pub(crate) struct Payer {
    /// Where what its CLI says of the plan is kept. `None` for a provider the configuration does
    /// not have.
    plan: Option<LaunchKey>,
    sign_in: SignIn,
    has_named_a_window: bool,
}

impl Payer {
    /// Takes what its CLI says of who pays, and keeps what it says of the plan for everyone.
    pub(crate) fn hears(&mut self, engine: &Engine, event: &SessionEvent) {
        match event {
            SessionEvent::PaysWithAKey => self.sign_in = SignIn::Key,
            // The windows of a plan that pays for nothing here.
            SessionEvent::Quota(_) if self.sign_in == SignIn::Key => {}
            SessionEvent::Quota(reading) => {
                self.has_named_a_window |= !reading.windows.is_empty();
                if let Some(plan) = &self.plan {
                    engine.hears_of_a_plan(plan, reading);
                }
            }
            SessionEvent::Voice { .. }
            | SessionEvent::ToolActivity { .. }
            | SessionEvent::Permission { .. }
            | SessionEvent::Usage(_)
            | SessionEvent::Notice { .. }
            | SessionEvent::CapabilityDegraded(_)
            | SessionEvent::Model { .. }
            | SessionEvent::TurnEnded { .. }
            | SessionEvent::Ended(_) => {}
        }
    }

    /// Who its turns are billed to. `None` when nobody knows.
    pub(crate) fn billing(&self, engine: &Engine) -> Option<Billing> {
        let plan = self.plan.as_ref();
        let is_kept = || plan.is_some_and(|plan| engine.names_a_window(plan));
        self.sign_in.billing(self.has_named_a_window || is_kept())
    }
}

/// The plan of `binding`, whatever its sessions load.
fn plan_of(
    host: &HostConfig,
    binding: &ProviderBinding<'_>,
    gateway: Option<&BuiltinGateway>,
) -> LaunchKey {
    launch_key(host, binding, gateway, None)
}

fn sign_in_of(binding: &ProviderBinding<'_>, gateway: Option<&BuiltinGateway>) -> SignIn {
    let none = BTreeMap::new();
    let secrets = binding.profile.map_or(&none, |profile| &profile.secrets);
    let through_its_own = (binding.profile).is_some_and(|profile| profile.gateway.is_some());
    let through_yunta = gateway.is_some_and(|gateway| gateway.serves(binding.cli));
    SignIn::of(binding.cli, secrets, through_its_own || through_yunta)
}

impl From<NoLaunch> for NoAnswer {
    fn from(why: NoLaunch) -> Self {
        match why {
            NoLaunch::GatewayOfRuns => Self::Failed("its gateway serves only runs".to_owned()),
            NoLaunch::Failed(why) => Self::Failed(why),
        }
    }
}

impl Engine {
    /// What is left of each plan. `refresh` says which CLIs are asked first; they are asked at
    /// once, and the answer waits for the slowest. A remote caller makes nobody ask: the plans
    /// are of whoever this machine belongs to.
    pub async fn provider_quotas(&self, refresh: Refresh, is_remote: bool) -> ProviderQuotasView {
        let Ok((config, reader)) = self.config_to_ask_with(is_remote) else {
            // No CLI starts with part of a configuration, and a person still has their plans.
            return self.kept_quotas(&HostConfig::default(), is_remote);
        };
        let asked = provider_bindings(&config.host).map(|binding| async {
            let binding = binding;
            (self.bring_quota_up_to_date(&config, &reader, &binding, refresh)).await;
        });
        futures_util::future::join_all(asked).await;
        self.kept_quotas(&config.host, is_remote)
    }

    /// Asks the CLIs whose models `plan` starts with what is left of their plans, when what is
    /// kept is old. For whoever shows `plan` to a person of this machine, who does not wait for
    /// it.
    pub async fn ask_for_quotas_of(&self, plan: &ExecutionPlan) {
        let Ok((config, reader)) = self.config_to_ask_with(false) else {
            return;
        };
        let used = plan.starts_with();
        let asked = provider_bindings(&config.host)
            .filter(|binding| used.iter().any(|(provider, _)| **provider == binding.id))
            .map(|binding| async {
                let binding = binding;
                let when_old = Refresh::WhenOld;
                (self.bring_quota_up_to_date(&config, &reader, &binding, when_old)).await;
            });
        futures_util::future::join_all(asked).await;
    }

    /// The windows that are nearly used and limit a model `plan` starts with under `host`, by
    /// what is kept.
    pub(crate) fn low_quotas(&self, plan: &ExecutionPlan, host: &HostConfig) -> Vec<LowQuotaView> {
        LowQuotaView::of_plan(plan, &self.kept_quotas(host, false), self.now())
    }

    /// Who pays for a session that launches as `launch` under `host`.
    pub(crate) fn payer_of(&self, host: &HostConfig, launch: &ResolvedProvider) -> Payer {
        let gateway = self.builtin_gateway();
        let binding = provider_bindings(host).find(|binding| binding.id == launch.provider);
        let cli = launch.declaration.builtin;
        Payer {
            plan: binding.map(|binding| plan_of(host, &binding, gateway.as_ref())),
            sign_in: SignIn::of(cli, &launch.secrets, launch.gateway.is_some()),
            has_named_a_window: false,
        }
    }

    fn names_a_window(&self, plan: &LaunchKey) -> bool {
        let kept = self.quotas.answer(plan);
        kept.is_some_and(|kept| !kept.windows_at(self.now()).is_empty())
    }

    /// Keeps what a session says of `plan`. The file is written when a window moved: a session
    /// repeats itself at every request.
    fn hears_of_a_plan(&self, plan: &LaunchKey, reading: &QuotaReading) {
        let now = self.now();
        let mut has_moved = false;
        self.quotas.change(plan, |before| {
            let windows = before.as_ref().map(|before| before.windows.clone());
            let after = KeptPlan::after(before, reading.clone(), now);
            has_moved = windows.as_ref() != Some(&after.windows);
            after
        });
        if has_moved {
            self.quotas.write();
        }
    }

    fn kept_quotas(&self, host: &HostConfig, is_remote: bool) -> ProviderQuotasView {
        let (gateway, now) = (self.builtin_gateway(), self.now());
        let providers = provider_bindings(host).map(|binding| {
            let sign_in = sign_in_of(&binding, gateway.as_ref());
            let provider_name = provider_name(&binding.id, binding.cli);
            let plan = plan_of(host, &binding, gateway.as_ref());
            let plan = (sign_in != SignIn::Key).then_some(plan);
            let failure = plan.as_ref().and_then(|plan| self.quotas.failure(plan));
            let kept = plan.and_then(|plan| self.quotas.answer(&plan));
            let read_at = kept.as_ref().map(|kept| kept.read_at);
            let windows = kept.map_or_else(Vec::new, |kept| kept.windows_at(now));
            ProviderQuotaView {
                note: failure.map(|why| unread(&why, &provider_name, &windows, is_remote)),
                not_installed: self.version_of(&binding).is_none(),
                provider_name,
                provider: binding.id,
                cli: binding.cli,
                billing: sign_in.billing(!windows.is_empty()),
                windows,
                read_at,
            }
        });
        ProviderQuotasView {
            providers: providers.collect(),
        }
    }

    /// Asks the CLI of `binding` what is left of its plan, when `refresh` says so and it may be
    /// asked. Who comes while another caller asks the same waits and takes that answer.
    async fn bring_quota_up_to_date(
        &self,
        config: &Config,
        reader: &Reader,
        binding: &ProviderBinding<'_>,
        refresh: Refresh,
    ) {
        let may_ask = !reader.is_remote && refresh != Refresh::Never;
        let has_a_plan = sign_in_of(binding, reader.gateway.as_ref()) != SignIn::Key;
        if !(may_ask && has_a_plan) {
            return;
        }
        let cli = self.cli_to_ask(binding, refresh == Refresh::Now);
        let (Some(cli), Some(version)) = (cli, self.version_of(binding)) else {
            return;
        };
        let plan = plan_of(&config.host, binding, reader.gateway.as_ref());
        let is_due = || match refresh {
            Refresh::Never => false,
            Refresh::WhenOld => {
                let now = self.now();
                (self.quotas).is_due(&plan, now, Some(&version), |kept| kept.is_fresh(now))
            }
            Refresh::Now => true,
        };
        let question = async {
            let asked = self.ask_a_cli(cli, binding, config, reader, "plan-quota", |it| {
                read_quota(cli, it.launch, it.process_mark, it.redactor, QUOTA_TIMEOUT).boxed()
            });
            (asked.await).map(|reading| KeptPlan::after(None, reading, self.now()))
        };
        let version = Some(version.clone());
        (self
            .quotas
            .bring_up_to_date(&plan, version, || self.now(), is_due, question))
        .await;
    }
}

/// The plans the last daemon kept in `data_dir`.
pub(crate) fn open(data_dir: &std::path::Path) -> Arc<Quotas> {
    Arc::new(Answers::open(data_dir))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A minute, in the milliseconds of a [`Timestamp`].
    const MINUTE: i64 = 60 * 1_000;

    fn at(minutes: i64) -> Timestamp {
        Timestamp::from_millis(minutes * MINUTE)
    }

    fn window(id: &str, used_percent: u8, resets_at: i64) -> QuotaWindow {
        QuotaWindow {
            id: id.to_owned(),
            name: id.to_owned(),
            models: Vec::new(),
            used_percent,
            resets_at: Some(at(resets_at)),
        }
    }

    fn reading(complete: bool, windows: &[QuotaWindow]) -> QuotaReading {
        QuotaReading {
            windows: windows.to_vec(),
            complete,
        }
    }

    #[test]
    fn what_a_session_says_moves_the_windows_it_names_and_does_not_renew_the_others() {
        let (hours, week) = (window("hours", 10, 300), window("week", 50, 10_000));
        let whole = reading(true, &[hours, week.clone()]);
        let kept = KeptPlan::after(None, whole, at(0));
        let kept = KeptPlan::after(
            Some(kept),
            reading(false, &[window("hours", 12, 300)]),
            at(4),
        );
        assert_eq!(kept.windows, [window("hours", 12, 300), week.clone()]);
        assert_eq!((kept.read_at, kept.whole_at), (at(4), Some(at(0))));
        assert!(kept.is_fresh(at(4)));
        assert!(
            !kept.is_fresh(at(5)),
            "nobody named the week for five minutes"
        );

        let kept = KeptPlan::after(
            Some(kept),
            reading(true, std::slice::from_ref(&week)),
            at(5),
        );
        assert_eq!(
            kept.windows,
            [week],
            "a whole reading replaces what it leaves out"
        );
        assert!(kept.is_fresh(at(9)));
    }

    #[test]
    fn a_window_that_started_again_is_not_read_and_asks_for_news() {
        let said = [window("hours", 97, 3), window("week", 50, 10_000)];
        let kept = KeptPlan::after(None, reading(true, &said), at(0));
        let names = |now| {
            let windows = kept.clone().windows_at(at(now));
            windows.into_iter().map(|it| it.id).collect::<Vec<_>>()
        };
        assert_eq!(names(2), ["hours", "week"]);
        assert!(kept.is_fresh(at(2)));
        assert_eq!(names(3), ["week"]);
        assert!(!kept.is_fresh(at(3)));
        // One that had already started again when its CLI said it asks nobody twice.
        let late = KeptPlan::after(None, reading(true, &said), at(3));
        assert!(late.is_fresh(at(4)));
    }
}
