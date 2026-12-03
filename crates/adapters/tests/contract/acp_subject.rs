//! Contract [`Subject`] implementation for [`AcpDriver`].

use std::path::Path;

use yunta_adapters::AcpDriver;
use yunta_core::port::{ProviderRuntime, SessionOpenRequest};
use yunta_core::{Capabilities, FenceLevel, ProviderConfig, ProviderId, ToolNaming};
use yunta_testkit_core::stubs;

use super::subject::{catch_interrupt, play_stub, Asks, Played, Script, Subject};
use super::wire;

/// The generic ACP driver, driving its scripted JSON-RPC stub.
pub struct AcpSubject;

#[async_trait::async_trait]
impl Subject for AcpSubject {
    fn name(&self) -> &'static str {
        "acp"
    }

    fn reads_cli_flags(&self) -> bool {
        false
    }

    fn stages_worktree_skills(&self) -> bool {
        false
    }

    fn emits_open_from_turn_stream(&self) -> bool {
        false
    }

    fn adapter(&self, mut config: ProviderConfig) -> Box<dyn ProviderRuntime> {
        catch_interrupt();
        if config.command.is_none() {
            config.command = Some(stubs::acp());
        }
        Box::new(AcpDriver::new(ProviderId::from("acp-stub"), &config))
    }

    async fn play_with_prompt(
        &self,
        cwd: &Path,
        mut req: SessionOpenRequest,
        prompt: &str,
        script: &Script,
    ) -> Played {
        if let Some(model) = &script.model {
            req.env.plain.insert(self.stub_var("MODEL"), model.clone());
        }
        req.env.plain.insert(
            self.stub_var("RPC_LOG_FILE"),
            cwd.join("contract-rpc.jsonl").display().to_string(),
        );
        play_stub(self, cwd, req, prompt, &[wire::acp_lines(script)])
            .await
            .into_iter()
            .next()
            .expect("one turn played")
    }

    async fn play_turns(
        &self,
        cwd: &Path,
        mut req: SessionOpenRequest,
        turns: &[Script],
    ) -> Vec<Played> {
        req.env.plain.insert(
            self.stub_var("RPC_LOG_FILE"),
            cwd.join("contract-rpc.jsonl").display().to_string(),
        );
        let turn_lines: Vec<Vec<String>> = turns.iter().map(wire::acp_lines).collect();
        play_stub(self, cwd, req, "turn", &turn_lines).await
    }

    fn read_back(&self, played: &Played) -> Asks {
        let log_path = played.cwd.join("contract-rpc.jsonl");
        let instructions = std::fs::read_to_string(&log_path).ok().and_then(|text| {
            text.lines().find_map(|line| {
                let v: serde_json::Value = serde_json::from_str(line).ok()?;
                if v.pointer("/msg/method").and_then(serde_json::Value::as_str)
                    == Some("session/prompt")
                {
                    v.pointer("/msg/params/prompt/0/text")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                } else {
                    None
                }
            })
        });
        Asks {
            sandbox: None,
            network: true,
            effort: None,
            model: None,
            isolated: false,
            instructions,
        }
    }

    fn version(&self) -> &'static str {
        "1.0.0"
    }

    fn expected_capabilities(&self) -> Capabilities {
        acp_capabilities()
    }

    fn stub_var(&self, knob: &str) -> String {
        format!("ACP_STUB_{knob}")
    }
}

fn acp_capabilities() -> Capabilities {
    Capabilities {
        resume_session: true,
        fence: FenceLevel::ToolCalls,
        permission_profiles: true,
        custom_agents: true,
        usage_reporting: true,
        skills: true,
        run_tools: true,
        network_isolation: false,
        tool_naming: ToolNaming::McpPrefixed,
        mid_session_token_cap: true,
    }
}
