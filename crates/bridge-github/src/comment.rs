//! The text of the comments.
//!
//! An issue can be read by people from outside, so a comment says what a run asks for and how it
//! goes, and leaves what only its people may read in Yunta. Every comment ends with [`MARK`], which
//! tells the bridge its own when GitHub sends them back.

use yunta_bridge::domain::document::Receipt;
use yunta_bridge::domain::event::{DecisionKind, RunStatus, StopReason};
use yunta_bridge::domain::grant::who_reached;
use yunta_bridge::protocol::views::{DecisionView, RunView};
use yunta_bridge::render::plan::{limit_to_raise, review_brief};
use yunta_bridge::render::views::{
    checks_came_to, checks_failed, failure_with_visits, render_receipt_comment, what_it_does,
};
use yunta_bridge::written_command::{code_items, run_name};

/// Bytes of a comment. GitHub takes 65,536 characters, which are never fewer than its bytes.
const LIMIT: usize = 65_536;

/// What tells a comment of the bridge from one of a person, and nobody sees on the page.
pub(crate) const MARK: &str = "<!-- yunta:bridge-github -->";

/// `body` as a comment, with a link after it if there is one, given as its words and its address.
pub(crate) fn comment(body: &str, link: Option<(&str, &str)>) -> String {
    within(LIMIT, body, link)
}

fn within(limit: usize, body: &str, link: Option<(&str, &str)>) -> String {
    let link = link.map(|(words, address)| format!("\n\n[{words}]({address})"));
    let end = format!("{}\n\n{MARK}", link.unwrap_or_default());
    let mut comment = start_of(body, limit.saturating_sub(end.len()));
    comment.push_str(&end);
    comment
}

/// As much of `markdown` as `bytes` hold. A code block that it leaves open is closed, or what comes
/// after would be code.
fn start_of(markdown: &str, bytes: usize) -> String {
    let mut room = bytes;
    loop {
        let text = markdown.split_at(markdown.floor_char_boundary(room)).0;
        let fence = open_fence(text).map(|fence| format!("\n{fence}"));
        let fence = fence.unwrap_or_default();
        if text.len() + fence.len() <= bytes {
            return format!("{text}{fence}");
        }
        // Less text can leave another block open, whose fence is as long as it wants.
        room = bytes.saturating_sub(fence.len());
    }
}

/// The fence that closes the code block `markdown` leaves open, if any.
fn open_fence(markdown: &str) -> Option<String> {
    let mut open: Option<(char, usize)> = None;
    for line in markdown.lines().map(str::trim_start) {
        let Some(mark @ ('`' | '~')) = line.chars().next() else {
            continue;
        };
        let rest = line.trim_start_matches(mark);
        let length = line.len() - rest.len();
        if length < 3 {
            continue;
        }
        open = match open {
            None if mark == '~' || !rest.contains('`') => Some((mark, length)),
            Some((of, at_least)) if mark == of && length >= at_least && rest.trim().is_empty() => {
                None
            }
            still => still,
        };
    }
    open.map(|(mark, length)| String::from(mark).repeat(length))
}

/// What the checks say of the commit `run` is at.
fn verification(run: &RunView) -> String {
    let head = &run.head_commit;
    if head.is_empty() {
        return "No candidate commit recorded.".into();
    }
    match run.current_delivery() {
        Some(d) if d.failed_checks > 0 || (d.passed && d.passed_checks > 0) => {
            let came_to = checks_came_to(d.passed_checks, d.failed_checks);
            format!("{came_to} on `{head}`")
        }
        Some(d) if !d.passed => format!("failed on `{head}`"),
        Some(_) => format!("no checks recorded for `{head}`"),
        None => format!("pending for `{head}`"),
    }
}

