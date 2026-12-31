//! What the scripts leave out of the picker: when the lists are asked for and with what, and the
//! words a provider and a footer say at their limits.

use yunta_protocol::views::ModelListSource;

use super::*;

/// Any moment: only the distance to the others counts.
const NOW: Timestamp = Timestamp(1_790_000_000_000);
/// One minute, in milliseconds.
const MINUTE: i64 = 60_000;

fn list(provider: &str, name: &str) -> ProviderModelsView {
    ProviderModelsView {
        provider: provider.parse().expect("a provider"),
        provider_name: name.into(),
        aliases: Vec::new(),
        cli: None,
        source: ModelListSource::Unavailable,
        default_model: None,
        models: Vec::new(),
        refused: Vec::new(),
        checked_at: None,
        out_of_quota_at: None,
        note: None,
    }
}

fn listed(lists: Vec<ProviderModelsView>) -> ModelLists {
    let mut held = ModelLists::default();
    let asked = held.opened().expect("the first question");
    let asked = held.listed(asked, lists.clone()).expect("the next one");
    assert_eq!(held.listed(asked, lists), None);
    held
}

fn sections(lists: &ModelLists, providers: Vec<Provider>) -> Vec<Section> {
    let offer = Offer {
        lists,
        providers,
        others: Vec::new(),
        picked: None,
        tagged: None,
        without: Vec::new(),
        now: NOW,
    };
    OpenPicker::default().sections(&offer)
}

#[test]
fn the_lists_are_asked_for_once_at_a_time() {
    let mut lists = ModelLists::default();
    assert_eq!(lists.opened(), Some(Refresh::Never));
    assert_eq!(lists.opened(), None, "it is on its way");
    let next = lists.listed(Refresh::Never, Vec::new());
    assert_eq!(next, Some(Refresh::WhenOld));
    assert_eq!(lists.look_for_new(), Some(Refresh::Now));
    assert_eq!(lists.look_for_new(), None);
    assert!(lists.is_checking());
    assert_eq!(lists.listed(Refresh::Now, Vec::new()), None);
    assert!(!lists.is_checking());
    assert_eq!(lists.opened(), Some(Refresh::WhenOld));
}

/// The answer to an older question is painted while a newer one is on its way, and dropped once
/// the newer one has its own.
#[test]
fn an_older_answer_never_replaces_a_newer_one() {
    let mut lists = listed(vec![list("claude", "Claude Code")]);
    assert_eq!(lists.opened(), Some(Refresh::WhenOld));
    assert_eq!(lists.look_for_new(), Some(Refresh::Now));
    let first = vec![list("codex", "Codex")];
    assert_eq!(lists.listed(Refresh::WhenOld, first), None);
    assert_eq!(lists.providers()[0].provider_name, "Codex");
    assert!(lists.is_checking(), "the newer one is still on its way");
    let _ = lists.listed(Refresh::Now, vec![list("claude", "Claude Code")]);
    let _ = lists.listed(Refresh::WhenOld, vec![list("codex", "Codex")]);
    assert_eq!(lists.providers()[0].provider_name, "Claude Code");
}

#[test]
fn a_question_with_no_answer_keeps_what_the_lists_said() {
    let mut lists = listed(vec![list("claude", "Claude Code")]);
    assert_eq!(lists.look_for_new(), Some(Refresh::Now));
    lists.unanswered(Refresh::WhenOld);
    assert!(lists.is_checking(), "that one was not waited for");
    lists.unanswered(Refresh::Now);
    assert!(!lists.is_checking());
    assert_eq!(lists.providers().len(), 1);
}

#[test]
fn the_footer_says_when_the_newest_list_came() {
    let mut newer = list("claude", "Claude Code");
    newer.checked_at = Some(NOW.saturating_add_millis(-3 * MINUTE));
    let mut older = list("codex", "Codex");
    older.checked_at = Some(NOW.saturating_add_millis(-90 * MINUTE));
    let mut lists = listed(vec![older, newer]);
    let said = |lists: &ModelLists| {
        let footer = lists.footer("Applies here.", NOW);
        assert_eq!(footer.scope, "Applies here.");
        (footer.checked, footer.checking)
    };
    assert_eq!(said(&lists), ("Checked 3 min ago".into(), false));
    let _ = lists.look_for_new();
    assert_eq!(said(&lists), ("Checking…".into(), true));
    let never = listed(vec![list("claude", "Claude Code")]);
    assert_eq!(said(&never), ("Not checked yet".into(), false));
}

