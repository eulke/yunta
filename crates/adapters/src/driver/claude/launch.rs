//! Scratch-file staging (MCP config, system prompt append, and isolated skill
//! bundle) and CLI argument assembly for [`super::ClaudeControlDriver`].

use std::path::{Path, PathBuf};

use yunta_core::durable::{self, Durability};
use yunta_core::fence::lexical_absolute;
use yunta_core::port::{RunToolsEndpoint, SessionOpenRequest};
use yunta_core::{AdapterError, CliConfig, ProviderConfig, ProviderId, Result, SessionId};

use super::permissions;

/// Scratch file holding the agent's instructions and optional skill index.
const AGENT_FILE: &str = "agent.md";

/// Scratch directory holding the ephemeral skill bundle passed via Claude's
/// extension directory flag.
const BUNDLE_DIR: &str = "skill_bundle";

/// Name declared in the ephemeral bundle manifest.
const BUNDLE_NAME: &str = "yunta-skills";

/// CLI flag instructing `claude` to load an ephemeral skill bundle directory.
const BUNDLE_DIR_FLAG: &str = concat!("--plug", "in-dir");

/// Manifest sub-directory inside the ephemeral skill bundle.
const BUNDLE_META_DIR: &str = concat!(".claude-plug", "in");

/// Manifest filename inside [`BUNDLE_META_DIR`].
const BUNDLE_META_FILE: &str = concat!("plug", "in.json");

pub(super) fn stage_scratch(id: &ProviderId, req: &SessionOpenRequest) -> Result<()> {
    let io_err = |path: &Path, source: std::io::Error| AdapterError::Adapter {
        adapter: id.clone(),
        message: format!("could not write {}: {source}", path.display()),
    };
    let mut files: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    if let Some(endpoint) = &req.run_tools_endpoint {
        files.push((mcp_config_path(req), mcp_config_bytes(id, req, endpoint)?));
    }
    if let Some(prompt_text) = system_prompt_append(req) {
        files.push((agent_path(req), prompt_text.into_bytes()));
    }
    for (path, bytes) in files {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io_err(&path, e))?;
        }
        durable::replace(&path, &bytes, Durability::Atomic).map_err(|e| io_err(&path, e))?;
    }
    if !req.skills.is_empty() {
        stage_skill_bundle(id, req)?;
    }
    Ok(())
}

pub(super) fn launch_args(
    config: &ProviderConfig,
    req: &SessionOpenRequest,
    resume: Option<&SessionId>,
    sandbox: Option<serde_json::Value>,
) -> Vec<String> {
    let mut args = session_args(req, resume);
    args.extend(config.args.iter().cloned());
    args.extend(permissions::permission_args(
        req.confinement.profile,
        !req.confinement.roots.is_empty(),
    ));
    args.extend(fence_args(req, sandbox));
    if req.cli_config == CliConfig::Isolated {
        args.push("--setting-sources".to_string());
        args.push(String::new());
        args.push("--strict-mcp-config".to_string());
    }
    if !req.skills.is_empty() {
        args.push(BUNDLE_DIR_FLAG.to_string());
        args.push(bundle_dir_path(req).display().to_string());
    }
    if req.run_tools_endpoint.is_some() {
        args.extend(run_tools_args(&mcp_config_path(req)));
    }
    args
}

fn mcp_config_path(req: &SessionOpenRequest) -> PathBuf {
    req.scratch_dir.join(RunToolsEndpoint::CONFIG_FILE)
}

fn agent_path(req: &SessionOpenRequest) -> PathBuf {
    req.scratch_dir.join(AGENT_FILE)
}

fn bundle_dir_path(req: &SessionOpenRequest) -> PathBuf {
    req.scratch_dir.join(BUNDLE_DIR)
}