/// Why `run` stopped, when it is still stopped and nobody chose it.
pub(crate) fn stopped(run: &RunView) -> Option<String> {
    let waits = run.decisions.iter().any(|decision| decision.open);
    if run.status != RunStatus::Stopped || waits {
        return None;
    }
    let reason = run.stop_reason.as_ref()?;
    if matches!(reason, StopReason::Person) {
        return None;
    }
    let mut text = format!(
        "### Yunta run stopped\n\nRun {} · {}.",
        run_name(run),
        what_it_does(run)
    );
    if let Some(failure) = failure_with_visits(run, None) {
        text.push_str(&format!("\n\nLast failed step · {failure}"));
    }
    text.push_str(
        "\n\nA reviewer with access can inspect this run and check the available recovery actions.",
    );
    Some(text)
}

pub(crate) fn resumed(run: &RunView) -> Option<String> {
    let resumed = || {
        let name = run_name(run);
        format!("Yunta run {name} resumed. Verification is still in progress.")
    };
    (run.status == RunStatus::Running).then(resumed)
}

/// How `run` ended, with its receipt when it can be read.
pub(crate) fn finished(run: &RunView, receipt: Option<&Receipt>) -> Option<String> {
    if run.status != RunStatus::Finished {
        return None;
    }
    let receipt = receipt.map_or_else(
        || "The bridge cannot read the receipt.".into(),
        |receipt| surco_markdown::description(&render_receipt_comment(receipt), LIMIT),
    );
    Some(format!(
        "### Yunta run finished\n\nRun {} · {}\n\n{receipt}",
        run_name(run),
        verification(run)
    ))
}

