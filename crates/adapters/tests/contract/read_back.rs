//! Reading back what an adapter asked of its CLI from its argv and worktree,
//! plus rendering contract scripts as mock fixtures.

use serde_json::{json, Value};
use yunta_adapters::MockFixture;

use super::subject::{Asks, Played, Script};
use super::wire;

/// The fixture that plays `turns` as one session, written as YAML and read
/// back by the mock's own parser.
pub(super) fn mock_fixture(turns: &[Script]) -> MockFixture {
    let session = if turns.len() == 1 {
        let script = &turns[0];
        let steps: Vec<Value> = script.steps.iter().map(wire::mock_step).collect();
        let mut session = json!({ "steps": steps, "outcome": wire::mock_outcome(&script.outcome) });
        if let Some(model) = &script.model {
            session["model"] = json!(model);
        }
        session
    } else {
        let turn_docs: Vec<Value> = turns
            .iter()
            .map(|script| {
                let steps: Vec<Value> = script.steps.iter().map(wire::mock_step).collect();
                json!({ "steps": steps, "outcome": wire::mock_outcome(&script.outcome) })
            })
            .collect();
        let mut session = json!({ "turns": turn_docs });
        if let Some(model) = turns.first().and_then(|s| s.model.as_ref()) {
            session["model"] = json!(model);
        }
        session
    };
    let document = json!({ "sessions": [session] });
    let yaml = yunta_core::yaml::to_string(&document).expect("the script renders as YAML");
    MockFixture::parse_without_a_run(&yaml).expect("the script is a fixture")
}

/// What a claude-code session asks, read back from its flags and from the
/// `--settings` document that carries its sandbox.
pub(super) fn read_claude(played: &Played) -> Asks {
    let argv = &played.argv;
    let settings: Option<Value> = flag_value(argv, "--settings")
        .map(|raw| serde_json::from_str(raw).expect("--settings is JSON"));
    let sandbox = settings.as_ref().and_then(|value| value.get("sandbox"));
    let worktree = json!(played.cwd);
    let denies_worktree = sandbox
        .and_then(|sandbox| sandbox.pointer("/filesystem/denyWrite"))
        .and_then(Value::as_array)
        .is_some_and(|denied| denied.contains(&worktree));
    let mode = match sandbox {
        None => "danger-full-access",
        Some(_) if denies_worktree => "read-only",
        Some(_) => "workspace-write",
    };
    let network =
        sandbox.is_none_or(|sandbox| sandbox.pointer("/network/allowedDomains").is_some());
    let instructions = flag_value(argv, "--append-system-prompt-file")
        .map(|path| std::fs::read_to_string(path).expect("the agent's instructions were written"));
    Asks {
        sandbox: Some(mode.to_string()),
        network,
        effort: flag_value(argv, "--effort").map(str::to_string),
        model: flag_value(argv, "--model").map(str::to_string),
        isolated: argv.windows(2).any(
            |pair| matches!(pair, [flag, value] if flag == "--setting-sources" && value.is_empty()),
        ) && argv.iter().any(|arg| arg == "--strict-mcp-config"),
        instructions,
    }
}

fn flag_value<'a>(argv: &'a [String], name: &str) -> Option<&'a str> {
    let at = argv.iter().position(|arg| arg == name)?;
    argv.get(at + 1).map(String::as_str)
}
