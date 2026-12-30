//! The commands people write as `/yunta ...` in a tool, the same in every one.
//!
//! `/yunta run` asks for work, and every other command is for a run. What this reads is what the
//! person wrote and nothing more: whether it makes sense for the run is said by the server, in the
//! same words to everybody.
//!
//! To add a command, or a flag of one, give it to [`BridgeCommand`] and to the parser below it, and
//! say in [`command_words`] whether a flag counts anywhere among the words.

use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{Parser, Subcommand};
use yunta_domain::document::{Part, Passage};
use yunta_domain::event::CapKind;
use yunta_domain::id::{AgentName, DecisionId, NodePath, OptionId};
use yunta_domain::ingestion::AskedWork;
use yunta_domain::model::{ModelPick, NotAPick};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::parse_note_address;

use crate::command_words;

/// What somebody asks for with `/yunta` in a tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeCommand {
    /// `/yunta run [workflow] [--project <name>] [--workspace <id>] [--prompt <text>] [words...]`
    Run(AskedWork),
    /// `/yunta say [--interrupt] [--session <node_or_id>] <message...>`
    Say {
        message: Option<String>,
        interrupt: bool,
        session: Option<String>,
    },
    /// `/yunta decide [--decision <id>] <option> [--model <pick>] [text...]`
    Decide {
        option: OptionId,
        text: Option<String>,
        decision: Option<DecisionId>,
        /// The model a `retry` goes on with. The engine refuses it with any other option.
        model: Option<ModelPick>,
    },
    /// `/yunta note [--decision <id>] <address> <text...>`
    Note {
        part: Part,
        passage: Option<Passage>,
        text: String,
        decision: Option<DecisionId>,
    },
    /// `/yunta status [run]`, which only a tool that answers in private takes: what a run used is not
    /// for everybody who reads a comment.
    Status,
    /// `/yunta stop`
    Stop,
    /// `/yunta resume [--agent-profile <name>] [--model <pick>]`
    ///
    /// The engine refuses both at once, as it does for every other client.
    Resume {
        agent_profile: Option<AgentName>,
        model: Option<ModelPick>,
    },
    /// `/yunta close`
    Close,
    /// `/yunta grant <amount> [--cap <cap>] [--node <path>]`, where the amount says the cap of the
    /// run it raises when none is named: `$7` its cost, and `7M` its tokens.
    Grant {
        /// As the person wrote it, in the cap's notation; the engine reads it.
        amount: String,
        cap: CapKind,
        node: Option<NodePath>,
    },
}

/// What [`command_words::arguments`] gives, which puts the flags of a command before its words.
#[derive(Debug, Parser)]
#[command(
    bin_name = "/yunta",
    no_binary_name = true,
    disable_help_flag = true,
    disable_help_subcommand = true,
    disable_version_flag = true
)]
struct RawBridgeCli {
    #[arg(long, global = true)]
    run: Option<String>,
    #[command(subcommand)]
    cmd: RawBridgeSubcommand,
}

#[derive(Debug, Subcommand)]
enum RawBridgeSubcommand {
    Run {
        #[arg(long)]
        workspace: Option<String>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        prompt: Option<String>,
        workflow: Option<String>,
        words: Vec<String>,
    },
    Say {
        #[arg(long)]
        interrupt: bool,
        #[arg(long)]
        session: Option<String>,
        message: Vec<String>,
    },
    Decide {
        #[arg(long)]
        decision: Option<String>,
        #[arg(long)]
        model: Option<String>,
        option: String,
        text: Vec<String>,
    },
    Note {
        #[arg(long)]
        decision: Option<String>,
        address: String,
        text: Vec<String>,
    },
    Status {
        /// The run, where `yunta status` of the shell has it.
        of: Option<String>,
    },
    Stop,
    Resume {
        #[arg(long)]
        agent_profile: Option<String>,
        #[arg(long)]
        model: Option<String>,
    },
    Close,
    Grant {
        amount: String,
        #[arg(long)]
        cap: Option<String>,
        #[arg(long)]
        node: Option<String>,
    },
}

