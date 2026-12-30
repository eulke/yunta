//! Exact models on the command line: how a run that stopped goes on with another one, and whom a
//! start waits for while a CLI lists its models for the first time.
//!
//! Both read the lists the daemon has and never make it ask a CLI: a hint is not worth the
//! seconds a CLI takes to answer. The daemon reads every pick, so a wrong one gets the refusal
//! any other interface gets.

use std::collections::BTreeSet;
use std::future::Future;
use std::io::{self, Write};
use std::time::Duration;

use serde_json::{json, Value};
use yunta_domain::event::StopReason;
use yunta_domain::id::ProviderId;
use yunta_domain::model::{Model, ModelPick, ModelRule};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{Method, ProviderModelsParams, Refresh};
use yunta_protocol::views::{
    ExecutionFallback, PreflightReport, ProviderModelsView, ProviderStatusView, RunView,
    StoppedSessionView,
};
use yunta_render::next_model::NextModel;

use super::runs::run_from_result;
use super::{CliOutput, CommandCtx};

/// How long a call runs before the command says whom it waits for: a list the daemon already has
/// answers well within it.
const SAY_WHO_IS_ASKED_AFTER_MS: u64 = 700;

/// The lists of the providers, asked for again as `refresh` says. Empty when the daemon gives
/// none: what reads them here does without.
pub(super) async fn lists(ctx: &CommandCtx<'_>, refresh: Refresh) -> Vec<ProviderModelsView> {
    let params = json!(ProviderModelsParams { refresh });
    let lists = ctx.invoke(Method::ProviderModels, params).await;
    lists
        .ok()
        .and_then(|lists| serde_json::from_value(lists).ok())
        .unwrap_or_default()
}

/// `yunta provider models`.
pub(super) async fn handle_provider_models(ctx: &CommandCtx<'_>, look_for_new: bool) -> CliOutput {
    let (refresh, asked) = if look_for_new {
        (Refresh::Now, Asked::All)
    } else {
        (Refresh::WhenOld, Asked::Unlisted)
    };
    let answer = saying_who_is_asked(
        ctx,
        asked,
        ctx.invoke(
            Method::ProviderModels,
            json!(ProviderModelsParams { refresh }),
        ),
    );
    let mut out = match answer.await {
        Ok(lists) => ctx.format_output(Method::ProviderModels, &lists, None),
        Err(err) => return ctx.render_error(&err),
    };
    if !ctx.flags.json && !ctx.flags.tsv {
        out.stdout.push_str(
            "Pick one for a run with yunta run <workflow> --model <provider>/<model>:<effort>.\n",
        );
        if !look_for_new {
            out.stdout
                .push_str("Look for new models with yunta provider models --refresh\n");
        }
    }
    out
}

/// How the run `method` answered with goes on with another model, when it stopped on a session
/// and this person may resume it. A limit of its project stops every model.
pub(super) async fn way_on(ctx: &CommandCtx<'_>, method: Method, value: &Value) -> Option<String> {
    let shows_a_run = matches!(
        method,
        Method::RunStart
            | Method::RunGet
            | Method::RunResume
            | Method::RunStop
            | Method::DecisionResolve
    );
    let run: RunView = shows_a_run.then(|| run_from_result(method, value))??;
    let stopped = run.stopped_on.as_ref()?;
    let decides = run.decisions.iter().any(|decision| decision.open);
    let of_its_project = matches!(run.stop_reason, Some(StopReason::ProjectLimit(_)));
    if decides || of_its_project || !ctx.can(Method::RunResume) {
        return None;
    }
    Some(goes_on_with_another(ctx, stopped, &format!("yunta resume {}", run.id)).await)
}

/// The line that says how `command` goes on with another model from `stopped`: with one that can
/// run, when the lists the daemon has say any.
pub(super) async fn goes_on_with_another(
    ctx: &CommandCtx<'_>,
    stopped: &StoppedSessionView,
    command: &str,
) -> String {
    let mut next = NextModel::new(stopped.clone());
    if let Some(refresh) = next.shown() {
        // It would ask the CLIs next, and nobody waits for that here.
        let _asks_next = next.models_listed(refresh, lists(ctx, refresh).await);
        next.providers_read(&providers(ctx).await);
    }
    let written = next.pick().and_then(|pick| {
        let written = format!("{}/{}", pick.provider?, pick.model);
        Some(shlex::try_quote(&written).ok()?.into_owned())
    });
    match written {
        Some(model) => format!("Go on with another model with {command} --model {model}\n"),
        None => format!(
            "Go on with another model with {command} --model <provider>/<model>. List them with yunta provider models\n"
        ),
    }
}

