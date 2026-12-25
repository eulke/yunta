//! What the run signs about what it delivered, and whether the record still says the same.

use yunta_domain::document::Receipt;
use yunta_protocol::views::RunView;
use yunta_render::run_window::Action;

use super::on_the_clock;
use crate::inbox::ReceiptCheck;
use crate::views::run_window::evidence::{read, Desk};
use crate::views::run_window::piece::{Does, Mark, Piece, Telling, Voice, SECTION};
use crate::views::run_window::thread::talk::printed;

/// What a receipt that does not match its log is worth, and what to look at first.
const KEEP_AS_UNVERIFIED: &str = "Keep it as unverified. A change of the format of the events \
                                  also breaks the match, so compare what it recorded, and the \
                                  version that issued it, before you conclude anything.";

pub(super) fn receipt(tell: &mut Telling, desk: &mut Desk, run: &RunView) {
    if run.receipt.is_none() {
        tell.heading("none", SECTION, "No receipt yet");
        let says = "The run issues one when it delivers.";
        tell.say("none/say", 4., Voice::Body, says);
        let again = Does::Act(Action::Open);
        tell.buttons("none/again", 8., vec![("Check again".into(), again)]);
        return;
    }
    let check = desk.store.inbox.check(run);
    let (mark, words) = match check {
        None => (None, "Not verified on this machine yet"),
        Some(ReceiptCheck::Checking) => (Some(Mark::Working), "Verifying the receipt…"),
        Some(ReceiptCheck::Verified) => (Some(Mark::Done), "Verified receipt"),
        Some(ReceiptCheck::Unavailable(_)) => (Some(Mark::Failed), "Could not verify the receipt"),
        Some(ReceiptCheck::Failed(_)) => (Some(Mark::Failed), "The receipt does not verify"),
    };
    let words = words.into();
    tell.put("verdict", SECTION, Piece::Verdict { mark, words });
    let held = read(tell, Some(&tell.screen.shelf.receipt), "the receipt");
    if let Some(receipt) = &held {
        tell.say("about", 4., Voice::Body, about(receipt));
    }
    let says = "Verifying compares what it recorded with the history of the run up to that event.";
    tell.say("verifying", 4., Voice::Soft, says);
    let mut diagnostic = None;
    match check {
        Some(ReceiptCheck::Failed(reasons)) => {
            tell.say("keep", 8., Voice::Bad, KEEP_AS_UNVERIFIED);
            tell.say("reasons", 6., Voice::Body, readable_diagnostic(reasons));
            diagnostic = Some(reasons);
        }
        Some(ReceiptCheck::Unavailable(reason)) => {
            tell.say("reasons", 8., Voice::Bad, readable_diagnostic(reason));
            let says = "Check the connection and verify it again.";
            tell.say("keep", 4., Voice::Soft, says);
            diagnostic = Some(reason);
        }
        _ => {}
    }
    let json = held.as_deref().and_then(|receipt| {
        // best-effort: what the daemon sent as JSON is written as JSON again.
        serde_json::to_string_pretty(receipt).ok()
    });
    let mut acts = Vec::new();
    if matches!(
        check,
        None | Some(ReceiptCheck::Failed(_) | ReceiptCheck::Unavailable(_))
    ) {
        let label = if check.is_none() {
            "Verify"
        } else {
            "Verify again"
        };
        acts.push((label.into(), Does::VerifyReceipt));
    }
    if let Some(reason) = diagnostic {
        let words = words_of_the_diagnostic(run, reason);
        acts.push(("Copy diagnostic".into(), Does::Copy(words)));
    }
    if let Some(receipt) = &held {
        let digest = receipt.log_digest.to_string();
        acts.push(("Copy digest".into(), Does::Copy(digest)));
    }
    if let Some(json) = &json {
        acts.push(("Copy JSON".into(), Does::Copy(json.clone())));
        acts.push(("Download…".into(), Does::SaveReceipt(json.clone())));
    }
    tell.buttons("acts", 10., acts);
    let (Some(receipt), Some(json)) = (held, json) else {
        return;
    };
    let accepted = receipt.accepted_without_evidence.iter().map(|one| {
        let says = [
            one.node.as_str(),
            &one.criterion,
            &one.reason,
            &one.accepted_by,
        ];
        says.join(" · ").into()
    });
    tell.items("accepted", "Accepted without evidence", accepted, false);
    super::details::audited(tell, run);
    tell.heading("json", SECTION, "Its digest and its JSON");
    let digest = readable_diagnostic(&receipt.log_digest.to_string());
    tell.say("digest", 4., Voice::Soft, digest);
    printed(tell, "json/text", &json, 6.);
}

fn about(receipt: &Receipt) -> String {
    let commit = receipt.delivered_commit.as_ref();
    let commit = commit.map(|commit| format!("Commit {commit} · "));
    format!(
        "{}through event {} · {}",
        commit.unwrap_or_default(),
        receipt.through.get(),
        on_the_clock(receipt.created_at),
    )
}

fn words_of_the_diagnostic(run: &RunView, reason: &str) -> String {
    format!("Run {} · receipt\n{reason}", run.id)
}

/// `text` with its long hashes in groups: a line breaks at a space, and a hash has none.
fn readable_diagnostic(text: &str) -> String {
    /// The digits of a group: four of them make a hash, and one fits the narrowest pane.
    const GROUP: usize = 16;
    let mut count = 0;
    let mut result = String::new();
    for letter in text.chars() {
        if letter.is_ascii_hexdigit() {
            if count == GROUP {
                result.push(' ');
                count = 0;
            }
            count += 1;
        } else {
            count = 0;
        }
        result.push(letter);
    }
    result
        .replace("recorded `", "\nRecorded `")
        .replace(", recomputed `", "\nRecomputed `")
}

#[cfg(test)]
mod tests {
    use super::readable_diagnostic;

    #[test]
    fn diagnostic_separates_both_log_digests_and_wraps_long_hex_values() {
        let saved = "abcd".repeat(16);
        let checked = "1234".repeat(16);
        let text = readable_diagnostic(&format!(
            "receipt `log_digest` mismatch: recorded `{saved}`, recomputed `{checked}`"
        ));
        assert!(text.contains("\nRecorded `abcdabcdabcdabcd "));
        assert!(text.contains("\nRecomputed `1234123412341234 "));
        assert!(text.replace(' ', "").contains(&saved));
        assert!(text.replace(' ', "").contains(&checked));
        assert_eq!(readable_diagnostic("Disconnected"), "Disconnected");
    }
}
