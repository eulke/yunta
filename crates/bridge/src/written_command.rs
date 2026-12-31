//! A `/yunta` command as a person wrote it, and the run it goes to.
//!
//! An item of a tool, or a channel of a chat, can have a run in each of several projects. A command
//! that names no run goes by what the runs are doing: `stop` means one that works or waits, `resume`
//! one that stopped, `decide` the one that waits for the answer. When several fit, nothing is sent:
//! the person gets a question with their own command once per run. Taking the newest run instead
//! would send an answer or a message to work the person did not mean, and nobody would see it.
//!
//! [`Person::choose_run`] asks the server for the runs of an item and chooses. A bridge that knows
//! the runs some other way gives them to [`Person::choose_among`]. Either way it is the bridge that
//! sends the command and gives the question.

use yunta_domain::breakdown::counted;
use yunta_domain::event::RunStatus;
use yunta_domain::id::{RunId, RunRef, RunRefMatch};
use yunta_domain::mark::Answerer;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::views::RunView;

use crate::command::{parse, BridgeCommand};
use crate::command_words;
use crate::connection::Person;
use crate::refusal::or_unavailable;

/// Where Markdown ends a line, also at a carriage return by itself.
pub(crate) const LINE_BREAKS: [char; 2] = ['\n', '\r'];

/// The flag that names the run of a command.
const RUN_FLAG: &str = "--run";

/// Bytes of a question that repeats the command for each run. The tools that take the least take
/// some 32,000 characters in a comment, and a bridge adds its own mark after the question.
const LONGEST_QUESTION: usize = 30_000;

/// The command `body` gives, as the person wrote it: the first line outside a code fence that is
/// `/yunta` or starts with it. `None` when there is none. Not whether anybody can read it, which
/// [`WrittenCommand::read`] says.
///
/// A line ends where Markdown ends it: an answer repeats the command inside inline code, and what
/// comes after a line break would be the bridge's own words.
#[must_use]
pub fn written_command(body: &str) -> Option<&str> {
    let mut in_fence = false;
    body.split(LINE_BREAKS).map(str::trim).find(|line| {
        if line.starts_with("```") || line.starts_with("~~~") {
            in_fence = !in_fence;
            return false;
        }
        let rest = line.strip_prefix("/yunta");
        !in_fence && rest.is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t']))
    })
}

/// What follows `/yunta` in a line that [`written_command`] found, or `written` itself when a tool
/// gives the command without its name.
pub(crate) fn after_yunta(written: &str) -> &str {
    written.strip_prefix("/yunta").unwrap_or(written)
}

/// Whether `written`, a command with its `/yunta` or without it, asks for a new run, also when the
/// rest of it cannot be read.
#[must_use]
pub fn asks_for_a_run(written: &str) -> bool {
    after_yunta(written).split_whitespace().next() == Some("run")
}

/// `lines` as a Markdown list of code, for a comment. Code keeps a name in them from calling a
/// person or opening a link.
#[must_use]
pub fn code_items(lines: &[String]) -> String {
    lines
        .iter()
        .map(|line| format!("- `{}`\n", line.replace('`', "'")))
        .collect()
}

/// A command as a person wrote it, with the run they named, if any.
/// Not [`BridgeCommand`], which says what to do and not to which run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrittenCommand {
    pub command: BridgeCommand,
    /// The id of a run or its last characters. A place that belongs to one run, as a thread of a
    /// chat can, refuses a command that has it: it would reach another run unseen.
    pub run: Option<String>,
    /// What follows `/yunta`, without the flag that names a run, for a question to repeat. `None`
    /// when a question cannot: a line break ends inline code, and more people can read the question
    /// than a private command.
    line: Option<String>,
}

/// Where a command goes among the runs of its item or its channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunChoice {
    Run(RunId),
    /// Nothing is sent, and the person gets this question.
    Ask(RunQuestion),
}

/// What a person gets when their command does not say which of several runs it means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunQuestion {
    /// Why nothing was sent: `several_runs` or `unknown_run`.
    pub reason: &'static str,
    /// Markdown, with the command to send for each run.
    pub text: String,
}