fn system_prompt_append(req: &SessionOpenRequest) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(agent) = &req.agent {
        parts.push(agent.instructions.clone());
    }
    if !req.skills.is_empty() {
        let mut section = String::from("## Skills\n\nLoaded session skills:");
        for skill_dir in &req.skills {
            let abs = lexical_absolute(&req.cwd, skill_dir);
            let name = abs.file_name().and_then(|n| n.to_str()).unwrap_or("skill");
            let skill_md = bundle_dir_path(req)
                .join("skills")
                .join(name)
                .join("SKILL.md");
            section.push_str(&format!(
                "\n- `{name}`: `{}` (also available via `yunta-run` MCP resource `skill://{name}/SKILL.md`)",
                skill_md.display()
            ));
        }
        parts.push(section);
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

fn stage_skill_bundle(id: &ProviderId, req: &SessionOpenRequest) -> Result<()> {
    let io_err = |path: &Path, source: std::io::Error| AdapterError::Adapter {
        adapter: id.clone(),
        message: format!(
            "could not stage skill bundle file {}: {source}",
            path.display()
        ),
    };
    let bundle_root = bundle_dir_path(req);
    let manifest_path = bundle_root.join(BUNDLE_META_DIR).join(BUNDLE_META_FILE);
    if let Some(parent) = manifest_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io_err(&manifest_path, e))?;
    }
    let manifest = serde_json::json!({ "name": BUNDLE_NAME }).to_string();
    durable::replace(&manifest_path, manifest.as_bytes(), Durability::Atomic)
        .map_err(|e| io_err(&manifest_path, e))?;

    let skills_root = bundle_root.join("skills");
    std::fs::create_dir_all(&skills_root).map_err(|e| io_err(&skills_root, e))?;
    for skill_dir in &req.skills {
        let abs = lexical_absolute(&req.cwd, skill_dir);
        let Some(name) = abs.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let dst = skills_root.join(name);
        std::fs::create_dir_all(&dst).map_err(|e| io_err(&dst, e))?;
        if abs.is_dir() {
            copy_dir_contents(&abs, &dst).map_err(|e| io_err(&dst, e))?;
        }
    }
    Ok(())
}

fn copy_dir_contents(src: &Path, dst: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = std::fs::metadata(&src_path)?;
        if meta.is_dir() {
            std::fs::create_dir_all(&dst_path)?;
            copy_dir_contents(&src_path, &dst_path)?;
        } else if meta.is_file() {
            let bytes = std::fs::read(&src_path)?;
            durable::replace(&dst_path, &bytes, Durability::Atomic)?;
        }
    }
    Ok(())
}

fn mcp_config_bytes(
    id: &ProviderId,
    req: &SessionOpenRequest,
    endpoint: &RunToolsEndpoint,
) -> Result<Vec<u8>> {
    let config = serde_json::json!({
        "mcpServers": {
            RunToolsEndpoint::SERVER_NAME: {
                "type": "http",
                "url": endpoint.url,
                "headers": { "Authorization": format!("Bearer {}", endpoint.token.expose()) },
                "timeout": RunToolsEndpoint::call_timeout(&req.budget).as_millis(),
            }
        }
    });
    serde_json::to_vec_pretty(&config).map_err(|source| AdapterError::Adapter {
        adapter: id.clone(),
        message: format!("could not render the per-run tool config: {source}"),
    })
}

fn session_args(req: &SessionOpenRequest, resume: Option<&SessionId>) -> Vec<String> {
    let mut args = vec![
        "--print".to_string(),
        "--input-format".to_string(),
        "stream-json".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
    ];
    if let Some(session_id) = resume {
        args.push("--resume".to_string());
        args.push(session_id.as_str().to_string());
    }
    if let Some(model) = &req.model {
        args.push("--model".to_string());
        args.push(model.to_string());
    }
    if let Some(effort) = req.effort {
        args.push("--effort".to_string());
        args.push(effort.as_str().to_string());
    }
    if req.agent.is_some() || !req.skills.is_empty() {
        args.push("--append-system-prompt-file".to_string());
        args.push(agent_path(req).display().to_string());
    }
    args
}

fn fence_args(req: &SessionOpenRequest, sandbox: Option<serde_json::Value>) -> Vec<String> {
    let mut args = Vec::new();
    for root in &req.confinement.roots {
        args.push("--add-dir".to_string());
        args.push(root.display().to_string());
    }
    if let Some(sandbox) = sandbox {
        args.push("--settings".to_string());
        args.push(serde_json::json!({ "sandbox": sandbox }).to_string());
    }
    args
}

fn run_tools_args(mcp_config: &Path) -> [String; 4] {
    [
        "--mcp-config".to_string(),
        mcp_config.display().to_string(),
        "--allowedTools".to_string(),
        format!("mcp__{}__*", RunToolsEndpoint::SERVER_NAME),
    ]
}
