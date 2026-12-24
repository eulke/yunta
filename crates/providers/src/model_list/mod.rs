//! What a CLI says it offers: its models, the effort levels of each, and the model a session runs
//! when none is asked for.
//!
//! [`list_models`] asks it under the launch a session of the same provider gets
//! ([`crate::launch::derive_launch`] on a read-only [`crate::launch::ResolvedProvider`]): the same
//! box, home, grants, credential and proxy, so a list names what a session can run. No question
//! is a turn of a model or opens a conversation the CLI keeps. Each CLI answers in its own way, so
//! each has a module with its question and the reading of its answer. Sorting the models into
//! families belongs to `yunta_domain::model`, which does it for every CLI alike.
//!
//! The same answers carry the account's email and organization. A module declares the fields it
//! reads and no other, nothing here writes an answer to a log, and [`NoList`] holds no part of
//! one: only the CLI's own error line, redacted and without any word that has an `@`.
//!
//! To add a CLI: a module here, an arm in [`list_models`], and what its double prints in
//! `yunta-testkit`.

mod antigravity;
mod claude;
mod codex;

use std::fmt;
use std::future::Future;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::process::ChildStdout;
use yunta_domain::config::KnownCli;
use yunta_domain::model::{models, ListedModel, ProviderModels};
use yunta_sandbox::confinement::{wrap_command, Confinement};
use yunta_sandbox::env::SecretRedactor;
use yunta_sandbox::process::{ConfinedChild, ProcessMark};

use crate::launch::{write_launch_files, ProviderLaunch};
use crate::probe::trim_detail;
use crate::transport::{finalize_session_process, spawn_stderr_tail_task, StdioWriter};

/// 15 s covers the slowest CLI seen: Claude Code takes up to 5.3 s on a quiet machine and
/// Antigravity 4.5 s over the network, and a loaded machine takes about three times as long.
pub const LIST_TIMEOUT: Duration = Duration::from_secs(15);

/// Why a CLI gave no list of models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoList {
    /// It answered, with no model in it.
    Empty,
    /// It did not answer within the bound.
    TooSlow,
    /// It could not start, refused the question or ended without an answer. In its own words when
    /// it gave any, without secrets or accounts.
    Failed(String),
}

impl fmt::Display for NoList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("it listed none"),
            Self::TooSlow => f.write_str("it did not answer in time"),
            Self::Failed(why) => f.write_str(why),
        }
    }
}

/// What a CLI said when it answered and its answer is no list.
const UNREADABLE: &str = "it answered in a form Yunta does not read";

/// The models one answer names, before they are sorted into families.
#[derive(Debug, Default, PartialEq, Eq)]
struct Offer {
    models: Vec<ListedModel>,
    /// The ID a session runs when none is asked for.
    default: Option<String>,
}

/// Asks `cli`, started as `launch` says, for its models, and waits for at most `bound`. It writes
/// the launch's files first, and ends the process with everything it started and removes the
/// private files once it has its answer. `process_mark` is the mark the launch's box carries.
pub async fn list_models(
    cli: KnownCli,
    launch: &ProviderLaunch,
    process_mark: &ProcessMark,
    redactor: &SecretRedactor,
    bound: Duration,
) -> Result<ProviderModels, NoList> {
    let private_files = write_launch_files(&launch.files).await.map_err(|err| {
        failure(
            &format!("its launch files cannot be written: {err}"),
            redactor,
        )
    })?;
    let question = Question {
        launch,
        process_mark,
        redactor,
        bound,
    };
    let answer = match cli {
        KnownCli::Claude => claude::ask(&question).await,
        KnownCli::Codex => codex::ask(&question).await,
        KnownCli::Antigravity => antigravity::ask(&question).await,
    };
    private_files.remove_now();
    let offer = answer?;
    if offer.models.is_empty() {
        return Err(NoList::Empty);
    }
    Ok(ProviderModels {
        cli: Some(cli),
        default_model: offer.default,
        models: models(Some(cli), offer.models),
    })
}