impl WrittenCommand {
    /// Reads `written`, the line that [`written_command`] found, or a command that a tool gives
    /// without its `/yunta`.
    pub fn read(written: &str) -> Result<Self, ProtocolError> {
        let line = after_yunta(written);
        let (run, command) = parse(line)?;
        if run.is_some() && matches!(command, BridgeCommand::Run(_)) {
            return Err(ProtocolError::invalid(
                "unsupported_run_flag",
                "`/yunta run` starts a new run and does not accept `--run`.",
            )
            .with_fix("Remove `--run` to start a new run."));
        }
        Ok(Self {
            command,
            run,
            line: Some(command_words::without_run(line)).filter(|line| !line.contains(LINE_BREAKS)),
        })
    }

    /// The same command, whose words no question repeats.
    #[must_use]
    pub fn in_private(self) -> Self {
        Self { line: None, ..self }
    }

    /// Chooses among `runs`, those of the item or the channel in any order. `None` when there is
    /// none.
    ///
    /// With no run the command fits, it goes to the newest one and the server says why that run
    /// cannot take it.
    fn choose_run(&self, runs: &[RunView]) -> Option<RunChoice> {
        let mut runs: Vec<&RunView> = runs.iter().collect();
        runs.sort_by(|a, b| b.id.cmp(&a.id));
        let newest = runs.first()?;
        let fitting: Vec<&RunView> = runs.iter().copied().filter(|run| self.fits(run)).collect();
        if let Some(named) = &self.run {
            let ids = runs.iter().map(|run| run.id.clone());
            let found = RunRef::parse(named).map(|named| named.resolve_unique(ids));
            if let Ok(RunRefMatch::Unique(run)) = found {
                return Some(RunChoice::Run(run));
            }
            let opening =
                "The `--run` of this command names none of the runs here, so nothing was sent.";
            let offered = if fitting.is_empty() { &runs } else { &fitting };
            return Some(RunChoice::Ask(RunQuestion {
                reason: "unknown_run",
                text: self.question(opening, offered),
            }));
        }
        Some(match fitting.as_slice() {
            [] => RunChoice::Run(newest.id.clone()),
            [only] => RunChoice::Run(only.id.clone()),
            several => {
                let fit = counted(several.len(), "run", "runs");
                let opening = format!("{fit} can take this command, so nothing was sent.");
                RunChoice::Ask(RunQuestion {
                    reason: "several_runs",
                    text: self.question(&opening, several),
                })
            }
        })
    }

    /// Whether the state of `run` is one this command acts on.
    fn fits(&self, run: &RunView) -> bool {
        match &self.command {
            BridgeCommand::Decide { decision, .. } | BridgeCommand::Note { decision, .. } => {
                (run.decisions.iter()).any(|held| match decision {
                    Some(decision) => held.id == *decision,
                    None => held.asks_person(),
                })
            }
            BridgeCommand::Stop => run.status.is_live(),
            BridgeCommand::Resume { .. } => run.status == RunStatus::Stopped,
            // Words sent to the wrong run make an agent do the wrong thing, so `say` counts every
            // run that is not over, also those with no agent at work.
            BridgeCommand::Say { .. }
            | BridgeCommand::Status
            | BridgeCommand::Close
            | BridgeCommand::Grant { .. } => !run.status.is_final(),
            BridgeCommand::Run(_) => false,
        }
    }

    fn question(&self, opening: &str, runs: &[&RunView]) -> String {
        let offered: Vec<_> = runs
            .iter()
            .map(|run| {
                let state = Answerer::Unknown.word_of(&run.status);
                Offered {
                    name: format!("{} is {state}", run_name(run)),
                    flag: format!("{RUN_FLAG} {}", run.id.short_id()),
                }
            })
            .collect();
        once_for_each(opening, "run", "/yunta", self.line.as_deref(), &offered)
    }
}

/// One of the things a command can mean.
pub(crate) struct Offered {
    /// How the person tells it from the others.
    pub(crate) name: String,
    /// The flag that says it is this one.
    pub(crate) flag: String,
}

/// `opening`, and for each thing `offered` the command that means it: `start`, its flag and `rest`.
/// Without a `rest`, or when it is too long to repeat, each has its flag alone. `what` is the word
/// for one of the things.
///
/// Each command stands inside its line and not at the start of one, where a bridge that reads its
/// own comment back would take it for a person's.
pub(crate) fn once_for_each(
    opening: &str,
    what: &str,
    start: &str,
    rest: Option<&str>,
    offered: &[Offered],
) -> String {
    let list = |ask: &str, command: &dyn Fn(&str) -> String| {
        let mut text = format!("{opening} {ask}\n");
        for Offered { name, flag } in offered {
            text.push_str(&format!("\n- {name}: {}", code(&command(flag))));
        }
        text
    };
    let whole = rest.map(|rest| {
        let ask = format!("Send it again for the {what} you mean:");
        list(&ask, &|flag| {
            format!("{start} {flag} {rest}").trim_end().to_owned()
        })
    });
    let whole = whole.filter(|whole| whole.len() <= LONGEST_QUESTION);
    whole.unwrap_or_else(|| {
        let ask =
            format!("Send it again with the flag of the {what} you mean, right after `{start}`:");
        list(&ask, &str::to_owned)
    })
}