/// Reads `line`, what follows `/yunta`, with the run it names, if any.
pub(crate) fn parse(line: &str) -> Result<(Option<String>, BridgeCommand), ProtocolError> {
    let line = line.trim();
    if line.is_empty() {
        return Err(
            malformed("The `/yunta` command is missing a subcommand.").with_fix(usage_summary())
        );
    }
    let arguments = command_words::arguments(line, &[]).ok_or_else(|| {
        malformed("The `/yunta` command has an unclosed quote.")
            .with_fix("Close any matching quotes and send the command again.")
    })?;
    let RawBridgeCli { mut run, cmd } = RawBridgeCli::try_parse_from(&arguments)
        .map_err(|error| format_clap_error(&error, &arguments))?;
    let command = match cmd {
        RawBridgeSubcommand::Run {
            workspace,
            project,
            prompt,
            workflow,
            words,
        } => {
            let words: Vec<String> = prompt.into_iter().chain(words).collect();
            BridgeCommand::Run(AskedWork {
                workspace: place("--workspace", workspace)?,
                project: place("--project", project)?,
                workflow: workflow.as_deref().and_then(said),
                words: said(&words.join(" ")),
            })
        }
        RawBridgeSubcommand::Say {
            interrupt,
            session,
            message,
        } => {
            let message = said(&message.join(" "));
            if message.is_none() && !interrupt {
                return Err(
                    malformed("`/yunta say` requires a message or `--interrupt`.")
                        .with_fix(subcommand_usage("say").unwrap_or_default()),
                );
            }
            BridgeCommand::Say {
                message,
                interrupt,
                session: session.as_deref().and_then(said),
            }
        }
        RawBridgeSubcommand::Decide {
            decision,
            model,
            option,
            text,
        } => BridgeCommand::Decide {
            option: OptionId::parse(&option)
                .map_err(|why| not_a("invalid_option", "option", &option, why))?,
            text: said(&text.join(" ")),
            decision: named_decision(decision)?,
            model: picked_model(model)?,
        },
        RawBridgeSubcommand::Note {
            decision,
            address,
            text,
        } => {
            let (part, passage) = parse_note_address(&address)?;
            // An empty note takes back the one that is there, so only somebody who wrote `""` means it.
            let takes_back = matches!(text.as_slice(), [only] if only.is_empty());
            let text = said(&text.join(" ")).or_else(|| takes_back.then(String::new));
            BridgeCommand::Note {
                part,
                passage,
                text: text.ok_or_else(|| {
                    malformed("`/yunta note` requires note text after the address.")
                        .with_fix("Add note text after the address, or pass `\"\"` to retract an existing note.")
                })?,
                decision: named_decision(decision)?,
            }
        }
        RawBridgeSubcommand::Status { of } => {
            run = of.or(run);
            BridgeCommand::Status
        }
        RawBridgeSubcommand::Stop => BridgeCommand::Stop,
        RawBridgeSubcommand::Resume {
            agent_profile,
            model,
        } => {
            let agent_profile = agent_profile.map(|raw| {
                AgentName::parse(&raw)
                    .map_err(|why| not_a("invalid_agent_profile", "agent profile name", &raw, why))
            });
            BridgeCommand::Resume {
                agent_profile: agent_profile.transpose()?,
                model: picked_model(model)?,
            }
        }
        RawBridgeSubcommand::Close => BridgeCommand::Close,
        RawBridgeSubcommand::Grant { amount, cap, node } => {
            let node = node.map(|raw| {
                NodePath::parse(&raw).map_err(|why| not_a("invalid_node", "node", &raw, why))
            });
            let cap = cap.map_or_else(|| Ok(CapKind::of_amount(&amount)), |named| named.parse());
            BridgeCommand::Grant {
                cap: cap.map_err(|why: String| ProtocolError::invalid("invalid_cap", why))?,
                amount,
                node: node.transpose()?,
            }
        }
    };
    Ok((run.map(|run| run.trim().to_owned()), command))
}

fn malformed(why: &str) -> ProtocolError {
    ProtocolError::invalid("invalid_bridge_command", why)
}

