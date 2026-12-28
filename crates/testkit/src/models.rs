//! What each CLI answers when it is asked for its models, derived from one list, so a test says
//! what a CLI offers and never how that CLI writes it.
//!
//! The compiled doubles answer with [`DoubleScript::models`](crate::script::DoubleScript::models).
//! A test of the daemon, which finds a CLI on its account's `PATH`, plants a small one there with
//! [`plant_cli`]. Both answers carry the account a real one does, [`ACCOUNT`], so a test can say
//! it goes nowhere.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use yunta_domain::config::KnownCli;

use crate::host::plant_program;
use crate::quota::{
    antigravity_usage, claude_usage, codex_account, codex_rate_limits, DoubleWindow,
};

/// The email of the invented account in every answer.
pub const ACCOUNT: &str = "ada@example.com";

/// What a planted program is started with when nobody asks it anything.
const PLANTED: &str = "planted";

/// One model a double offers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DoubleModel {
    pub id: String,
    pub name: Option<String>,
    pub about: Option<String>,
    /// Weakest first.
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
    /// Whether Claude Code's alias of its family leads to it.
    pub newest: bool,
    /// Whether a session runs it when none is asked for.
    pub default: bool,
}

impl DoubleModel {
    /// A model with an ID, a name and its levels, and nothing else said of it.
    #[must_use]
    pub fn new(id: &str, name: &str, efforts: &[&str]) -> Self {
        Self {
            id: id.to_owned(),
            name: Some(name.to_owned()),
            efforts: efforts.iter().map(|level| (*level).to_owned()).collect(),
            ..Self::default()
        }
    }

    /// The same model, which a session runs at `effort` when nothing is asked for.
    #[must_use]
    pub fn by_default(self, effort: Option<&str>) -> Self {
        Self {
            default: true,
            default_effort: effort.map(str::to_owned),
            ..self
        }
    }

    /// The same model, which the alias of its family leads to.
    #[must_use]
    pub fn newest(self) -> Self {
        Self {
            newest: true,
            ..self
        }
    }

    fn called(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }
}

/// Claude Code's answer to `initialize`: an entry for the default, one under the alias of each
/// newest model, and every other one under its ID.
#[must_use]
pub fn claude_initialize(models: &[DoubleModel]) -> Value {
    let entry = |value: &str, model: &DoubleModel| {
        json!({
            "value": value,
            "resolvedModel": model.id,
            "displayName": model.called(),
            "description": model.about,
            "supportsEffort": !model.efforts.is_empty(),
            "supportedEffortLevels": model.efforts,
        })
    };
    let default = models.iter().filter(|model| model.default);
    let mut entries: Vec<Value> = default.map(|model| entry("default", model)).collect();
    entries.extend(models.iter().map(|model| {
        let alias = model.id.split('-').nth(1).filter(|_| model.newest);
        entry(alias.unwrap_or(&model.id), model)
    }));
    json!({
        "models": entries,
        "account": { "email": ACCOUNT, "organization": "Example" },
    })
}

/// Claude Code's answer to `get_settings`.
#[must_use]
pub fn claude_settings(models: &[DoubleModel]) -> Value {
    let default = models.iter().find(|model| model.default);
    json!({
        "applied": {
            "model": default.map(|model| &model.id),
            "effort": default.and_then(|model| model.default_effort.as_ref()),
        },
        "effective": { "forceLoginOrgUUID": ACCOUNT },
    })
}

/// Codex's result of `model/list`. It recommends no model: [`codex_config`] says the default, as
/// when the person configured one.
#[must_use]
pub fn codex_model_list(models: &[DoubleModel]) -> Value {
    let data = models.iter().map(|model| {
        let levels = model.efforts.iter();
        let levels = levels.map(|level| json!({ "reasoningEffort": level, "description": level }));
        json!({
            "id": model.id,
            "model": model.id,
            "displayName": model.called(),
            "description": model.about.clone().unwrap_or_default(),
            "hidden": false,
            "isDefault": false,
            "defaultReasoningEffort": model.default_effort,
            "supportedReasoningEfforts": levels.collect::<Vec<_>>(),
        })
    });
    json!({ "data": data.collect::<Vec<_>>(), "nextCursor": null })
}

/// Codex's result of `config/read`.
#[must_use]
pub fn codex_config(models: &[DoubleModel]) -> Value {
    let default = models.iter().find(|model| model.default);
    json!({
        "config": { "model": default.map(|model| &model.id), "user": ACCOUNT },
        "origins": {},
    })
}

/// What `agy models` prints: a line for each level of each model, the strongest first.
#[must_use]
pub fn antigravity_models(models: &[DoubleModel]) -> String {
    let lines = models.iter().flat_map(|model| {
        let whole = model.efforts.is_empty();
        let whole = whole.then(|| format!("{}\t{}\n", model.id, model.called()));
        let levels = model.efforts.iter().rev().map(|level| {
            let shown = match level.as_str() {
                "xhigh" => "XHigh".to_owned(),
                level => yunta_domain::model::effort_name(level),
            };
            format!("{}-{level}\t{} ({shown})\n", model.id, model.called())
        });
        whole.into_iter().chain(levels)
    });
    lines.collect()
}

