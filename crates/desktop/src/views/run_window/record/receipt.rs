//! What the run signs about what it delivered, and whether the record still says the same.

use gpui::SharedString;
use yunta_domain::document::Receipt;
use yunta_domain::relay::{conversations, Figure};
use yunta_protocol::views::RunView;
use yunta_render::run_window::record::{
    accepted_says, diagnostic_of, receipt_covers, ReceiptStanding, NO_RECEIPT, RECEIPT_COMES,
    VERIFYING,
};
use yunta_render::run_window::Action;

use super::on_the_clock;
use crate::inbox::ReceiptCheck;
use crate::views::run_window::evidence::{read, Desk};
use crate::views::run_window::paint::relay::heard;
use crate::views::run_window::piece::{Does, Mark, Piece, Telling, Voice, Who, SECTION};
use crate::views::run_window::thread::talk::printed;

pub(super) fn receipt(tell: &mut Telling, desk: &mut Desk, run: &RunView) {
    if run.receipt.is_none() {
        tell.heading("none", SECTION, NO_RECEIPT);
        tell.say("none/say", 4., Voice::Body, RECEIPT_COMES);
        let again = Does::Act(Action::Open);
        tell.buttons("none/again", 8., vec![("Check again".into(), again)]);
        return;
    }
    let check = desk.store.inbox.check(run);
    let (standing, reasons) = match check {
        None => (ReceiptStanding::NotVerified, None),
        Some(ReceiptCheck::Checking) => (ReceiptStanding::Checking, None),
        Some(ReceiptCheck::Verified) => (ReceiptStanding::Verified, None),
        Some(ReceiptCheck::Unavailable(why)) => (ReceiptStanding::Unavailable, Some(why)),
        Some(ReceiptCheck::Failed(why)) => (ReceiptStanding::Failed, Some(why)),
    };
    let mark = match standing {
        ReceiptStanding::NotVerified => None,
        ReceiptStanding::Checking => Some(Mark::Working),
        ReceiptStanding::Verified => Some(Mark::Done),
        ReceiptStanding::Unavailable | ReceiptStanding::Failed => Some(Mark::Failed),
    };
    let words = standing.says().into();
    tell.put("verdict", SECTION, Piece::Verdict { mark, words });
    let held = read(tell, Some(&tell.screen.shelf.receipt), "the receipt");
    if let Some(receipt) = &held {
        let issued = on_the_clock(receipt.created_at);
        let about = format!("{} · {issued}", receipt_covers(receipt));
        tell.say("about", 4., Voice::Body, about);
    }
    tell.say("verifying", 4., Voice::Soft, VERIFYING);
    if let Some(explains) = standing.explains() {
        tell.say("explains", 8., explains.tone.into(), explains.text);
    }
    if let Some(reasons) = reasons {
        let says = readable_diagnostic(reasons);
        tell.say("reasons", 6., Voice::Body, says);
    }
    let json = held.as_deref().and_then(|receipt| {
        // best-effort: what the daemon sent as JSON is written as JSON again.
        serde_json::to_string_pretty(receipt).ok()
    });
    let mut acts = Vec::new();
    if let Some(label) = standing.button() {
        acts.push((label.into(), Does::VerifyReceipt));
    }
    if let Some(reasons) = reasons {
        let words = diagnostic_of(run, reasons);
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
    let accepted = receipt.accepted_without_evidence.iter();
    let accepted = accepted.map(|one| accepted_says(one).into());
    tell.items("accepted", "Accepted without evidence", accepted, false);
    models(tell, &receipt);
    super::details::audited(tell, run);
    tell.heading("json", SECTION, "Its digest and its JSON");
    let digest = readable_diagnostic(&receipt.log_digest.to_string());
    tell.say("digest", 4., Voice::Soft, digest);
    printed(tell, "json/text", &json, 6.);
}

/// The models that worked in the run, each figure once: many sessions run the same ones.
fn models(tell: &mut Telling, receipt: &Receipt) {
    let mut figures: Vec<Figure> = Vec::new();
    for conversation in conversations(&receipt.sessions) {
        let figure = conversation.figure();
        if !figures.contains(&figure) {
            figures.push(figure);
        }
    }
    for (at, figure) in figures.into_iter().enumerate() {
        if at == 0 {
            tell.heading("models", SECTION, "Models");
        }
        let who = Who {
            before: SharedString::default(),
            titles: false,
            after: figure.label().unwrap_or_default().to_string().into(),
            heard: heard(&figure).into(),
            figure,
        };
        tell.put(&format!("models/{at}"), 4., Piece::Who(Box::new(who)));
    }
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