fn format_clap_error(error: &clap::Error, arguments: &[String]) -> ProtocolError {
    let subcommand = arguments
        .iter()
        .find(|arg| !arg.starts_with("--"))
        .map(String::as_str);
    let usage_for = |name: Option<&str>| {
        name.and_then(subcommand_usage)
            .map_or_else(usage_summary, str::to_owned)
    };
    let flag_token = |raw: &str| raw.split_whitespace().next().unwrap_or(raw).to_owned();

    match error.kind() {
        ErrorKind::InvalidSubcommand => {
            let bad = context_string(error, ContextKind::InvalidSubcommand)
                .or_else(|| subcommand.map(str::to_owned));
            let suggested = context_strings(error, ContextKind::SuggestedSubcommand);
            let problem = match &bad {
                Some(name) => format!("Unknown `/yunta` subcommand `{name}`."),
                None => "Unknown `/yunta` subcommand.".to_owned(),
            };
            let fix = if let Some(first) = suggested.first() {
                let mut lines = vec![format!("Did you mean `/yunta {first}`?")];
                lines.push(usage_for(Some(first.as_str())));
                lines.join("\n")
            } else {
                usage_summary()
            };
            malformed(&problem).with_fix(fix)
        }
        ErrorKind::MissingSubcommand => {
            malformed("The `/yunta` command is missing a subcommand.").with_fix(usage_summary())
        }
        ErrorKind::UnknownArgument => {
            let arg = context_string(error, ContextKind::InvalidArg)
                .unwrap_or_else(|| "unknown argument".to_owned());
            let clean_arg = flag_token(&arg);
            let problem = if clean_arg == "--help" || clean_arg == "-h" {
                "`/yunta` commands do not use `--help`.".to_owned()
            } else if let Some(sub) = subcommand.filter(|name| subcommand_usage(name).is_some()) {
                format!("Unexpected argument `{clean_arg}` for `/yunta {sub}`.")
            } else {
                format!("Unexpected argument `{clean_arg}` in `/yunta` command.")
            };
            let suggested = context_strings(error, ContextKind::SuggestedArg);
            let fix = if let Some(first) = suggested.first() {
                format!("Did you mean `{first}`?\n{}", usage_for(subcommand))
            } else {
                usage_for(subcommand)
            };
            malformed(&problem).with_fix(fix)
        }
        ErrorKind::InvalidValue | ErrorKind::MissingRequiredArgument => {
            let arg = context_string(error, ContextKind::InvalidArg);
            let invalid_val = context_string(error, ContextKind::InvalidValue)
                .filter(|val| !val.is_empty() && val != "--");
            let problem = match (arg.as_deref(), invalid_val.as_deref()) {
                (Some(raw), Some(val)) if raw.starts_with("--") => {
                    format!("Invalid value `{val}` for `{}`.", flag_token(raw))
                }
                (Some(raw), None) if raw.starts_with("--") => {
                    format!(
                        "The `/yunta` command is missing a value for `{}`.",
                        flag_token(raw)
                    )
                }
                (Some(raw), Some(val)) => {
                    format!("Invalid value `{val}` for `{raw}`.")
                }
                (Some(raw), None) => match subcommand.filter(|s| subcommand_usage(s).is_some()) {
                    Some(sub) => format!("`/yunta {sub}` is missing required argument `{raw}`."),
                    None => format!("The `/yunta` command is missing required argument `{raw}`."),
                },
                (None, _) => match subcommand.filter(|s| subcommand_usage(s).is_some()) {
                    Some(sub) => format!("`/yunta {sub}` is missing a required argument."),
                    None => "The `/yunta` command is missing a required argument.".to_owned(),
                },
            };
            malformed(&problem).with_fix(usage_for(subcommand))
        }
        ErrorKind::ArgumentConflict => {
            let arg = context_string(error, ContextKind::InvalidArg)
                .unwrap_or_else(|| "argument".to_owned());
            let clean_arg = flag_token(&arg);
            let problem = format!("Flag `{clean_arg}` cannot be used more than once.");
            malformed(&problem).with_fix(usage_for(subcommand))
        }
        ErrorKind::TooManyValues | ErrorKind::TooFewValues | ErrorKind::WrongNumberOfValues => {
            let arg = context_string(error, ContextKind::InvalidArg);
            let problem = match arg.as_deref() {
                Some(raw) => format!("Wrong number of values for `{}`.", flag_token(raw)),
                None => "The `/yunta` command has an invalid number of arguments.".to_owned(),
            };
            malformed(&problem).with_fix(usage_for(subcommand))
        }
        _ => malformed("The `/yunta` command syntax is invalid.").with_fix(usage_for(subcommand)),
    }
}

