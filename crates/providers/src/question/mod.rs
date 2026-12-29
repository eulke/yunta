//! Asking a CLI something it answers without a turn of a model.
//!
//! A [`Question`] goes to the CLI under the launch a session of the same provider gets
//! ([`crate::launch::derive_launch`] on a read-only [`crate::launch::ResolvedProvider`]): the same
//! box, home, grants, credential and proxy. It opens no conversation the CLI keeps, and the
//! process ends with everything it started once it has answered. What each CLI is asked, and how
//! its answer is read, is in the module of what it is asked for: [`crate::model_list`] and
//! [`crate::quota`]. The ways to talk that both share are here: a control request to Claude Code
//! (`claude`), a call to Codex's app server (`codex`) and a command that prints
//! ([`Question::print`]).
//!
//! The answers carry the account's email and organization. Whoever reads one declares the fields
//! it reads and no other, nothing writes an answer to a log, and [`NoAnswer`] holds no part of
//! one: only the CLI's own error line, redacted and without any word that has an `@`.

pub(crate) mod claude;
pub(crate) mod codex;

use std::fmt;
use std::future::Future;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::process::ChildStdout;
use yunta_sandbox::confinement::{wrap_command, Confinement};
use yunta_sandbox::env::SecretRedactor;
use yunta_sandbox::process::{ConfinedChild, ProcessMark};

use crate::launch::{write_launch_files, ProviderLaunch};
use crate::probe::{run_confined_oneshot, trim_detail};
use crate::transport::{finalize_session_process, spawn_stderr_tail_task, StdioWriter};

/// Why a CLI gave no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoAnswer {
    /// It did not answer within the bound.
    TooSlow,
    /// It could not start, refused the question or ended without an answer. In its own words when
    /// it gave any, without secrets or accounts.
    Failed(String),
}

impl fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooSlow => f.write_str("it did not answer in time"),
            Self::Failed(why) => f.write_str(why),
        }
    }
}

/// What a CLI said when it answered and its answer has nothing that was asked for.
pub(crate) const UNREADABLE: &str = "it answered in a form Yunta does not read";

/// One CLI to ask, and how long it may take. `process_mark` is the mark the launch's box carries.
pub(crate) struct Question<'a> {
    pub(crate) launch: &'a ProviderLaunch,
    pub(crate) process_mark: &'a ProcessMark,
    pub(crate) redactor: &'a SecretRedactor,
    pub(crate) bound: Duration,
}

/// Why a conversation gave no answer.
pub(crate) enum Silence {
    /// The CLI ended first. Its exit and its error output say why.
    Ended,
    /// The CLI said this instead of an answer.
    Said(String),
}

impl Silence {
    pub(crate) fn unreadable() -> Self {
        Self::Said(UNREADABLE.to_owned())
    }
}

impl Question<'_> {
    /// Writes the files of the launch, lets `asked` have its answer, and removes the private ones.
    pub(crate) async fn put<T>(
        &self,
        asked: impl Future<Output = Result<T, NoAnswer>>,
    ) -> Result<T, NoAnswer> {
        let private_files = write_launch_files(&self.launch.files)
            .await
            .map_err(|err| self.failure(&format!("its launch files cannot be written: {err}")))?;
        let answer = asked.await;
        private_files.remove_now();
        answer
    }

    /// Starts the CLI in `confinement` with `args`, lets `talk` have its input and output within
    /// the bound, and ends it with everything it started.
    async fn converse<T, F>(
        &self,
        confinement: &Confinement,
        args: &[String],
        talk: impl FnOnce(StdioWriter, ChildStdout) -> F,
    ) -> Result<T, NoAnswer>
    where
        F: Future<Output = Result<T, Silence>>,
    {
        let wrapped = wrap_command(confinement, &self.launch.program, args)
            .map_err(|err| self.failure(&format!("it cannot be confined: {err}")))?;
        let mut confined = ConfinedChild::spawn(wrapped, self.process_mark.clone())
            .map_err(|err| self.failure(&format!("it did not start: {err}")))?;
        let killer = confined.killer();
        let child = &mut confined.child;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(self.failure("it started without its pipes"));
        };
        let stderr = spawn_stderr_tail_task(stderr);
        let told = tokio::time::timeout(self.bound, talk(StdioWriter::new(stdin), stdout)).await;
        let ended = matches!(told, Ok(Err(Silence::Ended)));
        let (exit, stderr) = finalize_session_process(confined, &killer, stderr, !ended).await;
        match told {
            Ok(Ok(answer)) => Ok(answer),
            Ok(Err(Silence::Ended)) => Err(self.ended(exit, &stderr)),
            Ok(Err(Silence::Said(why))) => Err(self.failure(&why)),
            Err(_) => Err(NoAnswer::TooSlow),
        }
    }

    /// What the CLI prints when it runs with `args` alone: the launch's own arguments belong to a
    /// session.
    pub(crate) async fn print(&self, args: &[&str]) -> Result<String, NoAnswer> {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let printed = run_confined_oneshot(
            &self.launch.confinement,
            &self.launch.program,
            &args,
            self.process_mark,
            self.bound,
        )
        .await
        .map_err(|why| self.failure(&why))?;
        if printed.timed_out {
            return Err(NoAnswer::TooSlow);
        }
        if printed.exit_code != Some(0) {
            return Err(self.ended(printed.exit_code, &printed.stderr));
        }
        Ok(printed.stdout)
    }

    /// The failure of a CLI that ended without an answer: what it calls its error, else the last
    /// line it said, else its exit. Antigravity logs hundreds of lines around its own.
    fn ended(&self, exit: Option<i32>, stderr: &str) -> NoAnswer {
        let mut said = stderr.lines().rev().map(str::trim);
        let named = said.clone().find_map(|line| line.strip_prefix("Error: "));
        let said = named.or_else(|| said.find(|line| !line.is_empty()));
        match (said, exit) {
            (Some(line), _) => self.failure(line),
            (None, Some(code)) => NoAnswer::Failed(format!("it ended with exit {code}")),
            (None, None) => NoAnswer::Failed("it ended without an answer".to_owned()),
        }
    }

    /// `why` as a person may read it: no secret, no account, on one bounded line.
    pub(crate) fn failure(&self, why: &str) -> NoAnswer {
        let why = self.redactor.redact(why);
        let words = why.split_whitespace().map(|word| {
            if word.contains('@') {
                "[account]"
            } else {
                word
            }
        });
        NoAnswer::Failed(trim_detail(&words.collect::<Vec<_>>().join(" ")))
    }
}

/// The entries that can be read. One a newer CLI writes in another way leaves the others.
pub(crate) fn readable<T: DeserializeOwned>(entries: Vec<Value>) -> Vec<T> {
    let read = entries.into_iter().map(serde_json::from_value);
    read.filter_map(Result::ok).collect()
}