impl Person {
    /// Where `command` of theirs goes among the runs of the items any of `references` names, of
    /// which they see those they may. `None` when there is none.
    pub async fn choose_run(
        &self,
        command: &WrittenCommand,
        references: impl IntoIterator<Item = String>,
    ) -> Result<Option<RunChoice>, ProtocolError> {
        let runs = self.runs_of(references).await?;
        self.choose_among(command, &runs).await
    }

    /// Where `command` of theirs goes among `runs`, in any order. `None` when there is none.
    ///
    /// A question is the last word about its command, so it uses up the delivery. Sent again when
    /// fewer runs are left, the command would fit one of them, which its writer did not choose.
    pub async fn choose_among(
        &self,
        command: &WrittenCommand,
        runs: &[RunView],
    ) -> Result<Option<RunChoice>, ProtocolError> {
        let choice = command.choose_run(runs);
        if matches!(choice, Some(RunChoice::Ask(_))) {
            self.claim_delivery().await.map_err(or_unavailable)?;
        }
        Ok(choice)
    }
}

/// How a comment on an item names a run: its short id, its project and its workflow, because the
/// item can have a run in another project.
#[must_use]
pub fn run_name(run: &RunView) -> String {
    let project = run.project.as_ref().map(|project| format!("`{project}`, "));
    format!(
        "`{}` ({}`{}`)",
        run.id.short_id(),
        project.unwrap_or_default(),
        run.workflow
    )
}

