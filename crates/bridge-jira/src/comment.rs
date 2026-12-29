//! The text of the comments, in Markdown, which [`markdown_to_adf`] turns into what Jira takes.
//!
//! An issue can be read by people from outside, so a comment says what a run asks for and how it
//! goes, and leaves what only its people may read in Yunta.
//!
//! [`markdown_to_adf`]: crate::adf::markdown_to_adf

use yunta_bridge::domain::document::Receipt;
use yunta_bridge::domain::event::{DecisionKind, RunStatus, StopReason};
use yunta_bridge::domain::grant::who_reached;
use yunta_bridge::domain::mark::Answerer;
use yunta_bridge::protocol::views::{DecisionView, RunView};
use yunta_bridge::render::plan::{limit_to_raise, review_brief};
use yunta_bridge::render::views::{
    checks_failed, failure_with_visits, render_receipt_comment, what_it_does,
};
use yunta_bridge::written_command::{code_items, run_name};

/// Jira Cloud comment length ceiling (32,768 characters).
const JIRA_COMMENT_LIMIT: usize = 32_768;

/// What `decision` asks, and how its people answer from here.
pub(crate) fn jira_review(
    decision: &DecisionView,
    run: &RunView,
    review_link: Option<&str>,
) -> String {
    let failure = decision.kind == DecisionKind::Failure;
    let node = &decision.node;
    let title = if let Some(grant) = limit_to_raise(decision) {
        who_reached(grant.cap, node.as_str())
    } else if failure {
        format!("Yunta check failed at `{node}`")
    } else {
        format!("Yunta waits for an answer at `{node}`")
    };
    let mut md = format!(
        "### {title}\n\n- **Run** {}\n- **Decision** `{}`\n- **Run revision:** r{}\n",
        run_name(run),
        decision.id,
        run.revision
    );
    if failure {
        let checks = checks_failed(&decision.node, decision.about_the_checks);
        let step = || failure_with_visits(run, Some(&decision.node));
        if let Some(summary) = checks.or_else(step) {
            md.push_str(&format!("- {summary}\n"));
        }
    }
    let brief = review_brief(decision);
    md.push_str(&format!(
        "\n**Review** `{}`\n\n",
        brief.question.replace('`', "'")
    ));
    if !brief.plan.is_empty() {
        md.push_str("**The plan**\n\n");
        md.push_str(&code_items(&brief.plan));
        md.push_str("\n**Before you answer**\n\n");
    }
    md.push_str(&code_items(&brief.attention));
    if !brief.choices.is_empty() {
        md.push_str("\n**What happens next**\n\n");
        md.push_str(&code_items(&brief.approval));
        md.push_str(&code_items(&brief.choices));
    }
    if !brief.amounts.is_empty() {
        md.push_str("\n**You can grant**, with the amount after `grant`\n\n");
        md.push_str(&code_items(&brief.amounts));
    }
    if brief.needs_answers || brief.choices.is_empty() {
        md.push_str("\nA mapped reviewer can check the current choices and answer in Yunta.\n");
    } else {
        md.push_str("\nA mapped reviewer can respond on this issue or in Yunta.\n");
        md.push_str(&format!(
            "\n`/yunta decide --decision {} <option>`\n",
            decision.id
        ));
    }
    if decision.open {
        md.push_str(&format!(
            "\nAdd a note with `/yunta note --decision {} <anchor> <text>`.",
            decision.id
        ));
    }

    linked_jira_update(&md, "Review and decide in Yunta", review_link)
}

/// `md` as a comment, with `label` after it as a link when there is a `url`.
pub(crate) fn linked_jira_update(md: &str, label: &str, url: Option<&str>) -> String {
    let footer = url
        .map(|link| format!("\n\n[{label}]({link})"))
        .unwrap_or_default();
    let mut body = truncate_jira_markdown_preserving_fences(
        md,
        JIRA_COMMENT_LIMIT.saturating_sub(footer.len()),
    );
    body.push_str(&footer);
    body
}

fn truncate_jira_markdown_preserving_fences(md: &str, max_bytes: usize) -> String {
    let mut end = md.len().min(max_bytes);
    while end > 0 && !md.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = md.get(..end).unwrap_or("").to_string();
    if let Some(closing) = open_jira_code_fence_closer(&out) {
        let needed = closing.len();
        if max_bytes >= needed {
            let max_with_fence = max_bytes - needed;
            if out.len() > max_with_fence {
                let mut fenced_end = max_with_fence;
                while fenced_end > 0 && !out.is_char_boundary(fenced_end) {
                    fenced_end -= 1;
                }
                out.truncate(fenced_end);
            }
            if let Some(rechecked) = open_jira_code_fence_closer(&out) {
                let final_limit = max_bytes.saturating_sub(rechecked.len());
                if out.len() > final_limit {
                    let mut fenced_end = final_limit;
                    while fenced_end > 0 && !out.is_char_boundary(fenced_end) {
                        fenced_end -= 1;
                    }
                    out.truncate(fenced_end);
                }
                if let Some(final_closer) = open_jira_code_fence_closer(&out) {
                    if out.len() + final_closer.len() <= max_bytes {
                        out.push_str(&final_closer);
                    }
                }
            }
        }
    }
    out
}

