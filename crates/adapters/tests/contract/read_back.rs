//! Reading back what an adapter asked of its CLI from its argv and worktree,
//! plus rendering contract scripts as mock fixtures.

use serde_json::{json, Value};
use yunta_adapters::MockFixture;
use yunta_core::rail::RailEvent;

use super::subject::{Asks, Played, Script};
use super::wire;

const HOOK_EVENTS: [(&str, RailEvent); 1] = [("PreToolUse", RailEvent::BeforeWrite)];

/// The fixture that plays `turns` as one session of the claude-code
/// dialect, written as YAML and read back by the mock's own parser.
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
    let document = json!({ "dialect": "claude-code", "sessions": [session] });
    let yaml = yunta_core::yaml::to_string(&document).expect("the script renders as YAML");
    MockFixture::parse_without_a_run(&yaml).expect("the script is a fixture")
}

/// What a claude-code session asks, read back from its flags and from the
/// `--settings` document that carries its hooks and sandbox.
pub(super) fn read_claude(played: &Played) -> Asks {
    let argv = &played.argv;
    let settings: Value = serde_json::from_str(
        flag_value(argv, "--settings").expect("the hooks travel in --settings"),
    )
    .expect("--settings is JSON");
    let sandbox = settings.get("sandbox");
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
    let hooks: Vec<(RailEvent, u64)> = HOOK_EVENTS
        .iter()
        .filter_map(|(key, event)| {
            let group = settings.get("hooks")?.get(*key)?.get(0)?;
            let timeout = group.get("hooks")?.get(0)?.get("timeout")?.as_u64()?;
            Some((*event, timeout))
        })
        .collect();
    let instructions = flag_value(argv, "--append-system-prompt-file")
        .map(|path| std::fs::read_to_string(path).expect("the agent's instructions were written"));
    Asks {
        sandbox: Some(mode.to_string()),
        network,
        hooks,
        effort: flag_value(argv, "--effort").map(str::to_string),
        model: flag_value(argv, "--model").map(str::to_string),
        isolated: argv.windows(2).any(
            |pair| matches!(pair, [flag, value] if flag == "--setting-sources" && value.is_empty()),
        ) && argv.iter().any(|arg| arg == "--strict-mcp-config"),
        instructions,
    }
}

/// What a codex session asks, read back from its flags and from its `-c`
/// overrides, which are TOML assignments read together as one document.
pub(super) fn read_codex(played: &Played) -> Asks {
    let argv = &played.argv;
    let overrides: Vec<&str> = argv
        .windows(2)
        .filter_map(|pair| match pair {
            [flag, value] if flag == "-c" => Some(value.as_str()),
            _ => None,
        })
        .collect();
    let config: toml::Table =
        toml::from_str(&overrides.join("\n")).expect("the -c overrides read as TOML");
    let text = |key: &str| {
        config
            .get(key)
            .and_then(toml::Value::as_str)
            .map(str::to_string)
    };
    let hooks_table = config.get("hooks").and_then(toml::Value::as_table);
    let hooks = HOOK_EVENTS
        .iter()
        .filter_map(|(key, event)| {
            let group = hooks_table?.get(*key)?.as_array()?.first()?.as_table()?;
            let handler = group.get("hooks")?.as_array()?.first()?.as_table()?;
            let timeout = handler.get("timeout")?.as_integer()?;
            Some((*event, u64::try_from(timeout).ok()?))
        })
        .collect();
    let permissions = config.get("permissions");
    let profile = permissions.and_then(|table| table.get("yunta-session"));
    let enabled = profile
        .and_then(|table| table.get("network")?.get("enabled"))
        .and_then(toml::Value::as_bool);
    let base = profile.and_then(|table| table.get("extends"));
    let sandbox = flag_value(argv, "--sandbox").or(match base.and_then(toml::Value::as_str) {
        Some(":read-only") => Some("read-only"),
        Some(":workspace") => Some("workspace-write"),
        _ => None,
    });
    Asks {
        sandbox: sandbox.map(str::to_string),
        network: enabled.unwrap_or(true),
        hooks,
        effort: text("model_reasoning_effort"),
        model: flag_value(argv, "--model").map(str::to_string),
        isolated: argv.iter().any(|arg| arg == "--ignore-user-config")
            && argv.iter().any(|arg| arg == "--ignore-rules"),
        instructions: text("developer_instructions"),
    }
}

fn flag_value<'a>(argv: &'a [String], name: &str) -> Option<&'a str> {
    let at = argv.iter().position(|arg| arg == name)?;
    argv.get(at + 1).map(String::as_str)
}