fn context_string(error: &clap::Error, kind: ContextKind) -> Option<String> {
    match error.get(kind)? {
        ContextValue::String(s) => Some(s.clone()),
        ContextValue::StyledStr(s) => Some(s.to_string()),
        _ => None,
    }
}

fn context_strings(error: &clap::Error, kind: ContextKind) -> Vec<String> {
    match error.get(kind) {
        Some(ContextValue::Strings(list)) => list.clone(),
        Some(ContextValue::String(s)) => vec![s.clone()],
        Some(ContextValue::StyledStr(s)) => vec![s.to_string()],
        _ => Vec::new(),
    }
}

fn subcommand_usage(subcommand: &str) -> Option<&'static str> {
    Some(match subcommand {
        "run" => {
            "Usage: /yunta run [workflow] [--project <name>] [--workspace <id>] [--prompt <text>] [words...]\n\
             Example: /yunta run yunta/bugfix-repro Fix timeout on login"
        }
        "say" => {
            "Usage: /yunta say [--interrupt] [--session <node_or_id>] <message...>\n\
             Example: /yunta say Focus on the failing test"
        }
        "decide" => {
            "Usage: /yunta decide [--decision <id>] <option> [--model <pick>] [text...]\n\
             Example: /yunta decide approve"
        }
        "note" => {
            "Usage: /yunta note [--decision <id>] <address> <text...>\n\
             Example: /yunta note plan Keep the change minimal"
        }
        "status" => {
            "Usage: /yunta status [run]\n\
             Example: /yunta status"
        }
        "stop" => {
            "Usage: /yunta stop [--run <id>]\n\
             Example: /yunta stop"
        }
        "resume" => {
            "Usage: /yunta resume [--agent-profile <name>] [--model <pick>]\n\
             Example: /yunta resume --agent-profile builder"
        }
        "close" => {
            "Usage: /yunta close [--run <id>]\n\
             Example: /yunta close"
        }
        "grant" => {
            "Usage: /yunta grant <amount> [--cap <cap>] [--node <path>]\n\
             Example: /yunta grant $10"
        }
        _ => return None,
    })
}

fn usage_summary() -> String {
    [
        "Available `/yunta` commands:",
        "  /yunta run [workflow] [--project <name>] [--workspace <id>] [--prompt <text>] [words...]",
        "  /yunta status [run]",
        "  /yunta say [--interrupt] [--session <node_or_id>] <message...>",
        "  /yunta decide [--decision <id>] <option> [--model <pick>] [text...]",
        "  /yunta note [--decision <id>] <address> <text...>",
        "  /yunta stop",
        "  /yunta resume [--agent-profile <name>] [--model <pick>]",
        "  /yunta close",
        "  /yunta grant <amount> [--cap <cap>] [--node <path>]",
        "Examples:",
        "  /yunta run yunta/bugfix-repro Fix timeout on login",
        "  /yunta decide approve",
    ]
    .join("\n")
}

fn not_a(rule: &str, what: &str, raw: &str, why: impl std::fmt::Display) -> ProtocolError {
    ProtocolError::invalid(rule, format!("Invalid {what} `{raw}`: {why}."))
}

/// `written` without the spaces around it, or `None` when it says nothing.
fn said(written: &str) -> Option<String> {
    Some(written.trim().to_owned()).filter(|written| !written.is_empty())
}

/// The place a flag of `/yunta run` names. A flag that names none is refused: without it the run
/// would start somewhere the person did not mean.
fn place(flag: &str, written: Option<String>) -> Result<Option<String>, ProtocolError> {
    let named = written.map(|written| {
        said(&written)
            .ok_or_else(|| malformed(&format!("Flag `{flag}` requires a non-empty name.")))
    });
    named.transpose()
}

