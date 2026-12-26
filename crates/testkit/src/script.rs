//! Scripted scenario definitions shared by `fake-claude`, `fake-codex`, and `fake-acp`.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::models::{DoubleModel, ACCOUNT};

/// Script loaded by a compiled protocol double via `--script <path>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoubleScript {
    pub session_id: String,
    #[serde(default = "default_true")]
    pub supports_load_session: bool,
    #[serde(default)]
    pub expect_resume_id: Option<String>,
    /// When true, the double fails if a model override flag/field/RPC is sent.
    #[serde(default)]
    pub expect_no_model: bool,
    /// When set, the double fails unless this exact ID is asked for, on a new session and on a
    /// resumed one.
    #[serde(default)]
    pub expect_model: Option<String>,
    /// When set, the double verifies that the exact effort level is forwarded by the driver.
    #[serde(default)]
    pub expect_effort: Option<String>,
    /// Concrete resolved model reported by the double in its handshake/init metadata.
    #[serde(default)]
    pub resolved_model: Option<String>,
    /// The models the double offers: what it answers when it is asked for them, and what an ACP
    /// session says it can run.
    #[serde(default)]
    pub models: Vec<DoubleModel>,
    /// When true, `fake-codex` verifies `~/.codex/config.toml` is readable during `model/list`.
    #[serde(default)]
    pub expect_codex_config_readable: bool,
    /// What the double does when it is asked for its models.
    #[serde(default)]
    pub model_list: ModelListAnswer,
    pub turns: Vec<Vec<TurnAction>>,
}

impl Default for DoubleScript {
    fn default() -> Self {
        Self {
            session_id: String::new(),
            supports_load_session: true,
            expect_resume_id: None,
            expect_no_model: false,
            expect_model: None,
            expect_effort: None,
            resolved_model: None,
            models: Vec::new(),
            expect_codex_config_readable: false,
            model_list: ModelListAnswer::Models,
            turns: Vec::new(),
        }
    }
}

/// What a double does when it is asked for its models.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelListAnswer {
    /// Offers [`DoubleScript::models`].
    #[default]
    Models,
    /// Refuses, as a CLI with nobody logged in, and names the account that was.
    Refuses,
    /// Never answers.
    Hangs,
}

/// What a double says when it refuses to list its models.
#[must_use]
pub fn list_refusal() -> String {
    format!("Session expired for {ACCOUNT}, log in again")
}

/// Stops the double here until its process is killed.
pub fn hang() -> ! {
    loop {
        std::thread::park();
    }
}

fn default_true() -> bool {
    true
}

/// One deterministic action executed by a protocol double during a turn.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum TurnAction {
    Voice {
        text: String,
    },
    /// Emits streaming deltas before the final assistant frame (for dedup testing).
    StreamedVoice {
        chunks: Vec<String>,
    },
    Notice {
        message: String,
    },
    Usage {
        input: u64,
        output: u64,
        cached: u64,
    },
    /// Blocks silently reading stdin until closed/killed (tests idle watchdog -> Silent).
    HangSilent,
    /// Keeps the turn open until the test lets it go, by [`wait_for_release`].
    WaitForRelease {
        fifo: String,
    },
    RequestWrite {
        call_id: String,
        path: String,
        content: String,
        #[serde(default)]
        fail_after_allow: bool,
    },
    RequestCommand {
        call_id: String,
        command: String,
        #[serde(default)]
        disable_sandbox: bool,
    },
    /// Exercises Codex `applyPatchApproval` wire payloads (`fileChanges` map + `grantRoot`).
    RequestApplyPatch {
        call_id: String,
        path: String,
        content: String,
        #[serde(default)]
        grant_root: Option<String>,
    },
    /// Exercises Codex `execCommandApproval` wire payloads (`command` argv array + `networkApprovalContext`).
    RequestExecCommandArgv {
        call_id: String,
        command_argv: Vec<String>,
        #[serde(default)]
        network_escalation: bool,
    },
    /// Spawns a background grandchild inheriting stderr, prints `stderr`, and exits with `code`.
    SpawnStderrHolderAndExit {
        code: i32,
        stderr: String,
    },
    RequestUnknownTool {
        call_id: String,
        tool: String,
    },
    CallBridgeTool {
        tool: String,
        arg: String,
    },
    PrintEnv,
    /// Loads the person's own content from where the real CLI loads it and says what it loaded
    /// as voice, by [`crate::personal::personal_report`].
    ReportPersonalContent,
    WaitForInterrupt,
    FailTurn {
        message: String,
    },
    /// Fails the turn because the provider does not run the model, named as each protocol names
    /// it apart from its words. An ACP agent refuses it before any turn.
    RefuseModel,
    /// Another model answers from here on, said in each CLI's own messages. Claude Code goes back
    /// to its own at the next turn, but for the trigger `refusal`, which holds for the session,
    /// and which it answers as [`Self::RefuseRequest`] when its own switch is off. Codex goes back
    /// at the next turn. An ACP agent stays.
    SwapModel {
        to: String,
        /// Claude Code's word for why. Without one it says nothing, as behind a gateway, and only
        /// its answers name the model. Codex always gives one reason, and an ACP agent none.
        #[serde(default)]
        trigger: Option<String>,
    },
    /// The model does not take the request because it is flagged as unsafe, and Claude Code goes
    /// on with no other one: it ends the turn there, and stays. The other CLIs fail the turn.
    RefuseRequest,
    ExitWithCode {
        code: i32,
        stderr: String,
    },
}