fn open_jira_code_fence_closer(md: &str) -> Option<String> {
    let mut open_fence: Option<(char, usize)> = None;
    for raw_line in md.lines() {
        let trimmed = raw_line.trim_start();
        let first = trimmed.chars().next();
        if let Some(ch @ ('`' | '~')) = first {
            let run_len = trimmed.chars().take_while(|c| *c == ch).count();
            if run_len >= 3 {
                let rest = trimmed[run_len..].trim();
                match open_fence {
                    None => {
                        if ch == '~' || !rest.contains('`') {
                            open_fence = Some((ch, run_len));
                        }
                    }
                    Some((open_ch, open_len)) => {
                        if ch == open_ch && run_len >= open_len && rest.is_empty() {
                            open_fence = None;
                        }
                    }
                }
            }
        }
    }
    open_fence.map(|(ch, len)| {
        let mut closer = String::with_capacity(1 + len);
        closer.push('\n');
        for _ in 0..len {
            closer.push(ch);
        }
        closer
    })
}

pub(crate) fn receipt_markdown(receipt: &Receipt) -> String {
    surco_markdown::description(&render_receipt_comment(receipt), JIRA_COMMENT_LIMIT)
}

/// Why an issue is not done although a run of it is: the other runs that are not over.
pub(crate) fn still_going(others: &[RunView]) -> String {
    if others.is_empty() {
        return String::new();
    }
    let runs: Vec<String> = others
        .iter()
        .map(|run| {
            let state = Answerer::Unknown.word_of(&run.status);
            format!("run {} is {state}", run_name(run))
        })
        .collect();
    format!("\n\nThis issue has more work open: {}.", runs.join(", "))
}