async fn providers(ctx: &CommandCtx<'_>) -> Vec<ProviderStatusView> {
    let providers = ctx.invoke(Method::ProviderStatus, json!({})).await;
    providers
        .ok()
        .and_then(|providers| serde_json::from_value(providers).ok())
        .unwrap_or_default()
}

/// The model of `list` an agent profile that writes `model` stands for today, when the list says it.
pub(super) fn stands_for(
    list: &ProviderModelsView,
    model: Option<&str>,
) -> Option<(ModelRule, Model)> {
    let offered = list.offered();
    let rule = ModelRule::read(model, &offered);
    let today = offered.today(&rule)?.clone();
    Some((rule, today))
}

/// Waits for `call`, and says on a terminal which CLIs it waits for once that takes a while:
/// those `asked` has. They are read before the call goes out, because the local daemon answers
/// the calls of a connection one after another.
pub(super) async fn saying_who_is_asked(
    ctx: &CommandCtx<'_>,
    asked: Asked,
    call: impl Future<Output = Result<Value, ProtocolError>>,
) -> Result<Value, ProtocolError> {
    if !ctx.human_terminal() || asked.is_nobody() {
        return call.await;
    }
    let lists = lists(ctx, Refresh::Never).await;
    let installed = providers(ctx).await;
    let waits_for = lists.iter().filter(|list| {
        let is_installed =
            |it: &ProviderStatusView| it.available && it.id == list.provider.as_str();
        list.cli.is_some() && asked.has(list) && installed.iter().any(is_installed)
    });
    let Some(words) = asking(waits_for.map(|list| list.provider_name.as_str())) else {
        return call.await;
    };
    tokio::pin!(call);
    tokio::select! {
        biased;
        answer = &mut call => return answer,
        () = tokio::time::sleep(Duration::from_millis(SAY_WHO_IS_ASKED_AFTER_MS)) => {
            // best-effort: a closed diagnostics stream does not stop the command.
            let _ = writeln!(io::stderr(), "{words}");
        },
    }
    call.await
}

/// `Asking Claude Code and Codex for their models…`
fn asking<'n>(names: impl Iterator<Item = &'n str>) -> Option<String> {
    let names: Vec<&str> = names.collect();
    match names.as_slice() {
        [] => None,
        [only] => Some(format!("Asking {only} for its models…")),
        [first @ .., last] => Some(format!(
            "Asking {} and {last} for their models…",
            first.join(", ")
        )),
    }
}

/// The providers a call makes the daemon ask for their models.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Asked {
    /// Every one.
    All,
    /// Every one that never listed them.
    Unlisted,
    /// These, when they never listed them.
    UnlistedOf(BTreeSet<ProviderId>),
}

impl Asked {
    /// Those a start of the request `report` is about needs: the ones of the agent profiles its steps
    /// can use whose version nobody said, the ones `picks` names, and any when a pick names none.
    pub(super) fn by_a_start(report: Option<&PreflightReport>, picks: &[ModelPick]) -> Self {
        let named = picks.iter().map(|pick| pick.provider.clone());
        let Some(mut providers) = named.collect::<Option<BTreeSet<_>>>() else {
            return Self::Unlisted;
        };
        if let Some(plan) = report.map(|report| &report.execution) {
            let seats = plan.steps.iter().flat_map(|step| &step.seats);
            let mut names: Vec<_> = seats.map(|seat| &seat.agent_profile).collect();
            let mut seen = BTreeSet::new();
            while let Some(name) = names.pop() {
                if !seen.insert(name) {
                    continue;
                }
                match plan
                    .agent_profiles
                    .iter()
                    .find(|agent_profile| agent_profile.name == *name)
                {
                    Some(agent_profile) => {
                        if agent_profile.model.is_none() {
                            providers.insert(agent_profile.provider.clone());
                        }
                        for next in &agent_profile.fallback {
                            match next {
                                ExecutionFallback::AgentProfile { name } => names.push(name),
                                ExecutionFallback::Model {
                                    provider, model, ..
                                } => {
                                    providers.extend(model.is_none().then(|| provider.clone()));
                                }
                            }
                        }
                    }
                    // An agent profile nobody defines is the provider of that name.
                    None => providers.extend(ProviderId::parse(name.as_str())),
                }
            }
        }
        Self::UnlistedOf(providers)
    }

