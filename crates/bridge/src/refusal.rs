//! Whether the person who gave a command is told that it is refused, and in which words.
//!
//! A bridge reads a command, and looks for its run, its decision and its agent, before the server
//! judges who wrote it. An item of a tool can be public, so a refusal is told only to somebody who
//! may know its reason: [`Commander::refusal_to_tell`] asks the server who that is.
//!
//! A server with workspaces can also answer with a question, because several of them, or several
//! projects, fit what was asked. Its message names none, as anybody can read what a bridge writes in
//! a public place. [`which_place`] names them, for an answer that only the person reads.

use yunta_protocol::bridges::rule;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::RefusedDestination;

use crate::command::BridgeCommand;
use crate::command_words::quoted;
use crate::connection::Person;
use crate::written_command::{after_yunta, once_for_each, Offered, WrittenCommand, LINE_BREAKS};

/// Whoever wrote a command, as its bridge knows them.
#[derive(Clone)]
pub struct Commander {
    pub person: Person,
    /// Whether the word of the bridge is enough to tell them what became of the command: the tool
    /// knows them as one of the organization's own, and they ask for a new run, which needs no
    /// account in Yunta. The server can know somebody the bridge does not.
    pub vouched: bool,
}

impl Commander {
    /// Says whether they are told that their command is refused, and with what the bridge answers
    /// its tool: `Ok` with the refusal to tell, which makes the delivery a handled one, or the
    /// error to answer with when nobody is told.
    ///
    /// The server refuses to claim a delivery for a person it does not know, who is told nothing
    /// unless the bridge vouches for them, and one it has seen, which was answered. A claimed
    /// delivery applies no command from then on. A person who may not give the command is told
    /// nothing either, and what fails in Yunta itself stays an error, for a tool to send it again.
    /// So does what passes by itself when nobody is told of it.
    ///
    /// The error for a person the server does not know says so, whatever is wrong with the command.
    /// A bridge that can answer them alone tells them with it how their account is linked.
    ///
    /// Trap: a command that uses up its delivery and is refused afterwards reads here as one sent
    /// again. So the server uses a delivery up with what the command records, or after its last
    /// check.
    pub async fn refusal_to_tell(
        &self,
        refused: ProtocolError,
    ) -> Result<ProtocolError, ProtocolError> {
        if !is_about_the_command(&refused) {
            return Err(refused);
        }
        let unknown = match self.person.claim_delivery().await {
            Ok(()) => return Ok(refused),
            Err(unknown) if unknown.code == ErrorCode::Forbidden => unknown,
            Err(unclaimed) => return Err(or_unavailable(unclaimed)),
        };
        if self.vouched {
            let has_workspaces = self.person.bridge().has_workspaces().await;
            if !has_workspaces.map_err(or_unavailable)? {
                return Ok(refused);
            }
        }
        Err(if passes_by_itself(&refused) {
            or_unavailable(refused)
        } else {
            unknown
        })
    }
}

/// Why a command does nothing to a run of a server with workspaces, for a bridge that shows the runs
/// of teams nowhere, because more people read its tool than work in the team. The server would take
/// it: a person can command from a bridge the runs they can open.
#[must_use]
pub fn runs_of_teams() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Refused,
        Some("runs_of_teams"),
        "The runs of this server belong to teams, so a command written here cannot reach them.",
    )
    .with_fix("Open the run in Yunta.")
}

/// Why `/yunta status` says nothing, for a bridge whose answers more people read than whoever wrote
/// the command: what a run used is not for all of them.
#[must_use]
pub fn status_is_private() -> ProtocolError {
    ProtocolError::refused(
        "status_is_private",
        "Everybody here would read the answer, and it says what the run used.",
    )
    .with_fix("Open the run in Yunta.")
}

/// What the person who wrote `command` reads of its `refusal`, in the words of `refused`, which
/// writes a command and why it is refused. A `/yunta run` that several places refused has a reason in
/// each, unless they are places of teams, which only the answer to the person can name.
#[must_use]
pub fn refusal_in_words(
    command: &str,
    refusal: &ProtocolError,
    refused: impl Fn(&str, &ProtocolError) -> String,
) -> String {
    let places = RefusedDestination::of_refusal(refusal);
    if places.len() > 1 && places.iter().all(|place| place.workspace.is_none()) {
        let words = match WrittenCommand::read(command).map(|written| written.command) {
            Ok(BridgeCommand::Run(asked)) => asked.words,
            _ => None,
        };
        return in_each_place(&places, words.as_deref(), refused);
    }
    let Some(Place { flag, what, .. }) = Place::asked_by(refusal) else {
        return refused(command, refusal);
    };
    let question = refusal
        .clone()
        .with_problem(format!("Several {what}s can take this."))
        .with_fix(format!("Name the one you mean with `{flag}`."));
    refused(command, &question)
}