/// What there is to say of `run` after an `event` of this kind, or `None` when it no longer holds or
/// somebody chose it.
pub(crate) fn jira_status(run: &RunView, event: &str) -> Option<String> {
    let name = run_name(run);
    match event {
        "run_stopped"
            if run.status == RunStatus::Stopped && !run.decisions.iter().any(|d| d.open) =>
        {
            let reason = run.stop_reason.as_ref()?;
            if matches!(reason, StopReason::Person) {
                return None;
            }
            let mut text = format!(
                "### Yunta run stopped\n\nRun {name} · {}.",
                what_it_does(run)
            );
            if let Some(detail) = failure_with_visits(run, None) {
                text.push_str(&format!("\n\nLast failed step · {detail}"));
            }
            text.push_str("\n\nA reviewer with access can inspect this run and check the available recovery actions.");
            Some(text)
        }
        "run_resumed" if run.status == RunStatus::Running => Some(format!(
            "Yunta run {name} resumed. Verification is still in progress."
        )),
        "merge_queue_merged" => Some(format!(
            "The merge queue merged the pull request for run {name}."
        )),
        "merge_queue_evicted" => Some(format!(
            "The merge queue removed the pull request for run {name}. Review the checks before resubmitting."
        )),
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::adf::markdown_to_adf;
    use serde_json::json;
    use yunta_bridge::domain::document::QuestionsDocument;
    use yunta_bridge::domain::id::RunId;
    use yunta_bridge::domain::visits::RepeatVisits;
    use yunta_bridge::protocol::usage::UsageView;
    use yunta_bridge::render::stories::{
        sample_limit_decision, sample_plan_review_decision, sample_second_failure,
    };

    fn run_of_an_issue() -> RunView {
        serde_json::from_value(json!({
            "id": RunId::example(), "revision": 5, "workflow": "fix", "status": "finished",
            "base_sha": "abc1234", "head_commit": "def5678", "route": {"nodes": []},
            "tasks": [], "decisions": [], "findings": [], "sessions": [], "trees": [],
            "usage": UsageView::default(), "repeat_visits": RepeatVisits::default(),
            "delivery": [], "external_refs": ["jira:acme:PAY-10"],
        }))
        .unwrap()
    }

    /// The comment on `decision`, as Jira takes it.
    fn asked(decision: &DecisionView) -> String {
        markdown_to_adf(&jira_review(decision, &run_of_an_issue(), None)).to_string()
    }

    /// The review shows the plan, the outstanding risk, the proof boundary, what a yes starts and how
    /// far the run goes then, and the route each choice takes.
    /// Reached by: `crates/render/src/plan.rs`, `crates/protocol/src/views.rs`
    #[test]
    fn review_card_shows_the_consequences_without_sharing_private_content() {
        let mut review = sample_plan_review_decision();
        review.questions = Some(QuestionsDocument::example());
        review.notes[0].text = "PRIVATE_NOTE".into();
        let body = asked(&review);
        for line in [
            "Support global pack flag",
            "Undo: ",
            "Document fallback when HOME is unset",
            "implement",
            "1 more time after this",
            "Required answers: 1",
            "proof",
        ] {
            assert!(body.contains(line), "{body}");
        }
        let approval = review.approval.as_ref().unwrap().lines(None);
        assert!(approval.iter().all(|line| body.contains(line)), "{body}");
        assert!(!body.contains("PRIVATE_NOTE"));
        assert!(!body.contains("/yunta decide"));
        let private = "PRIVATE_INPUT";
        review.operation_inputs.insert("id".into(), private.into());
        let restricted = asked(&review);
        assert!(!restricted.contains(private));
        assert!(!restricted.contains("Document fallback when HOME is unset"));
        assert!(!restricted.contains("Support global pack flag"));
        assert!(!approval.iter().any(|line| restricted.contains(line)));
        review.kind = DecisionKind::Failure;
        review.question = "PRIVATE_ERROR".into();
        assert!(!asked(&review).contains("PRIVATE_ERROR"));
    }

    /// Reached by: `crates/domain/src/grant.rs`, `crates/render/src/plan.rs`
    #[test]
    fn a_run_at_its_limit_says_so_with_the_amounts_to_grant() {
        let decision = sample_limit_decision();
        let comment = jira_review(&decision, &run_of_an_issue(), None);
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

    /// A linked failure exposes typed facts only and goes quiet on recovery.
    /// Reached by: `crates/render/src/views.rs`, `crates/protocol/src/views.rs`
    #[test]
    fn failure_review_and_recovery_have_distinct_updates() {
        let mut run = run_of_an_issue();
        let mut decision = sample_plan_review_decision();
        decision.run = run.id.clone();
        decision.kind = DecisionKind::Failure;
        decision.question = "private command output".into();
        run.failures.push(sample_second_failure(&decision.node));
        let address = "https://review.example/case";
        let review = markdown_to_adf(&jira_review(&decision, &run, Some(address))).to_string();
        for required in [
            "command · exit 7 · visited 2 times: failed both times",
            "reviewer",
            address,
        ] {
            assert!(review.contains(required), "{review}");
        }
        assert!(!review.contains("private command output"));
        run.status = RunStatus::Stopped;
        run.stop_reason = Some(StopReason::EngineFault {
            fault_id: "f1".into(),
        });
        let stopped = jira_status(&run, "run_stopped").unwrap();
        assert!(stopped.contains("engine fault") && stopped.contains("exit 7"));
        run.stop_reason = Some(StopReason::Person);
        assert_eq!(jira_status(&run, "run_stopped"), None);
        run.status = RunStatus::Running;
        assert_eq!(jira_status(&run, "run_stopped"), None);
        let resumed = jira_status(&run, "run_resumed").unwrap();
        assert!(resumed.contains("resumed") && !resumed.contains("exit 7"));
    }

    /// The link is what a person needs most of a review, and a code block that the cut leaves open
    /// would show it as code.
    #[test]
    fn a_review_that_is_too_long_keeps_its_link() {
        let address = "https://yunta.example/runs/r1/decisions/d1?lines=1-2&place=overview";
        let code = format!("```rust\n{}\n```", "let x = 1;\n".repeat(4_000));
        for body in ["X".repeat(JIRA_COMMENT_LIMIT + 500), code] {
            let text = linked_jira_update(&body, "Review and decide in Yunta", Some(address));
            assert!(text.len() <= JIRA_COMMENT_LIMIT);
            let link = json!([{ "type": "link", "attrs": { "href": address } }]);
            let adf = markdown_to_adf(&text);
            let last = adf["content"].as_array().unwrap().last().unwrap();
            assert_eq!(last["content"][0]["marks"], link, "{last}");
        }
        let mut review = sample_plan_review_decision();
        review.question = "X".repeat(JIRA_COMMENT_LIMIT + 500);
        let review = jira_review(&review, &run_of_an_issue(), Some(address));
        assert!(review.len() <= JIRA_COMMENT_LIMIT);
        assert!(review.ends_with(&format!("[Review and decide in Yunta]({address})")));
    }
}
