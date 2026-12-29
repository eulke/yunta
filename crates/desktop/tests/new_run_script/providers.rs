//! The Providers page: what each provider runs, and when the app asks for it.

use yunta_domain::model::{ExactModel, ModelRule};
use yunta_protocol::views::RunnerModelView;

use super::*;

fn runner(label: &str, today: Option<&str>) -> RunnerModelView {
    let today = today.map(|name| ExactModel {
        provider: "claude".parse().unwrap(),
        cli: Some(KnownCli::Claude),
        id: "claude-opus-5-6".to_string(),
        name: name.to_string(),
        effort: Some("high".to_string()),
    });
    RunnerModelView {
        icon: None,
        rule: ModelRule::ProviderDefault,
        label: label.to_string(),
        today,
        newer: None,
        from_starter: false,
    }
}

impl Desk {
    /// The lines of the card of `provider`, by what each is about.
    fn card(&mut self, provider: &str) -> Vec<(String, String)> {
        let about = |id: &str| {
            let of = id.strip_prefix("provider-")?;
            let (kind, rest) = of.split_once('-')?;
            let family = rest.strip_prefix(provider)?;
            let is_line = ["default", "checked", "quota", "note", "family", "runner"];
            is_line.contains(&kind).then(|| format!("{kind}{family}"))
        };
        let painted = self.painted().into_iter();
        let lines = painted.filter_map(|at| Some((about(&at.id)?, at.says().to_string())));
        lines.collect()
    }
}

fn lines(stated: &[(&str, &str)]) -> Vec<(String, String)> {
    let stated = stated.iter();
    stated
        .map(|(about, says)| ((*about).to_string(), (*says).to_string()))
        .collect()
}

/// The page asks for the lists the daemon has as it opens and then for the ones that are old,
/// and asks every CLI only when the person says so. A card has the versions of its provider by
/// family, its default, when it was asked and what is wrong with it, and what its runners say.
///
/// Reached by: `crates/desktop/src/connection.rs`, `crates/desktop/src/connection/models.rs`,
/// `crates/desktop/src/views/factory_views/provider_models.rs`, `crates/render/src/views.rs`
#[gpui::test]
fn a_card_says_what_its_provider_runs(cx: &mut TestAppContext) {
    let by_step = CaseLists {
        by_step: true,
        ..CaseLists::default()
    };
    let changes = json!({
        "claude": {"refused": ["claude-haiku-5-5"], "ran_out_ms_ago": 3_600_000},
        "antigravity": {"missing": true, "note": "Antigravity is not installed."}
    });
    let changes: BTreeMap<String, ListChange> = serde_json::from_value(changes).unwrap();
    let daemon = ScriptDaemon::with_lists(script(), by_step);
    let status = |id: &str, runners: Vec<(&str, RunnerModelView)>| ProviderStatusView {
        id: id.to_string(),
        binary: id.to_string(),
        available: true,
        hosts: Vec::new(),
        loopback_ipc: false,
        runner_models: runners
            .into_iter()
            .map(|(name, model)| (name.to_string(), model))
            .collect(),
        gateway: None,
        issues: Vec::new(),
    };
    *daemon.statuses.lock().unwrap() = vec![
        status(
            "claude",
            vec![
                ("builder", runner("Latest Opus", Some("Opus 5.6"))),
                ("triage", runner("Claude Code default", None)),
            ],
        ),
        status("codex", Vec::new()),
        status("antigravity", Vec::new()),
    ];
    let mut desk = Desk::on(cx, daemon);
    desk.no_list_awaited();
    desk.click("nav-system");
    desk.models_were_asked(Refresh::Never);
    assert_eq!(
        desk.card("codex"),
        lines(&[("note", "Asking for its models…")])
    );
    desk.list_models(&changes);
    desk.models_were_asked(Refresh::WhenOld);
    desk.list_models(&changes);
    desk.no_list_awaited();

    assert_eq!(
        desk.card("claude"),
        lines(&[
            ("default", "Runs Opus 5.6 by default"),
            ("checked", "Checked 2 min ago"),
            ("quota", "Ran out of quota 1 hour ago"),
            ("family-opus", "5.6, 5.5"),
            ("family-sonnet", "5.6"),
            ("family-haiku", "5.5 (not allowed), 4.5"),
            ("runner-builder", "Latest Opus (Opus 5.6 · High)"),
            ("runner-triage", "Claude Code default, version not reported"),
        ])
    );
    assert_eq!(
        desk.card("antigravity"),
        lines(&[
            ("default", "Doesn't say its default"),
            ("checked", "Not checked yet"),
            ("note", "Antigravity is not installed."),
        ])
    );

    desk.click("providers-look-for-new");
    desk.models_were_asked(Refresh::Now);
    let checked = desk.card("codex").into_iter().nth(1);
    assert_eq!(checked, lines(&[("checked", "Checking…")]).pop());
    desk.click("providers-look-for-new");
    desk.list_models(&BTreeMap::new());
    desk.no_list_awaited();
    let checked = desk.card("codex").into_iter().nth(1);
    assert_eq!(checked, lines(&[("checked", "Checked 5 min ago")]).pop());
}