/// One CLI to ask, and how long it may take.
struct Question<'a> {
    launch: &'a ProviderLaunch,
    process_mark: &'a ProcessMark,
    redactor: &'a SecretRedactor,
    bound: Duration,
}

/// Why a conversation gave no answer.
enum Silence {
    /// The CLI ended first. Its exit and its error output say why.
    Ended,
    /// The CLI said this instead of an answer.
    Said(String),
}

impl Question<'_> {
    /// Starts the CLI in `confinement` with `args`, lets `talk` have its input and output within
    /// the bound, and ends it with everything it started.
    async fn converse<T, F>(
        &self,
        confinement: &Confinement,
        args: &[String],
        talk: impl FnOnce(StdioWriter, ChildStdout) -> F,
    ) -> Result<T, NoList>
    where
        F: Future<Output = Result<T, Silence>>,
    {
        let failed = |why: &str| failure(why, self.redactor);
        let wrapped = wrap_command(confinement, &self.launch.program, args)
            .map_err(|err| failed(&format!("it cannot be confined: {err}")))?;
        let mut confined = ConfinedChild::spawn(wrapped, self.process_mark.clone())
            .map_err(|err| failed(&format!("it did not start: {err}")))?;
        let killer = confined.killer();
        let child = &mut confined.child;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(failed("it started without its pipes"));
        };
        let stderr = spawn_stderr_tail_task(stderr);
        let told = tokio::time::timeout(self.bound, talk(StdioWriter::new(stdin), stdout)).await;
        let ended = matches!(told, Ok(Err(Silence::Ended)));
        let (exit, stderr) = finalize_session_process(confined, &killer, stderr, !ended).await;
        match told {
            Ok(Ok(answer)) => Ok(answer),
            Ok(Err(Silence::Ended)) => Err(self.ended(exit, &stderr)),
            Ok(Err(Silence::Said(why))) => Err(failed(&why)),
            Err(_) => Err(NoList::TooSlow),
        }
    }

    /// The failure of a CLI that ended without an answer: what it calls its error, else the last
    /// line it said, else its exit. Antigravity logs hundreds of lines around its own.
    fn ended(&self, exit: Option<i32>, stderr: &str) -> NoList {
        let mut said = stderr.lines().rev().map(str::trim);
        let named = said.clone().find_map(|line| line.strip_prefix("Error: "));
        let said = named.or_else(|| said.find(|line| !line.is_empty()));
        match (said, exit) {
            (Some(line), _) => failure(line, self.redactor),
            (None, Some(code)) => NoList::Failed(format!("it ended with exit {code}")),
            (None, None) => NoList::Failed("it ended without an answer".to_owned()),
        }
    }
}

/// `why` as a person may read it: no secret, no account, on one bounded line.
fn failure(why: &str, redactor: &SecretRedactor) -> NoList {
    let why = redactor.redact(why);
    let words = why.split_whitespace().map(|word| {
        if word.contains('@') {
            "[account]"
        } else {
            word
        }
    });
    NoList::Failed(trim_detail(&words.collect::<Vec<_>>().join(" ")))
}

/// Puts `default` in the list when the CLI runs a model it does not list, as
/// `claude-opus-5-5[1m]`. It takes the levels of the model its ID is a variant of.
fn join_default(models: &mut Vec<ListedModel>, default: &str) {
    if models.iter().any(|model| model.id == default) {
        return;
    }
    let base = default.split('[').next().unwrap_or(default);
    let base = models.iter().find(|model| model.id == base).cloned();
    models.push(ListedModel {
        id: default.to_owned(),
        name: None,
        newest: false,
        ..base.unwrap_or_default()
    });
}

/// The entries that can be read. One a newer CLI writes in another way leaves the others.
fn readable<T: DeserializeOwned>(entries: Vec<Value>) -> Vec<T> {
    let read = entries.into_iter().map(serde_json::from_value);
    read.filter_map(Result::ok).collect()
}

/// `text` without its surrounding space, or `None` when nothing is left.
fn filled(text: Option<String>) -> Option<String> {
    let text = text?.trim().to_owned();
    (!text.is_empty()).then_some(text)
}