/// What `decision` asks, and how its people answer from here.
pub(crate) fn asked(decision: &DecisionView, run: &RunView) -> String {
    let failed = decision.kind == DecisionKind::Failure;
    let node = &decision.node;
    let mut text = if let Some(grant) = limit_to_raise(decision) {
        format!("### {}\n\n", who_reached(grant.cap, node.as_str()))
    } else if failed {
        format!("### Yunta check failed at `{node}`\n\n")
    } else {
        format!("### Yunta waits for an answer: `{node}`\n\n")
    };
    if let Some(pr) = &run.pull_request {
        let address = pr.url.trim_end_matches('/');
        text.push_str(&format!(
            "- **Pull request:** [#{}]({address}) ({}) (`{}` -> `{}`) · [Review changes]({address}/files)\n",
            pr.number, pr.state, pr.head_branch, pr.base_branch
        ));
    }
    text.push_str(&format!(
        "- **Run revision:** r{}\n- **Yunta verification:** {}\n",
        run.revision,
        verification(run)
    ));
    if failed {
        let checks = checks_failed(node, decision.about_the_checks);
        if let Some(failure) = checks.or_else(|| failure_with_visits(run, Some(node))) {
            text.push_str(&format!("- {failure}\n"));
        }
    }
    text.push_str(&format!("- **Run** {}\n", run_name(run)));

    let brief = review_brief(decision);
    let question = brief.question.replace('`', "'");
    text.push_str(&format!("\n**Review** `{question}`\n\n"));
    if !brief.plan.is_empty() {
        text.push_str("**The plan**\n\n");
        text.push_str(&code_items(&brief.plan));
        text.push_str("\n**Before you answer**\n\n");
    }
    text.push_str(&code_items(&brief.attention));
    if !brief.choices.is_empty() {
        text.push_str("\n**What happens next**\n\n");
        text.push_str(&code_items(&brief.approval));
        text.push_str(&code_items(&brief.choices));
    }
    if !brief.amounts.is_empty() {
        text.push_str("\n**You can grant**, with the amount after `grant`\n\n");
        text.push_str(&code_items(&brief.amounts));
    }
    let id = &decision.id;
    if brief.needs_answers || brief.choices.is_empty() {
        text.push_str("\nA mapped reviewer can check the current choices and answer in Yunta.\n");
    } else {
        text.push_str("\nA mapped reviewer can reply here or in Yunta.\n");
        text.push_str(&format!("\n`/yunta decide --decision {id} <option>`\n"));
    }
    if decision.open {
        text.push_str(&format!(
            "\nAdd a note with `/yunta note --decision {id} <anchor> <text>`."
        ));
    }
    text
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use yunta_bridge::domain::document::QuestionsDocument;
    use yunta_bridge::domain::id::{DecisionId, RunId};
    use yunta_bridge::domain::visits::RepeatVisits;
    use yunta_bridge::protocol::usage::UsageView;
    use yunta_bridge::protocol::views::DeliveryView;
    use yunta_bridge::render::stories::{
        sample_limit_decision, sample_plan_review_decision, sample_second_failure,
    };

    /// A run of issue `number` of `acme/app`.
    pub(crate) fn run_of(number: u64, id: &RunId, status: RunStatus) -> RunView {
        serde_json::from_value(json!({
            "id": id, "revision": 1, "workflow": "fix", "status": status,
            "base_sha": "abc1234", "head_commit": "def5678", "route": {"nodes": []},
            "tasks": [], "decisions": [], "findings": [], "sessions": [], "trees": [],
            "usage": UsageView::default(), "repeat_visits": RepeatVisits::default(),
            "delivery": [], "external_refs": [format!("github:acme/app#{number}")],
        }))
        .unwrap()
    }

    #[test]
    fn a_long_comment_keeps_its_link_its_mark_and_no_code_open() {
        let code = "let x = 1;\n".repeat(40);
        let address = "https://yunta.example/runs/01/decisions/02?place=overview";
        for fence in ["```", "~~~~", "`````"] {
            let body = format!("Summary\n{fence}rust\n{code}");
            for limit in 200..260 {
                let text = within(limit, &body, Some(("Review", address)));
                assert!(text.len() <= limit, "{limit}: {}", text.len());
                let (body, end) = text.split_once("\n\n[Review](").unwrap();
                assert_eq!(end, format!("{address})\n\n{MARK}"));
                assert!(body.ends_with(&format!("\n{fence}")), "{body}");
            }
        }
        let short = within(LIMIT, "```\nleft open", None);
        assert_eq!(short, format!("```\nleft open\n```\n\n{MARK}"));
    }

    #[test]
    fn only_a_code_block_that_stays_open_gets_a_fence() {
        for (markdown, fence) in [
            ("```rust\nlet x;\n```", None),
            ("```\n~~~\n```", None),
            ("`code` and ``more``", None),
            ("``` inline ``` text", None),
            ("```\n``", Some("```")),
            ("````\n```", Some("````")),
            ("~~~ `x`\n", Some("~~~")),
            ("```\none\n```\n  ```\ntwo", Some("```")),
        ] {
            assert_eq!(open_fence(markdown).as_deref(), fence, "{markdown}");
        }
    }

    /// The review shows the plan, what is at risk, how far the proof goes, what a yes starts and how
    /// far the run goes then, and where each choice leads, and nothing that only the people of the
    /// run may read.
    /// Reached by: `crates/render/src/plan.rs`, `crates/protocol/src/views.rs`
    #[test]
    fn a_review_shows_what_follows_and_nothing_private() {
        let run = run_of(42, &RunId::example(), RunStatus::Waiting);
        let mut review = sample_plan_review_decision();
        review.questions = Some(QuestionsDocument::example());
        review.notes[0].text = "PRIVATE_NOTE".into();
        let text = asked(&review, &run);
        for line in [
            "Support global pack flag",
            "Undo: ",
            "Document fallback when HOME is unset",
            "implement",
            "1 more time after this",
            "Required answers: 1",
            "proof",
        ] {
            assert!(text.contains(line), "{text}");
        }
        let approval = review.approval.as_ref().unwrap().lines(None);
        assert!(approval.iter().all(|line| text.contains(line)), "{text}");
        assert!(!text.contains("PRIVATE_NOTE") && !text.contains("/yunta decide"));

        let private = "PRIVATE_INPUT";
        review.operation_inputs.insert("id".into(), private.into());
        let text = asked(&review, &run);
        assert!(!text.contains(private) && !text.contains("Document fallback"));
        assert!(!text.contains("Support global pack flag"));
        assert!(!approval.iter().any(|line| text.contains(line)), "{text}");

        review.kind = DecisionKind::Failure;
        review.question = "PRIVATE_ERROR".into();
        assert!(!asked(&review, &run).contains("PRIVATE_ERROR"));
    }

    /// Reached by: `crates/domain/src/grant.rs`, `crates/render/src/plan.rs`
    #[test]
    fn a_run_at_its_limit_says_so_with_the_amounts_to_grant() {
        let run = run_of(42, &RunId::example(), RunStatus::Waiting);
        let decision = sample_limit_decision();
        let comment = asked(&decision, &run);
        let says = [
            "### The run reached its limit\n",
            "$26.45, over the run's limit of $25.",
            "- `1. Grant the run $7 more (grant) · New limit $32, $5.55 left`\n",
            "**You can grant**, with the amount after `grant`\n\n- `$5: New limit $30, $3.55 left`\n",
            "- `$25: New limit $50, $23.55 left`\n",
            &format!("`/yunta decide --decision {} <option>`", decision.id),
        ];
        let mut rest = comment.as_str();
        for words in says {
            let Some((_, after)) = rest.split_once(words) else {
                panic!("`{words}` is not next in:\n{comment}");
            };
            rest = after;
        }
    }

    /// What was checked before, or what a person approved, says nothing of a newer commit.
    /// Reached by: `crates/protocol/src/views.rs`
    #[test]
    fn a_review_tells_a_check_that_failed_from_a_commit_that_has_none() {
        let mut run = run_of(42, &RunId::example(), RunStatus::Waiting);
        let decision: DecisionView = serde_json::from_value(json!({
            "id": DecisionId::example(), "run": run.id, "revision": run.revision,
            "node": "check", "kind": "failure", "open": true,
            "question": "private command output", "menu": [],
        }))
        .unwrap();
        let of_head = |run: &RunView, passed_checks, failed_checks| DeliveryView {
            commit: run.head_commit.clone(),
            passed: failed_checks == 0,
            passed_checks,
            failed_checks,
            clone_ms: 0,
            command_ms: 0,
        };
        run.delivery.push(of_head(&run, 2, 0));
        run.failures.push(sample_second_failure(&decision.node));
        let same = asked(&decision, &run);
        for said in [
            "2 checks passed on `def5678`",
            "- check · command · exit 7 · visited 2 times: failed both times\n",
            "reviewer",
        ] {
            assert!(same.contains(said), "{said}: {same}");
        }
        assert!(!same.contains("private command output"), "{same}");

        run.head_commit = "dec9876".into();
        let newer = asked(&decision, &run);
        assert!(newer.contains("pending for `dec9876`"), "{newer}");
        run.delivery.push(of_head(&run, 1, 1));
        let failed = asked(&decision, &run);
        assert!(
            failed.contains("1 of 2 checks failed on `dec9876`"),
            "{failed}"
        );
    }

    /// An event arrives after others: what is said is how the run is by now, or nothing.
    #[test]
    fn a_stop_and_a_resume_are_told_only_while_they_hold() {
        let mut run = run_of(42, &RunId::example(), RunStatus::Stopped);
        run.stop_reason = Some(StopReason::EngineFault {
            fault_id: "f1".into(),
        });
        run.request = Some("private request".into());
        let text = stopped(&run).unwrap();
        assert!(text.contains("engine fault") && !text.contains("private request"));
        run.stop_reason = Some(StopReason::Person);
        assert_eq!(stopped(&run), None);
        run.status = RunStatus::Running;
        assert_eq!(stopped(&run), None);
        assert!(resumed(&run).unwrap().contains("resumed"));
        run.status = RunStatus::Finished;
        assert_eq!(resumed(&run), None);
    }
}