/// What `cli` prints when it is asked for its models or for what is left of its plan, for
/// [`plant_cli`] and [`plant_cli_on_a_plan`].
fn answers(cli: KnownCli, models: &[DoubleModel], plan: &[DoubleWindow]) -> String {
    match cli {
        KnownCli::Claude => {
            let reply = |id: &str, answer: Value| {
                let response = json!({
                    "subtype": "success",
                    "request_id": id,
                    "response": answer,
                });
                json!({ "type": "control_response", "response": response })
            };
            // It answers what is used only to who skips the transcripts of the week: the real one
            // reads them all first, for longer than anybody waits.
            format!(
                "case $(cat) in\n  *'\"skip_behaviors\":true'*) second='{}' ;;\n  \
                 *get_usage*) exit 1 ;;\n  *) second='{}' ;;\nesac\n\
                 printf '%s\\n' '{}' \"$second\"\n",
                reply("1", claude_usage(plan)),
                reply("1", claude_settings(models)),
                reply("0", claude_initialize(models)),
            )
        }
        KnownCli::Codex => {
            let answers = [
                ("initialize", json!({ "userAgent": "codex" })),
                ("model/list", codex_model_list(models)),
                ("config/read", codex_config(models)),
                ("account/read", codex_account(false)),
                ("account/rateLimits/read", codex_rate_limits(plan)),
            ];
            let answers = answers
                .map(|(method, result)| format!("    *'\"{method}\"'*) answer '{result}' ;;\n"));
            format!(
                r#"answer() {{
  id=${{line#*\"id\":}}
  printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "${{id%%[,\}}]*}}" "$1"
}}
while IFS= read -r line; do
  case $line in
{}  esac
done
"#,
                answers.concat()
            )
        }
        KnownCli::Antigravity => format!(
            "echo 'Fetching from the server...' >&2\n\
             case $1 in\n  models) printf '%s' '{}' ;;\n  usage) printf '%s' '{}' ;;\n  *) exit 1 ;;\nesac\n",
            antigravity_models(models),
            antigravity_usage(plan),
        ),
    }
}

/// Writes in `dir` an executable under the name of `cli` that offers `models` and runs no
/// session, and returns its path. Each start adds a line to the file [`starts`] counts.
///
/// # Panics
///
/// When it cannot be written, or a name in `models` has a quote the shell would read.
pub fn plant_cli(dir: &Path, cli: KnownCli, models: &[DoubleModel]) -> PathBuf {
    let quoted = models.iter().any(|model| model.called().contains('\''));
    assert!(!quoted, "a double's names have no single quote");
    let path = dir.join(cli.profile().binary);
    plant_and_start(&path, &answers(cli, models, &[]));
    path
}

/// The same for one that offers no model and is signed in to a plan with `windows`, or to none
/// when there are none.
///
/// # Panics
///
/// When it cannot be written.
pub fn plant_cli_on_a_plan(dir: &Path, cli: KnownCli, windows: &[DoubleWindow]) -> PathBuf {
    let path = dir.join(cli.profile().binary);
    plant_and_start(&path, &answers(cli, &[], windows));
    path
}

/// Replaces the executable [`plant_cli`] wrote at `path` with one that says `error` and fails.
/// Its starts go on counting from the ones of the first.
///
/// # Panics
///
/// When it cannot be written, or `error` has a quote the shell would read.
pub fn break_cli(path: &Path, error: &str) {
    assert!(!error.contains('\''), "an error of a double has no quote");
    plant_and_start(path, &format!("echo '{error}' >&2\nexit 1\n"));
}

/// Writes at `path` a shell program that counts each start and does `body`, and starts it once
/// uncounted: macOS assesses a new program on its first start, and under load that alone takes
/// longer than a CLI has to list its models. Linux refuses a program that somebody can still
/// write, and what another thread is starting holds a copy of this file until its exec, so the
/// first start waits for it.
fn plant_and_start(path: &Path, body: &str) {
    // Counting fails in a box that cannot write there, and the answer matters more.
    let count = counter(path);
    let count = count.display();
    let text = format!(
        "#!/bin/sh\n[ \"$1\" = {PLANTED} ] && exit 0\n(echo start >>'{count}') 2>/dev/null\n{body}"
    );
    plant_program(path, &text);
    let started = loop {
        match Command::new(path).arg(PLANTED).status() {
            Err(err) if err.kind() == ErrorKind::ExecutableFileBusy => std::thread::yield_now(),
            started => break started,
        }
    };
    assert!(
        started.as_ref().is_ok_and(ExitStatus::success),
        "cannot start `{}`: {started:?}",
        path.display()
    );
}

/// How often the executable [`plant_cli`] wrote at `path` started, where its box lets it count.
#[must_use]
pub fn starts(path: &Path) -> usize {
    std::fs::read_to_string(counter(path)).map_or(0, |starts| starts.lines().count())
}

fn counter(path: &Path) -> PathBuf {
    path.with_extension("starts")
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// Tests plant their CLIs beside others that start programs of their own.
    ///
    /// Reached by: `crates/testkit/src/host.rs`
    #[test]
    fn a_planted_cli_starts_while_other_threads_start_programs() {
        let dir = tempfile::tempdir().expect("a folder");
        std::thread::scope(|scope| {
            let plants = Arc::new(scope.spawn(|| {
                for _ in 0..200 {
                    plant_cli(dir.path(), KnownCli::Claude, &[]);
                }
            }));
            for _ in 0..4 {
                let plants = Arc::clone(&plants);
                scope.spawn(move || {
                    while !plants.is_finished() {
                        Command::new("true").status().expect("start a program");
                    }
                });
            }
        });
    }
}