/// What stops a provider goes before what it lacks, and that before how old its list is.
#[test]
fn a_provider_says_the_first_thing_a_person_should_know() {
    let old = NOW.saturating_add_millis(-60 * MINUTE);
    let provider = |starts: Starts, ran_out: bool| Provider {
        id: "claude".parse().expect("a provider"),
        name: "Claude Code".into(),
        cli: None,
        starts,
        out_of_quota_at: ran_out.then_some(old),
    };
    let mut held = list("claude", "Claude Code");
    held.checked_at = Some(old);
    let lists = listed(vec![held.clone()]);
    held.checked_at = Some(old.saturating_add_millis(1));
    let fresh = listed(vec![held]);
    let no = Starts::No("Not installed".into());
    for (lists, starts, ran_out, status) in [
        (&lists, no, true, Some("Not installed")),
        (&lists, Starts::InSomeSteps, true, Some("Not in every step")),
        (
            &lists,
            Starts::Yes,
            true,
            Some("Ran out of quota 1 hour ago"),
        ),
        (&lists, Starts::Yes, false, Some("List from 1 hour ago")),
        (&fresh, Starts::Yes, false, None),
    ] {
        let sections = sections(lists, vec![provider(starts, ran_out)]);
        assert_eq!(sections[0].status.as_deref(), status);
    }
}

/// The lists say which providers there are and in which order; one no list names yet follows.
#[test]
fn a_provider_no_list_names_comes_after_the_listed_ones() {
    let lists = listed(vec![list("codex", "Codex"), list("claude", "Claude Code")]);
    let known = |id: &str, name: &str| Provider {
        id: id.parse().expect("a provider"),
        name: name.into(),
        cli: None,
        starts: Starts::Yes,
        out_of_quota_at: None,
    };
    let known = vec![known("local", "Local agent"), known("claude", "Claude")];
    let sections = sections(&lists, known);
    let names: Vec<&str> = sections
        .iter()
        .map(|section| section.name.as_str())
        .collect();
    assert_eq!(names, ["Codex", "Claude Code", "Local agent"]);
}

/// The same cases as the web's.
#[test]
fn a_provider_says_whether_it_can_be_used_in_the_words_of_the_picker() {
    let provider = |code: Option<&str>| ProviderStatusView {
        id: "claude".into(),
        binary: "claude".into(),
        available: code != Some("provider_binary_not_found"),
        hosts: Vec::new(),
        loopback_ipc: false,
        agent_profile_models: BTreeMap::new(),
        gateway: None,
        issues: code
            .map(|code| LaunchIssueView {
                code: code.into(),
                message: "nothing starts".into(),
                fix: "fix it".into(),
            })
            .into_iter()
            .collect(),
    };
    let cases = [
        (None, "Available"),
        (Some("provider_binary_not_found"), "Not installed"),
        (Some("provider_login_missing"), "Not signed in"),
        (
            Some("policy_provider_denied"),
            "Not allowed by your organization",
        ),
        (Some("gateway_unavailable"), "Not ready"),
    ];
    for (code, words) in cases {
        assert_eq!(words_of_provider(&provider(code)), words, "{code:?}");
    }
}

#[test]
fn a_launch_issue_nobody_named_reads_in_its_own_words() {
    let issue = |code: &str| LaunchIssueView {
        code: code.into(),
        message: "the gateway did not answer".into(),
        fix: "start it".into(),
    };
    assert_eq!(
        words_of_stop(&issue("provider_login_missing")),
        "Not signed in"
    );
    assert_eq!(
        words_of_stop(&issue("gateway_unavailable")),
        "The gateway did not answer."
    );
}