/// What the person who wrote `command` is asked when its `refusal` says that several workspaces, or
/// several projects, can take it: their own command once for each, to send again as it is. `None`
/// when it says anything else.
///
/// It names teams and projects of the organization, so it is only for an answer that nobody else
/// reads.
#[must_use]
pub fn which_place(command: &str, refusal: &ProtocolError) -> Option<String> {
    let Place { flag, what, ids } = Place::asked_by(refusal)?;
    let line = after_yunta(command).trim();
    let (verb, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let offered: Vec<_> = ids
        .iter()
        .map(|id| Offered {
            name: format!("`{id}`"),
            flag: format!("{flag} {}", quoted(id)),
        })
        .collect();
    Some(once_for_each(
        &format!("Several {what}s can take this, so nothing was sent."),
        what,
        &format!("/yunta {verb}"),
        Some(rest).filter(|rest| !rest.contains(LINE_BREAKS)),
        &offered,
    ))
}

/// The places that fit a command, one of which its writer has to name.
struct Place {
    flag: &'static str,
    what: &'static str,
    ids: Vec<String>,
}

impl Place {
    fn asked_by(refusal: &ProtocolError) -> Option<Self> {
        let (flag, what, listed) = match refusal.rule.as_deref()? {
            rule::WORKSPACE_REQUIRED => ("--workspace", "workspace", "workspaces"),
            rule::PROJECT_REQUIRED => ("--project", "project", "projects"),
            _ => return None,
        };
        let ids = refusal.data.get(listed)?.as_array()?.iter();
        let ids = ids.filter_map(|id| id.as_str().map(str::to_owned));
        Some(Self {
            flag,
            what,
            ids: ids.collect(),
        })
    }
}

/// Why each of `places` refused its work, one after the other in the words of `refused`, with the
/// command that asks for the same work there and nowhere else.
pub(crate) fn in_each_place(
    places: &[RefusedDestination],
    asked: Option<&str>,
    refused: impl Fn(&str, &ProtocolError) -> String,
) -> String {
    let of_place = |place: &RefusedDestination| {
        let (workflow, project) = (quoted(&place.workflow), quoted(&place.project));
        let mut command = format!("/yunta run {workflow} --project {project}");
        if let Some(asked) = asked {
            command.push(' ');
            command.push_str(&quoted(asked));
        }
        refused(&command, &for_a_person(&place.error))
    };
    let mut told: Vec<_> = places.iter().map(of_place).collect();
    // Places read the same when the command and the reason are kept from who reads.
    told.dedup();
    told.join("\n")
}

/// `refused` as a person reads it beside what became of the work in other places. What is not about
/// the command has a sentence of its own, because its message is for whoever runs Yunta.
fn for_a_person(refused: &ProtocolError) -> ProtocolError {
    if is_about_the_command(refused) {
        return refused.clone();
    }
    match refused.code {
        ErrorCode::Forbidden => ProtocolError::new(
            refused.code,
            refused.rule.as_deref(),
            "You or this bridge cannot start work there.",
        ),
        _ => ProtocolError::new(
            refused.code,
            refused.rule.as_deref(),
            "Yunta cannot take it now.",
        )
        .with_fix("If nothing starts in a few minutes, send this command."),
    }
}

/// Whether what was `refused` can be had by asking for it again later: Yunta is away, or gives no more
/// at the moment.
#[must_use]
pub fn is_for_later(refused: &ProtocolError) -> bool {
    refused.code == ErrorCode::Unavailable || passes_by_itself(refused)
}

/// Whether the reason of `refused` passes by itself, because too many runs are at work or too much
/// was asked for just now.
pub(crate) fn passes_by_itself(refused: &ProtocolError) -> bool {
    refused.code == ErrorCode::Refused
        && matches!(
            refused.rule.as_deref(),
            Some("parallel_runs" | "rate_limited")
        )
}

/// `refused` as a tool is answered that sends an event again: `unavailable` when the reason passes
/// by itself. Any other as it is.
pub(crate) fn or_unavailable(refused: ProtocolError) -> ProtocolError {
    if passes_by_itself(&refused) {
        refused.with_code(ErrorCode::Unavailable)
    } else {
        refused
    }
}

/// Whether `refused` says what is wrong with the command or its run. Not a refusal of the person,
/// nor a failure of Yunta itself.
///
/// `forbidden` is the code of a person who may not, and also of the rules an organization has for
/// everybody: which packs a run may come from, and whether a bridge brings approvals.
fn is_about_the_command(refused: &ProtocolError) -> bool {
    match refused.code {
        ErrorCode::Invalid | ErrorCode::NotFound | ErrorCode::Conflict | ErrorCode::Refused => true,
        ErrorCode::Forbidden => matches!(
            refused.rule.as_deref(),
            Some(
                "packs_publisher_denied"
                    | "packs_require_signature"
                    | rule::TRUSTED_IDENTITY_MAPPING
            )
        ),
        ErrorCode::Unauthenticated
        | ErrorCode::Unavailable
        | ErrorCode::Incompatible
        | ErrorCode::Internal => false,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::written_command::written_command;

    #[test]
    fn only_a_refusal_of_the_command_or_of_its_run_is_told() {
        let told = |code, rule| is_about_the_command(&ProtocolError::new(code, Some(rule), ""));
        for (code, rule) in [
            (ErrorCode::Invalid, "unknown_provider"),
            (ErrorCode::NotFound, "run_not_found"),
            (ErrorCode::Conflict, "decision_already_resolved"),
            (ErrorCode::Refused, "parallel_runs"),
            (ErrorCode::Forbidden, "packs_publisher_denied"),
            (ErrorCode::Forbidden, "packs_require_signature"),
            (ErrorCode::Forbidden, rule::TRUSTED_IDENTITY_MAPPING),
        ] {
            assert!(told(code, rule), "{rule} is not about the person");
        }
        for (code, rule) in [
            (ErrorCode::Forbidden, "role_denied"),
            (ErrorCode::Forbidden, "gate_approver_denied"),
            (ErrorCode::Forbidden, rule::ACCOUNT_NOT_LINKED),
            (ErrorCode::Unauthenticated, "token_expired"),
            (ErrorCode::Unavailable, "store_busy"),
            (ErrorCode::Incompatible, "store_version"),
            (ErrorCode::Internal, "store"),
        ] {
            assert!(!told(code, rule), "{rule} is not about the command");
        }
    }

    /// The names of teams and of projects are for whoever may know them: a public answer says the
    /// flag alone, and a private one gives the command for each place.
    /// Reached by: `crates/server/src/dispatch/routing.rs`, `crates/render/src/plan.rs`
    #[test]
    fn a_question_names_its_places_only_where_nobody_else_reads() {
        let refused = |command: &str, error: &ProtocolError| {
            yunta_render::plan::lines_after_command(command, Err(error)).join("\n")
        };
        let question = |rule, listed: &str| {
            let places = json!({ listed: ["payments", "web shop"] });
            ProtocolError::new(ErrorCode::Invalid, Some(rule), "payments or web shop")
                .with_data(places)
        };
        let of_teams = question(rule::WORKSPACE_REQUIRED, "workspaces");
        let command = "/yunta run fix the 'login page'";
        assert_eq!(
            refusal_in_words(command, &of_teams, refused),
            "invalid: /yunta run fix the 'login page'\n\
             Several workspaces can take this.\n\
             fix: Name the one you mean with `--workspace`."
        );
        let private = which_place(command, &of_teams).unwrap();
        assert_eq!(
            private,
            "Several workspaces can take this, so nothing was sent. Send it again for the \
             workspace you mean:\n\
             \n- `payments`: `/yunta run --workspace payments fix the 'login page'`\
             \n- `web shop`: `/yunta run --workspace 'web shop' fix the 'login page'`"
        );
        assert_eq!(written_command(&private), None);

        let of_projects = question(rule::PROJECT_REQUIRED, "projects");
        let public = refusal_in_words("/yunta run", &of_projects, refused);
        assert_eq!(
            public,
            "invalid: /yunta run\nSeveral projects can take this.\nfix: Name the one you mean with `--project`."
        );
        let private = which_place("/yunta run", &of_projects).unwrap();
        assert!(
            private.contains(": `/yunta run --project payments`"),
            "{private}"
        );
        // A line break would end the code of the command, so it is asked for by its flag.
        let private = which_place("run one\ntwo", &of_projects).unwrap();
        assert!(private.contains(": `--project payments`"), "{private}");

        let other = question("workspace_access", "workspaces");
        assert_eq!(which_place(command, &other), None);
        let told = refusal_in_words(command, &other, refused);
        assert_eq!(
            told,
            "invalid: /yunta run fix the 'login page'\npayments or web shop"
        );
    }
}