/// Loads a [`DoubleScript`] from a JSON file path.
pub fn load_script(path: &Path) -> Result<DoubleScript, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read script `{}`: {e}", path.display()))?;
    serde_json::from_str(&raw).map_err(|e| format!("invalid script JSON: {e}"))
}

/// Reads the FIFO at `fifo` to its end. Opening it waits for a writer, and its end comes when
/// the writer closes it, so a test that opens the FIFO for writing knows the double is waiting,
/// and lets it go by closing it.
pub fn wait_for_release(fifo: &str) -> Result<(), String> {
    std::fs::read(fifo)
        .map(drop)
        .map_err(|e| format!("cannot wait on `{fifo}`: {e}"))
}

/// Parses `--script <path>` from process arguments.
pub fn find_script_arg(args: &[String]) -> Option<String> {
    args.windows(2)
        .find(|w| w.first().map(String::as_str) == Some("--script"))
        .and_then(|w| w.get(1).cloned())
}

/// The key of the model provider `args` point Codex at, by the last `-c model_provider="<key>"`,
/// or its own.
pub fn codex_model_provider(args: &[String]) -> &str {
    args.iter()
        .rev()
        .find_map(|arg| arg.strip_prefix("model_provider="))
        .map_or("openai", |key| key.trim_matches('"'))
}

/// Calls `yunta session-bridge --socket <sock>` with an MCP `tools/call` request
/// and returns the text response.
pub fn invoke_bridge_tool(
    yunta_bin: &Path,
    socket_path: &Path,
    tool: &str,
    arg: &str,
) -> Result<String, String> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut child = Command::new(yunta_bin)
        .args(["session-bridge", "--socket", &socket_path.to_string_lossy()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot spawn session-bridge: {e}"))?;

    let arguments = if arg.trim_start().starts_with('{') {
        serde_json::from_str::<serde_json::Value>(arg)
            .unwrap_or_else(|_| serde_json::json!({ "message": arg }))
    } else {
        serde_json::json!({ "message": arg })
    };
    let init = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "yunta-test-bridge", "version": "0.1.0" }
        }
    });
    let initialized = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    let req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": tool,
            "arguments": arguments
        }
    });

    if let Some(mut stdin) = child.stdin.take() {
        let payload = format!("{init}\n{initialized}\n{req}\n");
        stdin
            .write_all(payload.as_bytes())
            .map_err(|e| format!("write bridge stdin: {e}"))?;
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("wait bridge: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "session-bridge failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let call_line = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
        .find(|v| v.get("id").and_then(serde_json::Value::as_u64) == Some(2))
        .ok_or_else(|| format!("missing tools/call response (id=2) in bridge output: {stdout}"))?;
    let text = call_line
        .get("result")
        .and_then(|r| r.get("content"))
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("text"))
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .to_string();
    Ok(text)
}

/// `actions` with [`TurnAction::ReportPersonalContent`] answered as the voice line a double of
/// `cli`, started with `args`, says.
#[must_use]
pub fn with_personal_report(
    actions: Vec<TurnAction>,
    cli: crate::personal::PersonalCli,
    args: &[String],
) -> Vec<TurnAction> {
    actions
        .into_iter()
        .map(|action| match action {
            TurnAction::ReportPersonalContent => TurnAction::Voice {
                text: crate::personal::personal_report(cli, args),
            },
            other => other,
        })
        .collect()
}