    fn is_nobody(&self) -> bool {
        matches!(self, Self::UnlistedOf(providers) if providers.is_empty())
    }

    fn has(&self, list: &ProviderModelsView) -> bool {
        let is_unlisted = list.checked_at.is_none();
        let answers = |name: &ProviderId| list.answers_to(name.as_str());
        match self {
            Self::All => true,
            Self::Unlisted => is_unlisted,
            Self::UnlistedOf(providers) => is_unlisted && providers.iter().any(answers),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn never_listed(provider: &str) -> ProviderModelsView {
        serde_json::from_value(json!({
            "provider": provider, "provider_name": provider, "cli": null,
            "source": "unavailable", "default_model": null, "models": [],
        }))
        .unwrap()
    }

    /// A start asks the CLIs its steps, their fallbacks and its picks can run on, and only for
    /// what nobody said yet.
    #[test]
    fn a_start_asks_the_providers_it_can_reach() {
        let agent_profile = |name: &str, provider: &str, next: &[&str]| {
            let next = next
                .iter()
                .map(|name| json!({ "kind": "agent_profile", "name": name }));
            let next: Vec<Value> = next.collect();
            json!({ "name": name, "provider": provider, "rule": "", "fallback": next })
        };
        let mut plan = json!({
            "steps": [{
                "path": "fix", "loads": "person",
                "seats": [{ "role": "builder", "agent_profile": "builder" }],
            }],
            "agent_profiles": [
                agent_profile("builder", "claude", &["spare"]),
                // It falls back to the one that falls back to it.
                agent_profile("spare", "codex", &["builder"]),
                agent_profile("reader", "gemini", &[]),
            ],
            "providers": [], "truncated": false,
        });
        let report = |plan: &Value| -> PreflightReport {
            serde_json::from_value(json!({
                "mode": "launch", "ok": true, "workflow": "fix", "issues": [], "warnings": [],
                "inputs": [], "project_initialized": true, "execution": plan,
            }))
            .unwrap()
        };
        let unlisted = report(&plan);
        let asked = |report: Option<&PreflightReport>, picks: &[&str]| {
            let picks: Vec<ModelPick> = picks.iter().map(|pick| pick.parse().unwrap()).collect();
            Asked::by_a_start(report, &picks)
        };
        let of = |providers: &[&str]| {
            let providers = providers.iter().map(|id| ProviderId::parse(id).unwrap());
            Asked::UnlistedOf(providers.collect())
        };
        assert_eq!(asked(Some(&unlisted), &[]), of(&["claude", "codex"]));
        assert_eq!(
            asked(Some(&unlisted), &["gemini/x"]),
            of(&["claude", "codex", "gemini"])
        );
        assert_eq!(asked(None, &["codex/x"]), of(&["codex"]));
        assert_eq!(asked(None, &["x"]), Asked::Unlisted, "any can have it");
        assert!(asked(None, &[]).is_nobody());

        plan["agent_profiles"][0]["model"] =
            json!({ "provider": "claude", "id": "claude-opus-5-6", "name": "Opus 5.6" });
        assert_eq!(asked(Some(&report(&plan)), &[]), of(&["codex"]));

        let mut list = never_listed("antigravity");
        list.aliases = vec![ProviderId::parse("agy").unwrap()];
        for name in ["antigravity", "agy"] {
            assert!(of(&[name]).has(&list), "a pick can write either: {name}");
        }
        assert!(!of(&["codex"]).has(&list));
        list.checked_at = Some(yunta_domain::id::Timestamp::from_millis(1));
        assert!(!of(&["antigravity"]).has(&list) && !Asked::Unlisted.has(&list));
        assert!(Asked::All.has(&list));
    }

    #[test]
    fn the_wait_says_who_is_asked() {
        let words = |names: &[&str]| asking(names.iter().copied());
        assert_eq!(words(&[]), None);
        assert_eq!(
            words(&["Claude Code"]).as_deref(),
            Some("Asking Claude Code for its models…")
        );
        assert_eq!(
            words(&["Claude Code", "Codex", "Antigravity"]).as_deref(),
            Some("Asking Claude Code, Codex and Antigravity for their models…")
        );
    }
}
