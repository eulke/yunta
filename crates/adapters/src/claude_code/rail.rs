//! How the `claude` CLI's hooks ask the engine, and what they read back.
//!
//! The CLI runs a `PreToolUse` hook before every file-editing tool and
//! hands it the call as JSON on stdin. Exit 2 with the reason on stderr
//! is how that hook denies a call; exit 0 lets it through. What the engine
//! answers is the engine's — this module only translates.

use std::path::PathBuf;

use serde_json::Value;
use yunta_core::port::{CodecError, HookReply, RailCodec};
use yunta_core::rail::answer::WriteAnswer;
use yunta_core::rail::window::write_hook_cli_seconds;
use yunta_core::rail::{RailAct, RailCall, RailCommand, RailEvent};
use yunta_core::{ModelName, SessionId};

/// The tools this adapter's write hook matches: every one that writes a
/// file.
const WRITING_TOOLS: &str = "Edit|Write|MultiEdit|NotebookEdit";

pub(crate) struct ClaudeRailCodec;

impl RailCodec for ClaudeRailCodec {
    fn decode(&self, event: RailEvent, stdin: &[u8]) -> Result<RailCall, CodecError> {
        let call: Value = serde_json::from_slice(stdin)?;
        let session_id = call
            .get("session_id")
            .and_then(Value::as_str)
            .and_then(|id| id.parse::<SessionId>().ok())
            .ok_or(CodecError::MissingField("session_id"))?;
        // A model the CLI names is read onto the call; a name that is not a
        // valid model name is read as no name.
        let model = call
            .get("model")
            .and_then(Value::as_str)
            .and_then(|model| model.parse::<ModelName>().ok());
        let act = match event {
            RailEvent::BeforeWrite => {
                let input = call.get("tool_input").unwrap_or(&Value::Null);
                // `NotebookEdit` names its target `notebook_path`; every
                // other writing tool names it `file_path`.
                let path = ["file_path", "notebook_path"]
                    .iter()
                    .find_map(|field| input.get(*field).and_then(Value::as_str))
                    .ok_or(CodecError::MissingField("tool_input.file_path"))?;
                RailAct::BeforeWrite {
                    paths: vec![PathBuf::from(path)],
                }
            }
        };
        Ok(RailCall {
            session_id,
            act,
            model,
        })
    }

    fn before_write(&self, answer: &WriteAnswer) -> HookReply {
        crate::session::before_write_reply(answer)
    }
}

/// The `--settings` document that installs the write hook — the one place
/// this adapter states how its CLI is told to ask — beside the `sandbox`
/// its commands run in, when they are confined.
pub(crate) fn settings_json(command: &RailCommand, sandbox: Option<serde_json::Value>) -> String {
    let hook = command
        .argv(&super::ID, RailEvent::BeforeWrite)
        .iter()
        .map(|part| crate::session::sh_quoted(part))
        .collect::<Vec<_>>()
        .join(" ");
    let hooks = serde_json::Map::from_iter([(
        "PreToolUse".to_string(),
        serde_json::json!([{
            "matcher": WRITING_TOOLS,
            "hooks": [{
                "type": "command",
                "command": hook,
                "timeout": write_hook_cli_seconds(),
            }],
        }]),
    )]);
    let mut settings = serde_json::Map::new();
    settings.insert("hooks".to_string(), serde_json::Value::Object(hooks));
    if let Some(sandbox) = sandbox {
        settings.insert("sandbox".to_string(), sandbox);
    }
    serde_json::Value::Object(settings).to_string()
}

#[cfg(test)]
mod tests {
    use yunta_core::rail::answer::{WriteRefusal, REFUSAL_MARKER};

    use super::*;

    fn decoded(call: &[u8]) -> Result<RailCall, CodecError> {
        ClaudeRailCodec.decode(RailEvent::BeforeWrite, call)
    }

    #[test]
    fn a_notebook_edit_names_its_target_by_its_own_field() {
        let call = br#"{"session_id":"s-1","tool_name":"NotebookEdit","tool_input":{"notebook_path":"a.ipynb"}}"#;
        assert_eq!(
            decoded(call).unwrap().act,
            RailAct::BeforeWrite {
                paths: vec![PathBuf::from("a.ipynb")]
            }
        );
    }

    #[test]
    fn a_call_with_no_path_at_all_is_a_call_this_codec_cannot_read() {
        let call = br#"{"session_id":"s-1","tool_name":"Write","tool_input":{}}"#;
        assert!(matches!(decoded(call), Err(CodecError::MissingField(_))));
    }

    #[test]
    fn a_call_that_names_no_session_is_a_call_this_codec_cannot_read() {
        let call = br#"{"tool_name":"Write","tool_input":{"file_path":"a.rs"}}"#;
        assert!(matches!(
            decoded(call),
            Err(CodecError::MissingField("session_id"))
        ));
    }

    #[test]
    fn a_model_the_cli_names_is_read_onto_the_call() {
        let named = br#"{"session_id":"s-1","model":"claude-sonnet-4","tool_name":"Edit","tool_input":{"file_path":"a.rs"}}"#;
        let unnamed =
            br#"{"session_id":"s-1","tool_name":"Edit","tool_input":{"file_path":"a.rs"}}"#;
        assert_eq!(
            decoded(named).unwrap().model.map(|model| model.to_string()),
            Some("claude-sonnet-4".to_string())
        );
        assert!(decoded(unnamed).unwrap().model.is_none());
    }

    #[test]
    fn settings_json_installs_only_pre_tool_use_hook() {
        let command = RailCommand::new(PathBuf::from("/bin/yunta"));
        let settings: Value = serde_json::from_str(&settings_json(&command, None)).unwrap();
        let hooks = &settings["hooks"];
        assert!(hooks.get("Stop").is_none());
        assert!(hooks.get("PostToolUse").is_none());
        let before = &hooks["PreToolUse"][0];
        assert_eq!(before["matcher"], WRITING_TOOLS);
        assert!(before["hooks"][0]["command"]
            .as_str()
            .is_some_and(|cmd| cmd.ends_with("rail claude-code before-write")));
    }

    #[test]
    fn a_refusal_is_exit_two_with_the_reason_on_stderr() {
        let refusal = WriteRefusal::try_from(format!("{REFUSAL_MARKER}no")).unwrap();
        let reply = ClaudeRailCodec.before_write(&WriteAnswer::Refuse { reason: refusal });
        assert_eq!(
            (reply.exit, reply.stderr),
            (2, format!("{REFUSAL_MARKER}no").into_bytes())
        );
    }
}