/// `text` as inline code, inside more backticks than it holds together.
pub(crate) fn code(text: &str) -> String {
    let held = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(held + 1);
    if held == 0 {
        format!("{fence}{text}{fence}")
    } else {
        format!("{fence} {text} {fence}")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use yunta_domain::id::DecisionId;
    use yunta_domain::visits::RepeatVisits;
    use yunta_protocol::usage::UsageView;

    /// A run of an item: its project, its status and its decisions, each with whether it is open.
    pub(crate) type Of<'a> = (&'a str, RunStatus, &'a [(&'a DecisionId, bool)]);

    /// The runs of an item, oldest first.
    pub(crate) fn runs(of: &[Of]) -> Vec<RunView> {
        let run = |(place, (project, status, decisions)): (usize, &Of)| {
            let decision = |(id, open): &(&DecisionId, bool)| json!({"id": id, "kind": "gate", "node": "approve", "open": open, "note_count": 0});
            let decisions: Vec<_> = decisions.iter().map(decision).collect();
            serde_json::from_value(json!({
                "id": id(place), "revision": 1, "workflow": "yunta/fix", "status": status,
                "base_sha": "", "head_commit": "", "route": {"nodes": []}, "tasks": [],
                "decisions": decisions, "findings": [], "sessions": [], "trees": [],
                "usage": UsageView::default(), "repeat_visits": RepeatVisits::default(),
                "delivery": [], "project": project,
            }))
            .unwrap()
        };
        of.iter().enumerate().map(run).collect()
    }

    fn id(place: usize) -> RunId {
        RunId::parse(format!("01JGT5Z0Q7W8E9R4F2K9QA00{place:02}")).unwrap()
    }

    fn read(comment: &str) -> WrittenCommand {
        WrittenCommand::read(written_command(comment).unwrap()).unwrap()
    }

    fn goes_to(run: &RunId) -> Option<RunChoice> {
        Some(RunChoice::Run(run.clone()))
    }

    /// The commands a question offers, one per line of a run.
    fn offered(choice: &Option<RunChoice>, reason: &str) -> Vec<String> {
        let Some(RunChoice::Ask(question)) = choice else {
            panic!("no question: {choice:?}");
        };
        assert_eq!(question.reason, reason);
        let lines = question.text.lines().filter(|line| line.starts_with("- "));
        lines
            .map(|line| {
                let (_, command) = line.split_once(": ").unwrap();
                command.trim_matches('`').trim().to_owned()
            })
            .collect()
    }

    #[test]
    fn a_command_is_a_line_of_its_own_outside_a_code_fence() {
        for (comment, expected) in [
            ("Looks good to me!", None),
            ("Hi\n/yunta stop\nThanks", Some("/yunta stop")),
            ("  /yunta\tstop ", Some("/yunta\tstop")),
            ("/yunta", Some("/yunta")),
            ("Send /yunta stop", None),
            ("/yuntas stop", None),
            ("Example:\n```\n/yunta stop\n```\nNormal words.", None),
            ("~~~\n/yunta stop\n~~~\n/yunta close", Some("/yunta close")),
        ] {
            assert_eq!(written_command(comment), expected, "{comment:?}");
        }
        for (written, asks) in [
            ("/yunta run", true),
            ("run fix 'unclosed", true),
            ("/yunta running", false),
            ("/yunta say run", false),
            ("/yunta", false),
        ] {
            assert_eq!(asks_for_a_run(written), asks, "{written}");
        }
    }

    /// Without `--run`, a command goes to the one run of the item whose state it acts on, asks when
    /// several fit and goes to the newest when none does.
    #[test]
    fn a_command_goes_by_what_the_runs_of_the_item_are_doing() {
        use RunStatus::{Closed, Finished, Held, Running, Stopped, Waiting};
        let (first, second) = (
            DecisionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap(),
            DecisionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FAW").unwrap(),
        );
        let decide = format!("/yunta decide --decision {first} approve");
        let note = format!("/yunta note --decision {first} plan Keep it small");

        let at_work = runs(&[
            ("shop", Waiting, &[(&first, true)]),
            ("mobile", Running, &[(&second, false)]),
            ("api", Stopped, &[]),
            ("web", Finished, &[]),
        ]);
        let shop_and_mobile = vec![id(1), id(0)];
        let not_over = vec![id(2), id(1), id(0)];
        for (line, expected) in [
            ("/yunta decide approve", vec![id(0)]),
            ("/yunta note plan Keep it small", vec![id(0)]),
            (&decide, vec![id(0)]),
            (&note, vec![id(0)]),
            ("/yunta resume", vec![id(2)]),
            ("/yunta stop", shop_and_mobile),
            ("/yunta say hold on", not_over.clone()),
            ("/yunta status", not_over.clone()),
            ("/yunta close", not_over.clone()),
            ("/yunta grant 50000", not_over),
        ] {
            let choice = read(line).choose_run(&at_work);
            if let [only] = expected.as_slice() {
                assert_eq!(choice, goes_to(only), "{line}");
                continue;
            }
            let named = offered(&choice, "several_runs");
            let named: Vec<_> = named.iter().map(|line| read(line)).collect();
            let answers: Vec<_> = named
                .iter()
                .map(|named| named.choose_run(&at_work))
                .collect();
            let expected: Vec<_> = expected.iter().map(goes_to).collect();
            assert_eq!(answers, expected, "{line}");
        }

        let until_a_day = runs(&[("shop", Held, &[]), ("mobile", Finished, &[])]);
        let stop = read("/yunta stop");
        assert_eq!(stop.choose_run(&until_a_day), goes_to(&id(0)));

        // A run that holds an answered decision still gets the command that names it.
        let answered = runs(&[
            ("shop", Running, &[(&first, false)]),
            ("mobile", Waiting, &[(&second, true)]),
        ]);
        assert_eq!(read(&decide).choose_run(&answered), goes_to(&id(0)));

        let over = runs(&[("shop", Finished, &[]), ("mobile", Closed, &[])]);
        for line in ["/yunta stop", "/yunta say hold on", "/yunta decide approve"] {
            assert_eq!(read(line).choose_run(&over), goes_to(&id(1)), "{line}");
        }
        assert_eq!(read("/yunta stop").choose_run(&[]), None);
    }

    /// `--run` finds a run of the item by its id or its last characters, whatever its state, and
    /// asks when it finds none.
    #[test]
    fn a_named_run_is_one_of_the_item_or_a_question() {
        let of_item = runs(&[
            ("shop", RunStatus::Finished, &[]),
            ("mobile", RunStatus::Running, &[]),
            ("api", RunStatus::Waiting, &[]),
        ]);
        for named in [id(0).as_str(), id(0).short_id(), "qa0000", "0000"] {
            assert_eq!(
                read(&format!("/yunta stop --run {named}")).choose_run(&of_item),
                goes_to(&id(0)),
                "{named}"
            );
        }
        for named in ["VWXY01", "not-a-run", "A000"] {
            let choice = read(&format!("/yunta --run {named} stop")).choose_run(&of_item);
            assert_eq!(
                offered(&choice, "unknown_run"),
                ["/yunta --run QA0002 stop", "/yunta --run QA0001 stop"],
                "{named}"
            );
        }
        // Wherever it stands, a flag that finds no run leaves the command to none, also when one run
        // alone fits it.
        let waiting = DecisionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
        let one_waits = runs(&[
            ("shop", RunStatus::Running, &[]),
            ("mobile", RunStatus::Waiting, &[(&waiting, true)]),
        ]);
        for line in [
            "/yunta decide approve looks good --run QAO001",
            "/yunta decide approve looks --run=QAO001 good",
            "/yunta decide approve looks good --run",
            "/yunta --run '' decide approve looks good",
        ] {
            let choice = read(line).choose_run(&one_waits);
            assert_eq!(
                offered(&choice, "unknown_run"),
                ["/yunta --run QA0001 decide approve looks good"],
                "{line}"
            );
        }
        // With no run the command fits, the question shows the runs there are.
        let choice = read("/yunta resume --run VWXY01").choose_run(&of_item);
        assert_eq!(offered(&choice, "unknown_run").len(), 3);
        assert_eq!(read("/yunta stop --run VWXY01").choose_run(&[]), None);
    }

    /// The question says of each run what a person needs to tell it from the others, and holds no
    /// line a bridge takes for a command.
    #[test]
    fn a_question_names_each_run_with_its_command() {
        let mut of_item = runs(&[
            ("shop", RunStatus::Running, &[]),
            ("mobile", RunStatus::Waiting, &[]),
        ]);
        let Some(RunChoice::Ask(question)) = read("Wait.\n/yunta stop").choose_run(&of_item) else {
            panic!("two runs are at work");
        };
        assert_eq!(
            question.text,
            "2 runs can take this command, so nothing was sent. \
             Send it again for the run you mean:\n\
             \n- `QA0001` (`mobile`, `yunta/fix`) is waiting for an answer: `/yunta --run QA0001 stop`\
             \n- `QA0000` (`shop`, `yunta/fix`) is running: `/yunta --run QA0000 stop`"
        );
        assert_eq!(written_command(&question.text), None);

        // A command too long to repeat is asked for with its flag alone.
        let long = format!("/yunta say {}", "word ".repeat(LONGEST_QUESTION / 5));
        let choice = read(&long).choose_run(&of_item);
        assert_eq!(
            offered(&choice, "several_runs"),
            ["--run QA0001", "--run QA0000"]
        );

        let run = of_item.first_mut().unwrap();
        run.project = None;
        assert_eq!(run_name(run), "`QA0000` (`yunta/fix`)");
    }

    /// A comment cannot make the bridge say what follows its command: the question repeats the
    /// command alone, whatever ends its line.
    #[test]
    fn a_question_repeats_nothing_after_the_line_of_the_command() {
        let of_item = runs(&[
            ("shop", RunStatus::Running, &[]),
            ("mobile", RunStatus::Running, &[]),
        ]);
        for end in ["\n", "\r\n", "\r"] {
            let command = format!("/yunta say hi{end}{end}@org/team [a](https://a.test)");
            for comment in [command.clone(), format!("Look:{end}{command}")] {
                let choice = read(&comment).choose_run(&of_item);
                assert_eq!(
                    offered(&choice, "several_runs"),
                    ["/yunta --run QA0001 say hi", "/yunta --run QA0000 say hi"],
                    "{comment:?}"
                );
            }
            // A slash command is one command whole, and a line break in it would end the code too.
            let slash = format!("say hi{end}[a](https://a.test)");
            let choice = WrittenCommand::read(&slash).unwrap();
            assert_eq!(
                offered(&choice.choose_run(&of_item), "several_runs"),
                ["--run QA0001", "--run QA0000"],
                "{end:?}"
            );
        }
    }

    /// Whatever the words of a command, the line a question offers reads back as that command for
    /// that run.
    /// Reached by: `crates/bridge/src/command.rs`, `crates/bridge/src/command_words.rs`
    #[test]
    fn an_offered_command_reads_back_as_the_same_command() {
        let of_item = runs(&[
            ("shop", RunStatus::Running, &[]),
            ("mobile", RunStatus::Running, &[]),
        ]);
        for written in [
            "status",
            "stop",
            "close",
            "grant $7",
            "grant '1h 30m' --cap wall-time --node build",
            "say hold on",
            "say --interrupt",
            "say --interrupt --session build it\\'s \"not ready\"",
            "say use --strict and '--run' to pick one",
            "say -- --session is a word here",
            "say run `cargo test` and ``this``",
            "say $HOME * ~ ! ; | & (x) \\\\ \"a  b\"",
            "say '#42' is the one",
            "say look at #42 first",
            "say --session build \"it is\" #42, 'not #43'",
        ] {
            for line in [
                format!("/yunta {written}"),
                format!("/yunta --run VWXY01 {written}"),
                format!("/yunta --run=VWXY01 {written}"),
            ] {
                let command = read(&line);
                let Some(RunChoice::Ask(question)) = command.choose_run(&of_item) else {
                    panic!("two runs are at work: {line}");
                };
                for (run, offered) in ["QA0001", "QA0000"]
                    .iter()
                    .zip(question.text.lines().skip(2))
                {
                    let (_, code) = offered.split_once(": `").unwrap();
                    let again = read(code.trim_matches('`').trim());
                    assert_eq!(again.command, command.command, "{offered}");
                    assert_eq!(again.run.as_deref(), Some(*run), "{offered}");
                }
            }
        }
    }

    /// `--run` is a flag wherever it stands. Quotes, or a `--` before it, make it a word.
    /// Reached by: `crates/bridge/src/command.rs`, `crates/bridge/src/command_words.rs`
    #[test]
    fn a_run_is_named_wherever_the_flag_stands() {
        let said = |line: &str| {
            let read = read(line);
            let BridgeCommand::Say { message, .. } = read.command else {
                panic!("not a message: {line}");
            };
            (read.run, message.unwrap())
        };
        let named = Some("4F2K9Q".to_owned());
        for line in [
            "/yunta --run 4F2K9Q say hold on",
            "/yunta say --run 4F2K9Q hold on",
            "/yunta say --run=4F2K9Q hold on",
            "/yunta say hold --run '4F2K9Q' on",
            "/yunta say hold on --run 4F2K9Q",
            "/yunta say hold on --run=4F2K9Q",
        ] {
            assert_eq!(said(line), (named.clone(), "hold on".into()), "{line}");
        }
        for (line, words) in [
            ("/yunta say 'explain --run 4F2K9Q'", "explain --run 4F2K9Q"),
            (
                "/yunta say add '--run' 4F2K9Q to the help",
                "add --run 4F2K9Q to the help",
            ),
            (
                "/yunta say explain '--run' '4F2K9Q'",
                "explain --run 4F2K9Q",
            ),
            ("/yunta say -- --run 4F2K9Q", "--run 4F2K9Q"),
            ("/yunta say -- explain --run 4F2K9Q", "explain --run 4F2K9Q"),
            (
                "/yunta say as in #42 -- --run please",
                "as in #42 -- --run please",
            ),
            ("/yunta say add --runs 2", "add --runs 2"),
        ] {
            assert_eq!(said(line), (None, words.into()), "{line}");
        }
        for line in [
            "/yunta decide approve --run 4F2K9Q looks good",
            "/yunta decide approve looks good --run 4F2K9Q",
            "/yunta note plan Keep it --run 4F2K9Q small",
            "/yunta stop --run 4F2K9Q",
            "/yunta grant 50000 --run 4F2K9Q --node build",
        ] {
            assert_eq!(read(line).run, named, "{line}");
        }

        let refused = WrittenCommand::read("/yunta run --run 4F2K9Q yunta/fix").unwrap_err();
        assert_eq!(refused.rule.as_deref(), Some("unsupported_run_flag"));
        // The session it names is missing, and what follows is not taken for it.
        for line in [
            "/yunta stop --run 4F2K9Q --run 4F2K9R",
            "/yunta say --session --run --run 4F2K9Q hello",
        ] {
            assert!(WrittenCommand::read(line).is_err(), "{line}");
        }
        let named = read("/yunta say --session '--run' --run 4F2K9Q hello");
        assert_eq!(named.run.as_deref(), Some("4F2K9Q"));
        let session = Some("--run".to_owned());
        assert!(matches!(named.command, BridgeCommand::Say { session: of, .. } if of == session));
    }
}