fn named_decision(written: Option<String>) -> Result<Option<DecisionId>, ProtocolError> {
    let named = written.map(|raw| {
        DecisionId::parse(&raw)
            .map_err(|why| not_a("invalid_decision_id", "decision id", &raw, why))
    });
    named.transpose()
}

fn picked_model(written: Option<String>) -> Result<Option<ModelPick>, ProtocolError> {
    let model = written.map(|text| text.parse()).transpose();
    model.map_err(|why: NotAPick| ProtocolError::invalid("invalid_model", why.to_string()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    /// What `line`, a command with its `/yunta`, asks for.
    fn command(line: &str) -> Result<BridgeCommand, ProtocolError> {
        let (run, command) = parse(line.strip_prefix("/yunta").unwrap())?;
        assert_eq!(run, None, "{line}");
        Ok(command)
    }

    #[test]
    fn every_command_is_read_with_its_quotes_and_flags() {
        assert_eq!(
            command("/yunta run").unwrap(),
            BridgeCommand::Run(AskedWork::default())
        );
        assert_eq!(
            command("/yunta run yunta/bugfix-repro fix timeout on login").unwrap(),
            BridgeCommand::Run(AskedWork {
                workflow: Some("yunta/bugfix-repro".into()),
                words: Some("fix timeout on login".into()),
                ..AskedWork::default()
            })
        );
        assert_eq!(
            command("/yunta say --interrupt --session build hold everything").unwrap(),
            BridgeCommand::Say {
                message: Some("hold everything".into()),
                interrupt: true,
                session: Some("build".into()),
            }
        );
        assert_eq!(
            command("/yunta say --interrupt").unwrap(),
            BridgeCommand::Say {
                message: None,
                interrupt: true,
                session: None,
            }
        );
        assert_eq!(
            command(
                "/yunta decide --decision 01ARZ3NDEKTSV4RRFFQ69G5FAV approve \"ship it cleanly\""
            )
            .unwrap(),
            BridgeCommand::Decide {
                option: OptionId::parse("approve").unwrap(),
                text: Some("ship it cleanly".into()),
                decision: Some(DecisionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap()),
                model: None,
            }
        );
        for written in [
            "/yunta decide retry --model codex/gpt-6.3-astra:high the quota is out",
            "/yunta decide --model codex/gpt-6.3-astra:high retry the quota is out",
            "/yunta decide retry the quota is out --model codex/gpt-6.3-astra:high",
        ] {
            assert_eq!(
                command(written).unwrap(),
                BridgeCommand::Decide {
                    option: OptionId::parse("retry").unwrap(),
                    text: Some("the quota is out".into()),
                    decision: None,
                    model: Some("codex/gpt-6.3-astra:high".parse().unwrap()),
                },
                "{written}"
            );
        }
        assert_eq!(
            command("/yunta note 4-6@step:t1:src/lib.rs tighten error handling").unwrap(),
            BridgeCommand::Note {
                part: Part::Change {
                    step: yunta_domain::id::TaskId::parse("t1").unwrap(),
                    path: "src/lib.rs".into(),
                },
                passage: Some(Passage { start: 4, end: 6 }),
                text: "tighten error handling".into(),
                decision: None,
            }
        );
        assert_eq!(command("/yunta status").unwrap(), BridgeCommand::Status);
        for named in ["status 4F2K9Q", "status --run 4F2K9Q"] {
            let of_that_run = (Some("4F2K9Q".to_owned()), BridgeCommand::Status);
            assert_eq!(parse(named).unwrap(), of_that_run, "{named}");
        }
        assert_eq!(command("/yunta stop").unwrap(), BridgeCommand::Stop);
        for flag in ["--runner", "--agent_profile"] {
            let refused = command(&format!("/yunta resume {flag} backup")).unwrap_err();
            assert_eq!(refused.rule.as_deref(), Some("invalid_bridge_command"));
        }
        assert_eq!(
            command("/yunta resume --agent-profile backup").unwrap(),
            BridgeCommand::Resume {
                agent_profile: Some(AgentName::parse("backup").unwrap()),
                model: None,
            }
        );
        assert_eq!(
            command("/yunta resume --model codex/gpt-6.3-astra:high").unwrap(),
            BridgeCommand::Resume {
                agent_profile: None,
                model: Some("codex/gpt-6.3-astra:high".parse().unwrap()),
            }
        );
        for written in [
            "/yunta resume --model codex/",
            "/yunta decide retry --model codex/",
        ] {
            let refused = command(written).unwrap_err();
            assert_eq!(refused.rule.as_deref(), Some("invalid_model"));
            assert!(
                refused.problem.contains("opus:high"),
                "a refusal shows the form: {}",
                refused.problem
            );
        }
        assert_eq!(command("/yunta close").unwrap(), BridgeCommand::Close);
        assert_eq!(
            command("/yunta grant 50000 --cap visits").unwrap(),
            BridgeCommand::Grant {
                amount: "50000".into(),
                cap: CapKind::Visits,
                node: None,
            }
        );
        assert_eq!(
            command("/yunta grant 10m --cap wall_time --node build").unwrap(),
            BridgeCommand::Grant {
                amount: "10m".into(),
                cap: CapKind::WallTime,
                node: Some(NodePath::parse("build").unwrap()),
            }
        );
        assert_eq!(
            command("/yunta grant '1h 30m' --cap wall-time").unwrap(),
            BridgeCommand::Grant {
                amount: "1h 30m".into(),
                cap: CapKind::WallTime,
                node: None,
            }
        );
        assert_eq!(
            command("/yunta grant 0").unwrap(),
            BridgeCommand::Grant {
                amount: "0".into(),
                cap: CapKind::Tokens,
                node: None,
            },
            "the engine reads the amount with its cap, so the bridge forwards what was written"
        );
        for (written, amount, cap) in [
            ("/yunta grant $7", "$7", CapKind::Cost),
            ("/yunta grant '$ 7'", "$ 7", CapKind::Cost),
            ("/yunta grant 2.5M", "2.5M", CapKind::Tokens),
            ("/yunta grant 7 --cap cost", "7", CapKind::Cost),
            (
                "/yunta grant $2 --cap session-cost",
                "$2",
                CapKind::SessionCost,
            ),
        ] {
            assert_eq!(
                command(written).unwrap(),
                BridgeCommand::Grant {
                    amount: amount.into(),
                    cap,
                    node: None,
                },
                "{written}"
            );
        }
        assert_eq!(
            command("/yunta say fix --strict mode").unwrap(),
            BridgeCommand::Say {
                message: Some("fix --strict mode".into()),
                interrupt: false,
                session: None,
            }
        );
        assert_eq!(
            command("/yunta say --interrupt --session dev fix --strict").unwrap(),
            BridgeCommand::Say {
                message: Some("fix --strict".into()),
                interrupt: true,
                session: Some("dev".into()),
            }
        );
        assert_eq!(
            command("/yunta note 4-6@step:t1:src/lib.rs \"\"").unwrap(),
            BridgeCommand::Note {
                part: Part::Change {
                    step: yunta_domain::id::TaskId::parse("t1").unwrap(),
                    path: "src/lib.rs".into(),
                },
                passage: Some(Passage { start: 4, end: 6 }),
                text: String::new(),
                decision: None,
            }
        );
    }

    /// People name an item of a tool with `#`, so it is a character of a command like any other.
    /// Reached by: `crates/bridge/src/command_words.rs`, `crates/bridge/src/written_command.rs`
    #[test]
    fn an_item_named_with_a_hash_stays_in_the_words() {
        for (line, message) in [
            ("/yunta say look at #42 first", "look at #42 first"),
            ("/yunta say #42", "#42"),
            ("/yunta say '#42' and \"#43\"", "#42 and #43"),
        ] {
            assert_eq!(
                command(line).unwrap(),
                BridgeCommand::Say {
                    message: Some(message.into()),
                    interrupt: false,
                    session: None,
                },
                "{line}"
            );
        }
    }

    /// A flag that says where the words go is read wherever it stands. As a word it would leave the
    /// command a good one, for the decision or the agent that happens to be there.
    /// Reached by: `crates/bridge/src/command_words.rs`
    #[test]
    fn a_decision_and_a_session_are_named_anywhere() {
        let first = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let named = Some(DecisionId::parse(first).unwrap());
        for line in [
            format!("/yunta decide --decision {first} approve ship it"),
            format!("/yunta decide approve ship --decision={first} it"),
            format!("/yunta decide approve ship it --decision {first}"),
        ] {
            let decide = BridgeCommand::Decide {
                option: OptionId::parse("approve").unwrap(),
                text: Some("ship it".into()),
                decision: named.clone(),
                model: None,
            };
            assert_eq!(command(&line).unwrap(), decide, "{line}");
        }
        for line in [
            format!("/yunta note --decision {first} plan Keep it small"),
            format!("/yunta note plan Keep it small --decision {first}"),
        ] {
            let note = BridgeCommand::Note {
                part: Part::Plan,
                passage: None,
                text: "Keep it small".into(),
                decision: named.clone(),
            };
            assert_eq!(command(&line).unwrap(), note, "{line}");
        }
        let say = |line: &str| match command(line) {
            Ok(BridgeCommand::Say {
                message, session, ..
            }) => (message.unwrap(), session),
            other => panic!("not a message: {line}: {other:?}"),
        };
        let build = Some("build".to_owned());
        assert_eq!(
            say("/yunta say hold on --session build"),
            ("hold on".into(), build)
        );
        for (line, words) in [
            (
                "/yunta say explain '--session' to me",
                "explain --session to me",
            ),
            ("/yunta say -- --session is a word", "--session is a word"),
            (
                "/yunta say add --interrupt to the help",
                "add --interrupt to the help",
            ),
        ] {
            assert_eq!(say(line), (words.into(), None), "{line}");
        }
        for line in [
            "/yunta decide approve ship it --decision",
            "/yunta decide approve ship it --decision O1ARZ3",
            "/yunta say hold on --session",
        ] {
            assert!(command(line).is_err(), "{line}");
        }
    }

    /// `/yunta run` takes `--project` and `--workspace` wherever a person writes them. Everything else
    /// among the words is a word, also what looks like a flag of another program.
    /// Reached by: `crates/bridge/src/command_words.rs`
    #[test]
    fn a_run_reads_its_flags_anywhere_and_keeps_the_rest_as_words() {
        let run = |line: &str| match command(&format!("/yunta run {line}")) {
            Ok(BridgeCommand::Run(asked)) => asked,
            other => panic!("not a run: {line}: {other:?}"),
        };
        let asked = |place: [Option<&str>; 2], workflow: Option<&str>, words: Option<&str>| {
            let [workspace, project] = place.map(|name| name.map(str::to_owned));
            let (workflow, words) = (workflow.map(str::to_owned), words.map(str::to_owned));
            AskedWork {
                workspace,
                project,
                workflow,
                words,
            }
        };

        let everything = asked(
            [Some("checkout"), Some("mobile")],
            Some("fix"),
            Some("Fix the cart"),
        );
        for line in [
            "--workspace checkout --project mobile fix Fix the cart",
            "fix --workspace checkout --project mobile Fix the cart",
            "fix Fix --project mobile the --workspace checkout cart",
            "fix Fix the cart --project mobile --workspace checkout",
            "fix Fix the cart --project=mobile --workspace=checkout",
            "fix --prompt 'Fix the cart' --project 'mobile' --workspace=\"checkout\"",
            "--prompt 'Fix the' fix cart --project mobile --workspace checkout",
            "--project mobile --workspace checkout -- fix Fix the cart",
        ] {
            assert_eq!(run(line), everything, "{line}");
        }

        for (line, words) in [
            (
                "fix Use '--project mobile' in the help",
                "Use --project mobile in the help",
            ),
            (
                "fix Name it with \"--project\" mobile",
                "Name it with --project mobile",
            ),
            (
                "fix Name it with \\--project mobile",
                "Name it with --project mobile",
            ),
            ("fix -- --project is a flag", "--project is a flag"),
            (
                "fix Name it -- with --project mobile",
                "Name it -- with --project mobile",
            ),
            (
                "fix Fail on --strict and -v too",
                "Fail on --strict and -v too",
            ),
            ("fix --strict is ignored", "--strict is ignored"),
            ("fix Add --projects mobile", "Add --projects mobile"),
            (
                "fix Add --prompt and --run to the help",
                "Add --prompt and --run to the help",
            ),
            ("fix -1 is not a price", "-1 is not a price"),
        ] {
            let expected = asked([None, None], Some("fix"), Some(words));
            assert_eq!(run(line), expected, "{line}");
        }
        assert_eq!(
            run("--project mobile"),
            asked([None, Some("mobile")], None, None)
        );

        for line in [
            "fix Fix the cart --project",
            "fix --project --workspace checkout Fix the cart",
            "fix Fix the cart --workspace --project mobile",
            "fix --project= Fix the cart",
            "fix --project ' ' Fix the cart",
            "fix --project shop --project mobile Fix the cart",
        ] {
            let refused = command(&format!("/yunta run {line}")).unwrap_err();
            let rule = refused.rule.as_deref();
            assert_eq!(rule, Some("invalid_bridge_command"), "{line}");
            assert!(
                refused.problem.contains("--"),
                "{line}: {}",
                refused.problem
            );
        }
    }

    #[test]
    fn a_command_that_does_not_make_sense_is_refused() {
        for line in [
            "/yunta",
            "/yunta dance",
            "/yunta say \"unclosed quote",
            "/yunta say",
            "/yunta grant 10 --cap dollars",
            "/yunta grant 10 --cap time",
            "/yunta grant 10 --cap bananas",
            "/yunta note plan",
        ] {
            assert!(command(line).is_err(), "{line}");
        }
    }

    #[test]
    fn a_command_names_its_run_before_its_own_words() {
        let run = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let (named, command) = parse(&format!(" --run {run} stop")).unwrap();
        assert_eq!(named.as_deref(), Some(run));
        assert_eq!(command, BridgeCommand::Stop);
    }

    #[test]
    fn invalid_commands_produce_clean_usage_without_raw_clap_or_broken_help_hints() {
        let unknown_sub = command("/yunta stopp").unwrap_err();
        assert_eq!(unknown_sub.rule.as_deref(), Some("invalid_bridge_command"));
        assert_eq!(unknown_sub.problem, "Unknown `/yunta` subcommand `stopp`.");
        let fix = unknown_sub.fix.as_deref().unwrap();
        assert!(fix.contains("Did you mean `/yunta stop`?"), "{fix}");
        assert!(fix.contains("Usage: /yunta stop [--run <id>]"), "{fix}");
        assert!(!fix.contains("--help"), "{fix}");
        assert!(!fix.contains("[OPTIONS]"), "{fix}");

        let help_flag = command("/yunta --help").unwrap_err();
        assert!(
            help_flag.problem.contains("`--help`"),
            "{}",
            help_flag.problem
        );
        let help_fix = help_flag.fix.as_deref().unwrap();
        assert!(
            help_fix.contains("Available `/yunta` commands:"),
            "{help_fix}"
        );
        assert!(help_fix.contains("Examples:"), "{help_fix}");
        assert!(!help_fix.contains("try '--help'"), "{help_fix}");

        let missing_sub = command("/yunta").unwrap_err();
        assert_eq!(
            missing_sub.problem,
            "The `/yunta` command is missing a subcommand."
        );
        assert!(missing_sub
            .fix
            .as_deref()
            .unwrap()
            .contains("/yunta run [workflow]"));

        let missing_val = command("/yunta run fix --project").unwrap_err();
        assert_eq!(
            missing_val.problem,
            "The `/yunta` command is missing a value for `--project`."
        );
        assert!(missing_val
            .fix
            .as_deref()
            .unwrap()
            .contains("Usage: /yunta run"));

        let bad_flag = command("/yunta stop --now").unwrap_err();
        assert_eq!(
            bad_flag.problem,
            "Unexpected argument `--now` for `/yunta stop`."
        );
        assert!(bad_flag
            .fix
            .as_deref()
            .unwrap()
            .contains("Usage: /yunta stop"));
    }
}
