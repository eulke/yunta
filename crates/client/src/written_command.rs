//! A `/yunta` command as a person wrote it, and the run it goes to.
//!
//! A ticket and a Slack channel can have a run in each of several projects. A command that names no
//! run goes by what the runs are doing: `stop` means one that works or waits, `resume` one that
//! stopped, `decide` the one that waits for the answer. When several fit, nothing is sent: the
//! person gets a question with their own command once per run. Taking the newest run instead would
//! send an answer or a message to work the person did not mean, and nobody would see it.
//!
//! Every connector uses it. It reaches neither the daemon nor the person: the connector reads the
//! runs of the ticket or the channel, sends the command and gives the question.

use yunta_domain::event::RunStatus;
use yunta_domain::id::{RunId, RunRef, RunRefMatch};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::views::RunView;

use crate::bridge::{command_line, parse_bridge_command_args_with_run, BridgeCommand, LINE_BREAKS};
use crate::command_words;

/// The flag that names the run of a command.
const RUN_FLAG: &str = "--run";

/// Bytes of a question that repeats the command for each run. Jira takes 32,768 characters in a
/// comment, and a connector adds its own mark after the question.
const LONGEST_QUESTION: usize = 30_000;

/// A command as a person wrote it, with the run they named, if any.
/// Not [`BridgeCommand`], which says what to do and not to which run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrittenCommand {
    pub command: BridgeCommand,
    /// The id of a run or its last characters.
    pub run: Option<String>,
    /// What follows `/yunta`, without the flag that names a run, for a question to repeat. `None`
    /// when a question cannot: a line break ends inline code, and more people can read the question
    /// than a private command.
    line: Option<String>,
}

/// Where a command goes among the runs of its ticket or its channel.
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
    /// Reads the first command line of a comment, outside its code blocks. `None` when it has none.
    pub fn read(comment: &str) -> Result<Option<Self>, ProtocolError> {
        command_line(comment)?.map(Self::from_line).transpose()
    }

    /// Reads `line`, what follows `/yunta`.
    pub fn from_line(line: &str) -> Result<Self, ProtocolError> {
        let (run, command) = parse_bridge_command_args_with_run(line)?;
        if run.is_some() && matches!(command, BridgeCommand::Run(_)) {
            return Err(ProtocolError::invalid(
                "unsupported_run_flag",
                "`/yunta run` starts a run of its own, so it takes no `--run`",
            ));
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

    /// Chooses among `runs`, those of the ticket or the channel in any order. `None` when there is
    /// none.
    ///
    /// With no run the command fits, it goes to the newest one and the daemon says why that run
    /// cannot take it.
    #[must_use]
    pub fn choose_run(&self, runs: &[RunView]) -> Option<RunChoice> {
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
                let opening = format!(
                    "{} runs can take this command, so nothing was sent.",
                    several.len()
                );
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
                    None => held.open,
                })
            }
            BridgeCommand::Stop => matches!(run.status, RunStatus::Running | RunStatus::Waiting),
            BridgeCommand::Resume { .. } => run.status == RunStatus::Stopped,
            // Words sent to the wrong run make an agent do the wrong thing, so `say` counts every
            // run that is not over, also those with no agent at work.
            BridgeCommand::Say { .. } | BridgeCommand::Close | BridgeCommand::Grant { .. } => {
                !run.status.is_final()
            }
            BridgeCommand::Run(_) => false,
        }
    }

    /// One line per run. Each command stands inside its line and not at the start of one, where a
    /// connector that reads its own comment back would take it for a person's.
    fn question(&self, opening: &str, runs: &[&RunView]) -> String {
        let list = |ask: &str, command: &dyn Fn(&str) -> String| {
            let mut text = format!("{opening} {ask}\n");
            for run in runs {
                text.push_str(&format!(
                    "\n- {} is {}: {}",
                    run_name(run),
                    run.status.as_str(),
                    code(&command(run.id.short_id()))
                ));
            }
            text
        };
        let whole = self.line.as_ref().map(|line| {
            list("Send it again for the run you mean:", &|run| {
                format!("/yunta {RUN_FLAG} {run} {line}")
            })
        });
        if let Some(whole) = whole.filter(|whole| whole.len() <= LONGEST_QUESTION) {
            return whole;
        }
        list(
            "Send it again with the flag of the run you mean, right after `/yunta`:",
            &|run| format!("{RUN_FLAG} {run}"),
        )
    }
}

/// How a comment on a ticket names a run: its short id, its project and its workflow, because the
/// ticket can have a run in another project.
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
    use yunta_domain::document::TokenTotals;
    use yunta_domain::id::DecisionId;

    /// A run of a ticket: its project, its status and its decisions, each with whether it is open.
    pub(crate) type Of<'a> = (&'a str, RunStatus, &'a [(&'a DecisionId, bool)]);

    /// The runs of a ticket, oldest first.
    pub(crate) fn runs(of: &[Of]) -> Vec<RunView> {
        let run = |(place, (project, status, decisions)): (usize, &Of)| {
            let decision = |(id, open): &(&DecisionId, bool)| json!({"id": id, "kind": "gate", "node": "approve", "open": open, "note_count": 0});
            let decisions: Vec<_> = decisions.iter().map(decision).collect();
            let usage = json!({
                "tokens": TokenTotals::default(), "weighted_tokens": 0, "cap": 0,
                "cache_hit_rate": 0.0,
            });
            serde_json::from_value(json!({
                "id": id(place), "revision": 1, "workflow": "yunta/fix", "status": status,
                "base_sha": "", "head_commit": "", "route": {"nodes": []}, "tasks": [],
                "decisions": decisions, "findings": [], "sessions": [], "usage": usage, "trees": [],
                "delivery": [], "project": project,
            }))
            .unwrap()
        };
        of.iter().enumerate().map(run).collect()
    }

    fn id(place: usize) -> RunId {
        RunId::parse(format!("01JGT5Z0Q7W8E9R4F2K9QA00{place:02}")).unwrap()
    }

    fn read(line: &str) -> WrittenCommand {
        WrittenCommand::read(line).unwrap().unwrap()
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

    /// Without `--run`, a command goes to the one run of the ticket whose state it acts on, asks when
    /// several fit and goes to the newest when none does.
    /// Reached by: `crates/bridge-github/src/server.rs`, `crates/bridge-jira/src/lib.rs`
    #[test]
    fn a_command_goes_by_what_the_runs_of_the_ticket_are_doing() {
        use RunStatus::{Closed, Finished, Running, Stopped, Waiting};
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

    /// `--run` finds a run of the ticket by its id or its last characters, whatever its state, and
    /// asks when it finds none.
    /// Reached by: `crates/bridge-github/src/server.rs`, `crates/bridge-jira/src/lib.rs`
    #[test]
    fn a_named_run_is_one_of_the_ticket_or_a_question() {
        let of_ticket = runs(&[
            ("shop", RunStatus::Finished, &[]),
            ("mobile", RunStatus::Running, &[]),
            ("api", RunStatus::Waiting, &[]),
        ]);
        for named in [id(0).as_str(), id(0).short_id(), "qa0000", "0000"] {
            assert_eq!(
                read(&format!("/yunta stop --run {named}")).choose_run(&of_ticket),
                goes_to(&id(0)),
                "{named}"
            );
        }
        for named in ["VWXY01", "not-a-run", "A000"] {
            let choice = read(&format!("/yunta --run {named} stop")).choose_run(&of_ticket);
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
        let choice = read("/yunta resume --run VWXY01").choose_run(&of_ticket);
        assert_eq!(offered(&choice, "unknown_run").len(), 3);
        assert_eq!(read("/yunta stop --run VWXY01").choose_run(&[]), None);
    }

    /// The question says of each run what a person needs to tell it from the others, and holds no
    /// line a connector takes for a command.
    /// Reached by: `crates/bridge-github/src/server.rs`, `crates/bridge-jira/src/lib.rs`
    #[test]
    fn a_question_names_each_run_with_its_command() {
        let mut of_ticket = runs(&[
            ("shop", RunStatus::Running, &[]),
            ("mobile", RunStatus::Waiting, &[]),
        ]);
        let Some(RunChoice::Ask(question)) = read("Wait.\n/yunta stop").choose_run(&of_ticket)
        else {
            panic!("two runs are at work");
        };
        assert_eq!(
            question.text,
            "2 runs can take this command, so nothing was sent. \
             Send it again for the run you mean:\n\
             \n- `QA0001` (`mobile`, `yunta/fix`) is waiting: `/yunta --run QA0001 stop`\
             \n- `QA0000` (`shop`, `yunta/fix`) is running: `/yunta --run QA0000 stop`"
        );
        assert_eq!(WrittenCommand::read(&question.text).unwrap(), None);

        // A command too long to repeat is asked for with its flag alone.
        let long = format!("/yunta say {}", "word ".repeat(LONGEST_QUESTION / 5));
        let choice = read(&long).choose_run(&of_ticket);
        assert_eq!(
            offered(&choice, "several_runs"),
            ["--run QA0001", "--run QA0000"]
        );

        let run = of_ticket.first_mut().unwrap();
        run.project = None;
        assert_eq!(run_name(run), "`QA0000` (`yunta/fix`)");
    }

    /// A comment cannot make the connector say what follows its command: the question repeats the
    /// command alone, whatever ends its line.
    /// Reached by: `crates/client/src/bridge.rs`
    #[test]
    fn a_question_repeats_nothing_after_the_line_of_the_command() {
        let of_ticket = runs(&[
            ("shop", RunStatus::Running, &[]),
            ("mobile", RunStatus::Running, &[]),
        ]);
        for end in ["\n", "\r\n", "\r"] {
            let command = format!("/yunta say hi{end}{end}@org/team [a](https://a.test)");
            for comment in [command.clone(), format!("Look:{end}{command}")] {
                let choice = read(&comment).choose_run(&of_ticket);
                assert_eq!(
                    offered(&choice, "several_runs"),
                    ["/yunta --run QA0001 say hi", "/yunta --run QA0000 say hi"],
                    "{comment:?}"
                );
            }
            // A slash command is one command whole, and a line break in it would end the code too.
            let slash = format!("say hi{end}[a](https://a.test)");
            let choice = WrittenCommand::from_line(&slash).unwrap();
            assert_eq!(
                offered(&choice.choose_run(&of_ticket), "several_runs"),
                ["--run QA0001", "--run QA0000"],
                "{end:?}"
            );
        }
    }

    /// Whatever the words of a command, the line a question offers reads back as that command for
    /// that run.
    /// Reached by: `crates/client/src/bridge.rs`
    #[test]
    fn an_offered_command_reads_back_as_the_same_command() {
        let of_ticket = runs(&[
            ("shop", RunStatus::Running, &[]),
            ("mobile", RunStatus::Running, &[]),
        ]);
        for written in [
            "stop",
            "close",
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
                let Some(RunChoice::Ask(question)) = command.choose_run(&of_ticket) else {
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
    /// Reached by: `crates/client/src/command_words.rs`, `crates/client/src/bridge.rs`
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
        assert_eq!(WrittenCommand::read("Looks good to me").unwrap(), None);
    }
}
